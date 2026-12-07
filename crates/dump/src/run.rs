//! Starting a tool and ending it: on pipes, with the environment and
//! arguments of its [`ToolCommand`], its error output kept in a bounded ring of its last lines
//! (never the password), each line handed to the caller as it comes (progress), and a cancel that
//! really stops it: `SIGTERM`, then `SIGKILL` after the grace time (Windows: `TerminateProcess`
//! at once). Dropping a [`Running`] kills the tool and reaps it.
//!
//! The child is only ever signalled while it is known not to be reaped: every `try_wait` and every
//! signal happens under one lock, so a pid the system gave to another program meanwhile is never
//! signalled.

use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::command::ToolCommand;

/// How a run is bounded.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Between `SIGTERM` and `SIGKILL`: 5 s by default, time for the tool to end its server session.
    pub grace: Duration,
    /// The most lines the ring keeps.
    pub ring_lines: usize,
    /// The most bytes of text the ring keeps.
    pub ring_bytes: usize,
    /// The most bytes of one line kept (8 KiB by default); the rest of the line is dropped.
    pub line_bytes: usize,
    /// How long [`Running::wait`] waits for the error output to end once the tool has exited (a
    /// child of the tool could hold it open).
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { grace: Duration::from_secs(5), ring_lines: 200, ring_bytes: 64 * 1024, line_bytes: 8 * 1024, drain: Duration::from_secs(2) }
    }
}

/// The mark at the end of a line that was cut.
pub const CUT: &str = "…";
/// What replaces the password in a line.
pub const HIDDEN: &str = "********";
/// A hidden text shorter than this is not cut from lines: it would cut ordinary words.
pub(crate) const HIDE_MIN: usize = 4;

/// Called with each line of the tool's error output (password cut), on the reading thread.
pub type OnLine = Box<dyn FnMut(&str) + Send>;

/// Why a tool could not be started or waited for. The texts name the tool, never its arguments.
#[derive(Debug)]
pub enum RunError {
    Start { tool: String, why: String },
    Wait { tool: String, why: String },
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Start { tool, why } => write!(f, "{tool} could not be started: {why}"),
            RunError::Wait { tool, why } => write!(f, "{tool} could not be waited for: {why}"),
        }
    }
}

impl std::error::Error for RunError {}

/// How the tool ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// Ended by this signal (Unix).
    Signal(i32),
}

impl Exit {
    /// The exit code; `None` when a signal ended it (`toolFailed.exit`).
    pub fn code(self) -> Option<i32> {
        match self {
            Exit::Code(c) => Some(c),
            Exit::Signal(_) => None,
        }
    }
}

/// A tool that ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    /// The tool's file name (`pg_dump`).
    pub tool: String,
    pub exit: Exit,
    /// The last lines of its error output, oldest first, password cut.
    pub lines: Vec<String>,
    /// Lines that fell out of the ring.
    pub dropped: u64,
    /// [`Canceller::cancel`] was called before it ended.
    pub cancelled: bool,
    pub elapsed: Duration,
}

impl Ended {
    pub fn success(&self) -> bool {
        self.exit == Exit::Code(0)
    }

    /// The line `toolFailed.firstLine` shows: the first that reads as an error, else the last.
    pub fn first_line(&self) -> String {
        first_error_line(&self.lines)
    }

    /// The known cause, when the matcher knows one.
    pub fn known(&self) -> Option<Classified> {
        classify(&self.lines)
    }
}

/// A failure cause: `known` of `toolFailed` and of `server`, as these names in camelCase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Cause {
    ConnectionLost,
    DiskFull,
    RoleMissing,
    DefinerMissing,
    /// MySQL and MariaDB refused a statement that needs SUPER or SET_USER_ID (error 1227): in a
    /// dump, a `DEFINER=` naming another account than the importing one.
    DefinerNotAllowed,
    LockTimeout,
    ArchiveTooNew,
    AuthPlugin,
    Deadlock,
    /// The server refused the login's password (`object`: the user).
    PasswordWrong,
    /// The database to dump is not there (`object`: its name).
    DatabaseMissing,
    /// The target server is older than the file's and refused something only newer servers know
    /// (`object`: the setting or the feature). Never from [`classify`]: the importer knows it
    /// from the versions.
    OlderTarget,
}

/// A cause and what it is about (`toolFailed.object`: the role, the definer, the table, the
/// plugin, the archive's format), never a cell value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Classified {
    pub cause: Cause,
    pub object: Option<String>,
}

/// The line that says why the tool failed: the first that starts, after the tool's name, the way
/// the tools start an error (`pg_dump: error:`, `fatal:`, `mysqldump: Got error:`, `Error 2013:`,
/// `Couldn't execute`), or a server's `ERROR:`/`FATAL:`; else the first with an error word outside
/// double quotes and backquotes (a progress line names tables in them, and a table may be named
/// `failed_jobs`); else the last line; else empty.
pub(crate) fn first_error_line(lines: &[String]) -> String {
    const ERROR_WORDS: [&str; 6] = ["error", "fatal", "failed", "denied", "could not", "can't"];
    let unquoted_error = |l: &&String| {
        let l = unquoted(l).to_lowercase();
        ERROR_WORDS.iter().any(|w| l.contains(w))
    };
    lines.iter().find(|l| starts_as_error(l)).or_else(|| lines.iter().find(unquoted_error)).or(lines.last()).cloned().unwrap_or_default()
}

/// `line`, or its text after the tool's name (`pg_dump: `), starts as the tools' errors do.
fn starts_as_error(line: &str) -> bool {
    const STARTS: [&str; 6] = ["error:", "fatal:", "got error", "error ", "couldn't execute", "panic:"];
    let after_name = match line.split_once(": ") {
        Some((name, rest)) if !name.is_empty() && !name.contains([' ', '"', '`', '\'']) => rest,
        _ => line,
    };
    [line, after_name].iter().any(|text| {
        let text = text.trim_start().to_ascii_lowercase();
        STARTS.iter().any(|s| text.starts_with(s))
    })
}

/// `line` without what stands between double quotes or backquotes.
fn unquoted(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut open: Option<char> = None;
    for c in line.chars() {
        match open {
            Some(q) if c == q => open = None,
            Some(_) => {}
            None if c == '"' || c == '`' => open = Some(c),
            None => out.push(c),
        }
    }
    out
}

/// The most characters of a classified object kept (`toolFailed.object`'s cap).
const OBJECT_MAX: usize = 256;

/// The cause of the first line of `lines` the matcher knows: the first cause is the one that
/// ended the run, what follows is often its consequence (a lock timeout, then a closed
/// connection). The matcher reads the tools' messages in the C locale, which the runner sets.
pub fn classify(lines: &[String]) -> Option<Classified> {
    lines.iter().find_map(|line| classify_line(line))
}

fn classify_line(line: &str) -> Option<Classified> {
    let lower = line.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    let found = |cause, object: Option<String>| Some(Classified { cause, object });
    if has(&["role \""]) && has(&["does not exist"]) {
        return found(Cause::RoleMissing, between(line, "role \"", '"'));
    }
    // libpq when the server asks for a password and dbee has none to give (`--no-password`).
    if has(&["no password supplied"]) {
        return found(Cause::PasswordWrong, None);
    }
    if has(&["password authentication failed for user \""]) {
        return found(Cause::PasswordWrong, between(line, "for user \"", '"'));
    }
    // MySQL's 1045; without "using password: YES" it is a privilege refused, not the password.
    if has(&["access denied for user '"]) && has(&["(using password: yes)"]) {
        return found(Cause::PasswordWrong, between(line, "for user '", '\''));
    }
    if has(&["database \""]) && has(&["does not exist"]) {
        return found(Cause::DatabaseMissing, between(line, "database \"", '"'));
    }
    if has(&["unknown database '"]) {
        return found(Cause::DatabaseMissing, between(line, "database '", '\''));
    }
    if has(&["specified as a definer ("]) {
        return found(Cause::DefinerMissing, between(line, "definer (", ')'));
    }
    if has(&["could not obtain lock on relation \""]) {
        return found(Cause::LockTimeout, between(line, "on relation \"", '"'));
    }
    if has(&["lock timeout", "lock wait timeout exceeded"]) {
        return found(Cause::LockTimeout, None);
    }
    if has(&["deadlock detected", "deadlock found"]) {
        return found(Cause::Deadlock, None);
    }
    if has(&["unsupported version ("]) && has(&["file header"]) {
        return found(Cause::ArchiveTooNew, between(line, "unsupported version (", ')'));
    }
    if has(&["authentication plugin '"]) && has(&["cannot be loaded", "could not be loaded"]) {
        return found(Cause::AuthPlugin, between(line, "plugin '", '\''));
    }
    if has(&["no space left on device", "errcode: 28", "disk full"]) {
        return found(Cause::DiskFull, None);
    }
    if has(&[
        "server closed the connection unexpectedly",
        "lost connection to",
        "server has gone away",
        "could not receive data from server",
        "connection to server was lost",
        "ssl syscall error: eof detected",
    ]) {
        return found(Cause::ConnectionLost, None);
    }
    None
}

/// The text after the first `start` in `line` up to `end`, at most [`OBJECT_MAX`] characters;
/// `None` when it is not closed or empty.
pub(crate) fn between(line: &str, start: &str, end: char) -> Option<String> {
    let at = line.to_lowercase().find(&start.to_lowercase())?;
    // Lowercasing can change byte lengths; take the original text only where they agree.
    let rest = line.get(at.checked_add(start.len())?..)?;
    let (object, _) = rest.split_once(end)?;
    (!object.is_empty()).then(|| object.chars().take(OBJECT_MAX).collect())
}

/// The bounded ring of a tool's last lines.
#[derive(Clone, Debug, Default)]
pub struct Ring {
    lines: VecDeque<String>,
    bytes: usize,
    dropped: u64,
}

impl Ring {
    /// Adds a line (already cut and with the password hidden), dropping the oldest lines until
    /// both limits hold; a line longer than the whole ring is cut to it.
    pub fn push(&mut self, mut line: String, limits: &Limits) {
        if line.len() > limits.ring_bytes {
            cut_at(&mut line, limits.ring_bytes);
        }
        self.bytes = self.bytes.saturating_add(line.len());
        self.lines.push_back(line);
        while self.lines.len() > limits.ring_lines.max(1) || self.bytes > limits.ring_bytes {
            let Some(old) = self.lines.pop_front() else { break };
            self.bytes = self.bytes.saturating_sub(old.len());
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// Cuts `text` to at most `max` bytes, at a character boundary.
fn cut_at(text: &mut String, max: usize) {
    let mut at = max.min(text.len());
    while !text.is_char_boundary(at) {
        at = at.saturating_sub(1);
    }
    text.truncate(at);
}

/// The longest hidden text looked for across a line's cut.
const HIDE_SPAN_MAX: usize = 4096;

/// Splits a tool's output into lines, each cut to `limits.line_bytes` (marked [`CUT`]) with every
/// `hide` text of at least [`HIDE_MIN`] bytes replaced by [`HIDDEN`]. A line is read up to
/// `line_bytes` plus the longest hidden text before it is cut, so a password across the cut is
/// still found. Its `Debug` shows no hidden text.
pub struct Lines {
    buf: Vec<u8>,
    over: bool,
    hide: Vec<String>,
    keep: usize,
    limits: Limits,
}

impl std::fmt::Debug for Lines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lines").field("buffered", &self.buf.len()).field("hide", &self.hide.len()).finish()
    }
}

impl Lines {
    pub fn new(hide: Vec<String>, limits: Limits) -> Lines {
        let hide: Vec<String> = hide.into_iter().filter(|h| h.len() >= HIDE_MIN).collect();
        let span = hide.iter().map(String::len).max().unwrap_or(0).min(HIDE_SPAN_MAX);
        Lines { buf: Vec::new(), over: false, hide, keep: limits.line_bytes.saturating_add(span), limits }
    }

    /// The complete lines in `bytes`, in order; a partial last line waits for the next call.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for piece in bytes.split_inclusive(|b| *b == b'\n') {
            let (text, ends) = match piece.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (piece, false),
            };
            let room = self.keep.saturating_sub(self.buf.len());
            if text.len() > room {
                self.over = true;
            }
            self.buf.extend_from_slice(text.get(..room.min(text.len())).unwrap_or_default());
            if ends {
                out.push(self.line());
            }
        }
        out
    }

    /// The last line, when the output did not end with a line break.
    pub fn finish(&mut self) -> Option<String> {
        (!self.buf.is_empty() || self.over).then(|| self.line())
    }

    fn line(&mut self) -> String {
        let raw = std::mem::take(&mut self.buf);
        let over = std::mem::replace(&mut self.over, false);
        let raw = raw.strip_suffix(b"\r").unwrap_or(&raw);
        let mut text = String::from_utf8_lossy(raw).into_owned();
        for h in &self.hide {
            if text.contains(h.as_str()) {
                text = text.replace(h.as_str(), HIDDEN);
            }
        }
        if over || text.len() > self.limits.line_bytes {
            cut_at(&mut text, self.limits.line_bytes);
            text.push_str(CUT);
        }
        text
    }
}

/// How often a waiting thread looks whether the tool ended.
const POLL: Duration = Duration::from_millis(20);
/// How long a drop waits for the killed tool to be reaped.
const REAP_MAX: Duration = Duration::from_secs(2);

/// The child, and its exit once seen. Every `try_wait` and every signal happens under this one
/// lock, so the pid is never signalled once reaped.
#[derive(Debug)]
struct Proc {
    child: Child,
    exit: Option<ExitStatus>,
}

impl Proc {
    /// The exit, reaping the child when it ended.
    fn ended(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait()?;
        }
        Ok(self.exit)
    }
}

type Shared = Arc<Mutex<Proc>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A started tool. Dropping it kills the tool (`SIGKILL`) and reaps it.
#[derive(Debug)]
pub struct Running {
    tool: String,
    pid: u32,
    proc: Shared,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    ring: Arc<Mutex<Ring>>,
    /// Closed by the reading thread at the end of the tool's error output.
    drained: Receiver<()>,
    once: Arc<AtomicBool>,
    signalled: Arc<AtomicBool>,
    limits: Limits,
    started: Instant,
}

/// Stops a [`Running`] tool from any thread.
#[derive(Clone, Debug)]
pub struct Canceller {
    proc: Shared,
    once: Arc<AtomicBool>,
    signalled: Arc<AtomicBool>,
    grace: Duration,
}

/// Starts `cmd`: its program with its arguments and only its environment, in its folder, its
/// standard input and output piped when asked (else none), its error output read into the ring
/// on a thread of its own, each line handed to `on_line`.
pub fn start(cmd: ToolCommand, limits: Limits, on_line: Option<OnLine>) -> Result<Running, RunError> {
    let tool = tool_name(&cmd);
    let failed = |why: String| RunError::Start { tool: tool.clone(), why };
    let pipe = |on: bool| if on { Stdio::piped() } else { Stdio::null() };
    let mut child = Command::new(&cmd.program)
        .args(&cmd.args)
        .env_clear()
        .envs(cmd.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&cmd.cwd)
        .stdin(pipe(cmd.stdin))
        .stdout(pipe(cmd.stdout))
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed(e.to_string()))?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let proc = Arc::new(Mutex::new(Proc { child, exit: None }));
    let ring = Arc::new(Mutex::new(Ring::default()));
    let (done, drained) = mpsc::channel();
    let reader = stderr.map(|stderr| {
        let ring = ring.clone();
        let lines = Lines::new(cmd.hide.clone(), limits);
        std::thread::Builder::new().name(format!("{tool} output")).spawn(move || read_output(stderr, lines, ring, on_line, limits, done))
    });
    let running = Running {
        tool: tool.clone(),
        pid,
        proc,
        stdin,
        stdout,
        ring,
        drained,
        once: Arc::new(AtomicBool::new(false)),
        signalled: Arc::new(AtomicBool::new(false)),
        limits,
        started: Instant::now(),
    };
    match reader {
        // Dropping `running` kills the tool.
        Some(Err(e)) => Err(failed(e.to_string())),
        None => Err(failed("its error output could not be read".into())),
        Some(Ok(_)) => Ok(running),
    }
}

/// The reading thread: lines into the ring and to `on_line` until the end of the output.
fn read_output(mut stderr: ChildStderr, mut lines: Lines, ring: Arc<Mutex<Ring>>, mut on_line: Option<OnLine>, limits: Limits, done: Sender<()>) {
    let mut chunk = vec![0u8; 8 * 1024];
    let mut take = |line: String| {
        if let Some(f) = on_line.as_mut() {
            f(&line);
        }
        lock(&ring).push(line, &limits);
    };
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => lines.feed(chunk.get(..n).unwrap_or_default()).into_iter().for_each(&mut take),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    lines.finish().into_iter().for_each(&mut take);
    drop(done);
}

fn tool_name(cmd: &ToolCommand) -> String {
    cmd.program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

impl Running {
    /// The tool's standard input, once (`cmd.stdin`); closing it is the tool's end of input.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// The tool's standard output, once (`cmd.stdout`).
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// The tool's process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn canceller(&self) -> Canceller {
        Canceller { proc: self.proc.clone(), once: self.once.clone(), signalled: self.signalled.clone(), grace: self.limits.grace }
    }

    /// Waits for the tool to end (blocking: call it on a blocking thread), then at most
    /// `limits.drain` for the end of its error output.
    pub fn wait(mut self) -> Result<Ended, RunError> {
        // Its input ends here if the caller still held it.
        drop(self.stdin.take());
        let status = loop {
            // The lock is let go before the sleep, so a cancel can take it.
            let ended = lock(&self.proc).ended();
            match ended {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(POLL),
                Err(e) => return Err(RunError::Wait { tool: self.tool.clone(), why: e.to_string() }),
            }
        };
        let _ = self.drained.recv_timeout(self.limits.drain);
        let ring = lock(&self.ring).clone();
        Ok(Ended {
            tool: self.tool.clone(),
            exit: exit_of(status),
            lines: ring.lines().map(str::to_owned).collect(),
            dropped: ring.dropped(),
            cancelled: self.signalled.load(Ordering::SeqCst),
            elapsed: self.started.elapsed(),
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut proc = lock(&self.proc);
        if !may_run(&proc.ended()) {
            return;
        }
        let _ = proc.child.kill();
        let until = Instant::now() + REAP_MAX;
        while matches!(proc.ended(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(POLL);
        }
    }
}

/// Whether a tool whose state reads as `ended` may still run: only a known exit says it ended.
/// A state that cannot be read (`try_wait` failing) is taken as running, so it is killed.
fn may_run(ended: &std::io::Result<Option<ExitStatus>>) -> bool {
    !matches!(ended, Ok(Some(_)))
}

fn exit_of(status: ExitStatus) -> Exit {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Exit::Signal(signal);
    }
    // After a wait a status has a code or (Unix) a signal; -1 stands for neither.
    Exit::Code(status.code().unwrap_or(-1))
}

impl Canceller {
    /// Asks the tool to stop (`SIGTERM`), and kills it (`SIGKILL`) if it has not ended after the
    /// grace time; on Windows kills it at once. Does nothing once it ended; only the first call
    /// counts.
    pub fn cancel(&self) {
        if self.once.swap(true, Ordering::SeqCst) {
            return;
        }
        let terminated = {
            let mut proc = lock(&self.proc);
            if !matches!(proc.ended(), Ok(None)) {
                return;
            }
            self.signalled.store(true, Ordering::SeqCst);
            if terminate(proc.child.id()) {
                true
            } else {
                let _ = proc.child.kill();
                false
            }
        };
        if !terminated {
            return;
        }
        let proc = self.proc.clone();
        let grace = self.grace;
        let escalate = move || {
            let until = Instant::now() + grace;
            loop {
                let mut p = lock(&proc);
                if !matches!(p.ended(), Ok(None)) {
                    return;
                }
                if Instant::now() >= until {
                    let _ = p.child.kill();
                    return;
                }
                drop(p);
                std::thread::sleep(POLL);
            }
        };
        if std::thread::Builder::new().name("tool cancel".into()).spawn(escalate).is_err() {
            // No thread for the grace time: kill now.
            let mut p = lock(&self.proc);
            if matches!(p.ended(), Ok(None)) {
                let _ = p.child.kill();
            }
        }
    }
}

/// Sends `SIGTERM` to `pid`; `false` when it could not be sent, and the caller kills instead.
/// Called only under the [`Proc`] lock with the child not reaped, so `pid` is still the tool's.
#[cfg(unix)]
fn terminate(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw) else { return false };
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok()
}

#[cfg(not(unix))]
fn terminate(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_whose_state_cannot_be_read_is_killed() {
        assert!(may_run(&Ok(None)));
        assert!(may_run(&Err(std::io::Error::other("waitpid failed"))));
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert!(!may_run(&Ok(Some(ExitStatus::from_raw(0)))));
        }
    }

    /// With `--verbose` the ring holds progress lines naming tables; a table named like an error
    /// word (`failed_jobs`, every Laravel app's) is not the error. The tool's own error line is.
    #[test]
    fn first_error_line_skips_a_table_named_failed_jobs() {
        let lines = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let pg = lines(&[
            "pg_dump: reading indexes for table \"public.failed_jobs\"",
            "pg_dump: finding the columns and types of table \"public.failed_jobs\"",
            "pg_dump: reading policies for table \"public.error: denied\"",
            "pg_dump: dumping contents of table \"public.failed_jobs\"",
            "pg_dump: error: query failed: ERROR:  permission denied for table secrets",
            "pg_dump: detail: Query was: COPY public.secrets (id) TO stdout;",
        ]);
        assert_eq!(first_error_line(&pg), "pg_dump: error: query failed: ERROR:  permission denied for table secrets");
        let my = lines(&[
            "-- Retrieving table structure for table failed_jobs...",
            "-- Sending SELECT query...",
            "mysqldump: Got error: 1044: Access denied for user 'app'@'%' to database 'shop' when selecting the database",
        ]);
        assert_eq!(first_error_line(&my), my[2]);
        let maria =
            lines(&["-- Retrieving table structure for table `failed_jobs`...", "mariadb-dump: Couldn't execute 'SHOW TRIGGERS': Lost connection"]);
        assert_eq!(first_error_line(&maria), maria[1]);
        let mysql_error =
            lines(&["-- Retrieving rows...", "mysqldump: Error 2013: Lost connection to MySQL server during query when dumping table `failed_jobs`"]);
        assert_eq!(first_error_line(&mysql_error), mysql_error[1]);
        let fatal = lines(&["pg_dump: last built-in OID is 16383", "pg_dump: fatal: could not connect", "pg_dump: error: later"]);
        assert_eq!(first_error_line(&fatal), fatal[1]);
        // A server's line without a tool's name, and none at all: the error words outside quotes,
        // else the last line.
        let bare = lines(&["dumping \"failed\"", "ERROR:  deadlock detected", "done"]);
        assert_eq!(first_error_line(&bare), bare[1]);
        assert_eq!(first_error_line(&lines(&["reading \"failed_jobs\"", "the end"])), "the end");
        assert_eq!(first_error_line(&[]), "");
    }

    /// libpq without a password where one is asked says so; dbee hands no password then.
    #[test]
    fn no_password_supplied_is_password_wrong() {
        let lines = vec!["pg_dump: error: connection to server at \"127.0.0.1\", port 5432 failed: fe_sendauth: no password supplied".to_owned()];
        assert_eq!(classify(&lines).map(|c| c.cause), Some(Cause::PasswordWrong));
    }

    fn small() -> Limits {
        Limits { ring_lines: 5, ring_bytes: 40, line_bytes: 16, ..Limits::default() }
    }

    #[test]
    fn output_ring_caps_lines_and_bytes() {
        let limits = small();
        let mut ring = Ring::default();
        for i in 0..20 {
            ring.push(format!("line {i}"), &limits);
            assert!(ring.lines().count() <= limits.ring_lines && ring.bytes() <= limits.ring_bytes);
        }
        assert_eq!(ring.lines().last(), Some("line 19"));
        assert_eq!(ring.lines().count(), 5);
        assert_eq!(ring.dropped(), 15);
        // A line as long as the whole ring leaves only itself.
        ring.push("x".repeat(40), &limits);
        assert_eq!(ring.lines().count(), 1);
        assert_eq!(ring.bytes(), 40);

        let mut lines = Lines::new(vec!["s3cret".into(), "pw".into()], Limits { line_bytes: 24, ..limits });
        let mut got = lines.feed(b"one\r\ntw");
        got.extend(lines.feed(b"o\npassword=s3c"));
        got.extend(lines.feed(b"ret pw\n"));
        got.extend(lines.feed(&[b'y'; 100]));
        got.extend(lines.feed(b"\n\xff\xfe end"));
        got.extend(lines.finish());
        assert_eq!(got[0], "one");
        assert_eq!(got[1], "two");
        // The password is cut, also across reads; a hidden text under HIDE_MIN bytes is kept.
        assert_eq!(got[2], format!("password={HIDDEN} pw"));
        assert_eq!(got[3], format!("{}{CUT}", "y".repeat(24)));
        assert_eq!(got[4], "\u{fffd}\u{fffd} end");
        assert_eq!(got.len(), 5);
        assert_eq!(lines.finish(), None);
    }

    /// A password straddling the cut of a long line is still hidden.
    #[test]
    fn password_across_the_line_cut_is_hidden() {
        let limits = small();
        let mut lines = Lines::new(vec!["0123456789abcdef".into()], limits);
        let got = lines.feed(b"xxxxxxxxxx0123456789abcdef tail\n");
        assert_eq!(got.len(), 1);
        assert!(!got[0].contains("012345"), "{}", got[0]);
        assert!(got[0].len() <= limits.line_bytes + CUT.len());
    }

    #[test]
    fn known_causes_are_classified() {
        let c = |line: &str| classify(&[line.to_owned()]);
        let k = |cause, object: Option<&str>| Some(Classified { cause, object: object.map(str::to_owned) });
        assert_eq!(c("pg_dump: error: query failed: server closed the connection unexpectedly"), k(Cause::ConnectionLost, None));
        assert_eq!(c("mysqldump: Error 2013: Lost connection to MySQL server during query when dumping table `t`"), k(Cause::ConnectionLost, None));
        assert_eq!(c("pg_dump: error: could not write to output file: No space left on device"), k(Cause::DiskFull, None));
        assert_eq!(c("pg_dump: error: query failed: ERROR:  role \"app_owner\" does not exist"), k(Cause::RoleMissing, Some("app_owner")));
        assert_eq!(
            c("mysqldump: Couldn't execute 'SHOW CREATE VIEW': The user specified as a definer ('dev'@'%') does not exist (1449)"),
            k(Cause::DefinerMissing, Some("'dev'@'%'"))
        );
        assert_eq!(
            c("pg_dump: error: query failed: ERROR:  could not obtain lock on relation \"public.orders\""),
            k(Cause::LockTimeout, Some("public.orders"))
        );
        assert_eq!(c("mysqldump: Error 1205: Lock wait timeout exceeded; try restarting transaction"), k(Cause::LockTimeout, None));
        assert_eq!(c("pg_restore: error: unsupported version (1.16) in file header"), k(Cause::ArchiveTooNew, Some("1.16")));
        assert_eq!(
            c("mysqldump: Got error: 2059: Authentication plugin 'caching_sha2_password' cannot be loaded"),
            k(Cause::AuthPlugin, Some("caching_sha2_password"))
        );
        assert_eq!(c("ERROR:  deadlock detected"), k(Cause::Deadlock, None));
        assert_eq!(
            c("mysqldump: Got error: 1045: Access denied for user 'app'@'172.18.0.1' (using password: YES) when trying to connect"),
            k(Cause::PasswordWrong, Some("app"))
        );
        assert_eq!(c("mysqldump: Got error: 1049: Unknown database 'gone' when selecting the database"), k(Cause::DatabaseMissing, Some("gone")));
        // A privilege refused is not a wrong password.
        assert_eq!(c("mysqldump: Error: 'Access denied; you need (at least one of) the PROCESS privilege(s)'"), None);
        assert_eq!(c("pg_dump: dumping contents of table \"public.orders\""), None);
        assert_eq!(c("role \"unterminated does not exist"), k(Cause::RoleMissing, None));
        // The first known line wins.
        let lines = ["pg_dump: error: could not obtain lock on relation \"a\"".to_owned(), "server closed the connection unexpectedly".to_owned()];
        assert_eq!(classify(&lines).map(|c| c.cause), Some(Cause::LockTimeout));
    }

    #[test]
    fn first_line_is_the_first_error() {
        let lines: Vec<String> =
            ["pg_dump: last built-in OID is 16383", "pg_dump: error: connection to server failed", "pg_dump: detail"].map(str::to_owned).to_vec();
        assert_eq!(first_error_line(&lines), "pg_dump: error: connection to server failed");
        assert_eq!(first_error_line(&["a".into(), "b".into()]), "b");
        assert_eq!(first_error_line(&[]), "");
    }
}
