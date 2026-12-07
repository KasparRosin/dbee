//! Running a dump file through dbee's own driver connection: no client tool reads it.
//!
//! ```text
//! file ──► gunzip (by content) ──► splitter ──► filter ──► import_statement(s) / copy_in
//! ```
//!
//! Before any statement runs, the file's last bytes are read for its maker's trailer
//! ([`trailer::complete`]); a file without it is [`ExecError::Incomplete`]. A gzip file is
//! decompressed once for that check (its tail is only known at its end) and once for the run.
//! The run reads the file again, so it checks the trailer once more in the bytes it read itself
//! before `COMMIT`: a file cut or replaced in between is rolled back, not committed.
//!
//! **The guard.** PostgreSQL and SQLite run the whole file inside dbee's own transaction (`BEGIN`,
//! SQLite's `BEGIN IMMEDIATE`), committed only after the last statement ran and when the
//! [`ApplyGate`] lets it; any error, refusal or cancel rolls it back, so the file's own `COMMIT`,
//! which the filter drops, can never end it early. MySQL and MariaDB autocommit: their guard is the
//! scratch or new database the caller opened the connection on and drops on failure.
//!
//! **Each statement is one protocol message** the server refuses to read as two
//! ([`Connection::import_statement`]), so a text the splitter read differently from the server
//! fails instead of running unchecked. On MySQL and MariaDB the splitter is told how the session
//! reads quotes after every statement: `NO_BACKSLASH_ESCAPES` from the server's status flags, and,
//! after a `SET`, `sql_mode` (`ANSI_QUOTES`) and the client character set read from the session.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use dbee_driver::transfer::{BytesIn, PIPELINE, Progress, Step};
use dbee_driver::{ApplyGate, Connection, DbError, Meaning, QUERY_LIMITS, ServerError};
use dbee_sql::Dialect;
use dbee_sql::dumpfilter::Verdict;
use dbee_sql::dumpfilter::postgres::{SETTING_UNKNOWN, setting_of};
use dbee_sql::dumpfilter::trailer::{self, Maker};
use dbee_sql::lexer::Reading;
use dbee_sql::splitter::{Cut, Line, Piece, SplitError, Splitter, Statement};
use tokio::sync::mpsc;

use crate::run::{Cause, Classified, between};

/// The bytes read from the file at a time.
pub const CHUNK: usize = 64 << 10;
/// The characters of a statement an error names.
pub const STATEMENT_CHARS: usize = 120;
/// The characters of a statement the progress names as its object before `…`.
pub const OBJECT_CHARS: usize = 60;
/// The most dropped settings an import names.
pub const SETTINGS_KEPT: usize = 64;
/// The most statement bytes a Postgres pipeline holds before it is sent: a statement longer
/// than this goes alone.
pub const BATCH_BYTES: usize = 32 << 20;
/// How often a run that waits for its completeness check looks for a cancel.
const CANCEL_POLL: Duration = Duration::from_millis(50);
/// How long a rollback after a failure may take before the caller drops the connection.
const ROLLBACK_WAIT: Duration = Duration::from_secs(5);
/// What dbee runs on a MySQL-family session to learn how it reads quotes and bytes.
const SESSION_STATE: &str =
    "SELECT @@SESSION.sql_mode, @@SESSION.character_set_client, @@SESSION.character_set_connection, @@SESSION.collation_connection";
/// The client character sets in which a byte 0x5C is always a backslash.
const CHARSETS: [&str; 4] = ["utf8mb4", "utf8mb3", "utf8", "binary"];

/// What the import makes of each statement and client command line: a dump allowlist
/// ([`dbee_sql::dumpfilter`]) for the file's engine and the import's options.
pub trait Filter: Send {
    fn statement(&mut self, st: &Statement) -> Verdict;
    fn line(&mut self, l: &Line) -> Verdict;
    /// Statements the filter held back, run after the file's last and before `COMMIT`, each as
    /// one statement, with the file's line it starts on. None unless a filter says otherwise.
    fn before_commit(&mut self) -> Vec<(u64, Vec<u8>)> {
        Vec::new()
    }
    /// How the MySQL-family session reads text, as the server says after a statement that can
    /// change it: its `sql_mode` and its client and connection character sets and collation.
    /// `Err(why)` stops the run there, before the next statement.
    fn session(&mut self, _sql_mode: &str, _charsets: &[&str]) -> Result<(), String> {
        Ok(())
    }
    /// Whether the file is still the one the caller checked, asked once everything of it has
    /// run and before `COMMIT`: `false` rolls back ([`ExecError::Changed`]).
    fn file_unchanged(&mut self) -> bool {
        true
    }
}

/// The PostgreSQL allowlist over the target's facts.
pub struct PostgresFilter<'a>(pub dbee_sql::dumpfilter::postgres::Target<'a>);

impl Filter for PostgresFilter<'_> {
    fn statement(&mut self, st: &Statement) -> Verdict {
        dbee_sql::dumpfilter::postgres::statement(st, &self.0)
    }
    fn line(&mut self, l: &Line) -> Verdict {
        dbee_sql::dumpfilter::postgres::line(l)
    }
}

/// The PostgreSQL allowlist for a whole dump replacing the open database: as [`PostgresFilter`],
/// with every statement held to the objects the file makes
/// ([`dbee_sql::dumpfilter::postgres::replace_statement`]); the file's DROP of a part in
/// `inherited` is left out and kept in `left_out`.
pub struct ReplaceFilter<'a> {
    pub target: dbee_sql::dumpfilter::postgres::Target<'a>,
    /// What the file makes, with each object's class: all the run may touch.
    pub made: &'a [dbee_sql::dumpfilter::postgres::Made],
    /// The parts of the file's tables that the server refuses to drop alone and that the DROP of
    /// their table takes along (a partition's copy of its parent's key, an index attached to its
    /// parent's): the file's own DROP of each is left out.
    pub inherited: &'a [dbee_sql::dumpfilter::postgres::Part],
    /// Those of `inherited` whose DROP the file holds and the run left out, each once, in file
    /// order.
    pub left_out: Vec<dbee_sql::dumpfilter::postgres::Part>,
}

impl Filter for ReplaceFilter<'_> {
    fn statement(&mut self, st: &Statement) -> Verdict {
        use dbee_sql::dumpfilter::postgres::{INHERITED_LEFT_OUT, dropped_part};
        if let Some(part) = dropped_part(st)
            && self.inherited.contains(&part)
        {
            if !self.left_out.contains(&part) {
                self.left_out.push(part);
            }
            return Verdict::Drop { why: INHERITED_LEFT_OUT };
        }
        dbee_sql::dumpfilter::postgres::replace_statement(st, &self.target, self.made)
    }
    fn line(&mut self, l: &Line) -> Verdict {
        dbee_sql::dumpfilter::postgres::line(l)
    }
}

/// The most sequence values one file of rows may set.
pub const SEQUENCES_MAX: usize = 100_000;

/// The most bytes of statement text a file of rows's sequence values may hold until its rows
/// are in (a value set as a dump writes it is a line of under a hundred bytes).
pub const HELD_BYTES_MAX: usize = 16 << 20;

/// The PostgreSQL allowlist in its rows mode, for a replace of rows: as [`PostgresFilter`], with
/// each sequence value the file sets held back to run once every row is in, just before
/// `COMMIT` ([`Filter::before_commit`]): PostgreSQL keeps a sequence's value when the
/// transaction that set it rolls back, so a file that fails later leaves every sequence as it
/// was.
pub struct RowsFilter<'a> {
    target: dbee_sql::dumpfilter::postgres::Target<'a>,
    held: Vec<(u64, Vec<u8>)>,
    /// The bytes of `held`'s statements.
    held_bytes: usize,
}

impl<'a> RowsFilter<'a> {
    pub fn new(target: dbee_sql::dumpfilter::postgres::Target<'a>) -> RowsFilter<'a> {
        RowsFilter { target, held: Vec::new(), held_bytes: 0 }
    }
}

impl Filter for RowsFilter<'_> {
    fn statement(&mut self, st: &Statement) -> Verdict {
        match dbee_sql::dumpfilter::postgres::statement(st, &self.target) {
            Verdict::Drop { why } if why == dbee_sql::dumpfilter::postgres::SEQUENCE_AT_END => {
                if self.held.len() >= SEQUENCES_MAX {
                    return Verdict::Refuse { why: format!("more than {SEQUENCES_MAX} sequence values in one file") };
                }
                let bytes = self.held_bytes.saturating_add(st.text.len());
                if bytes > HELD_BYTES_MAX {
                    return Verdict::Refuse {
                        why: format!(
                            "the file's sequence values take more than {} MiB of statements to hold until its rows are in, far more than a dump writes",
                            HELD_BYTES_MAX >> 20
                        ),
                    };
                }
                self.held_bytes = bytes;
                self.held.push((st.line, st.text.clone()));
                Verdict::Drop { why }
            }
            other => other,
        }
    }
    fn line(&mut self, l: &Line) -> Verdict {
        dbee_sql::dumpfilter::postgres::line(l)
    }
    fn before_commit(&mut self) -> Vec<(u64, Vec<u8>)> {
        self.held_bytes = 0;
        std::mem::take(&mut self.held)
    }
}

/// The SQLite allowlist: what the `sqlite3` shell's `.dump` and dbee's own export write.
pub struct SqliteFilter;

impl Filter for SqliteFilter {
    fn statement(&mut self, st: &Statement) -> Verdict {
        dbee_sql::dumpfilter::sqlite::statement(st)
    }
    fn line(&mut self, l: &Line) -> Verdict {
        dbee_sql::dumpfilter::sqlite::line(l)
    }
}

/// One run of a file on a connection.
pub struct Exec<'a> {
    /// dbee's own connection to the target (`Purpose::Transfer`); its dialect picks the guard.
    pub conn: &'a dyn Connection,
    pub file: &'a Path,
    /// Whose trailer marks the file complete.
    pub maker: Maker,
    pub filter: &'a mut dyn Filter,
    /// `bytes`: the file's bytes read (compressed bytes for gzip), against its size; `rows`: the
    /// rows the statements changed; the object: the statement running, its first words.
    pub progress: &'a Progress,
    /// A cancel before `COMMIT` stops the run and rolls back; the caller also cancels the running
    /// statement through the connection's canceller.
    pub gate: &'a ApplyGate,
}

/// A run that committed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    /// The statements sent, COPY statements included.
    pub statements: u64,
    /// The rows they changed or copied, as the server counted them.
    pub rows: u64,
    /// The statements and lines the filter dropped.
    pub dropped: u64,
    /// The settings dropped because the target does not know them, each once, at most
    /// [`SETTINGS_KEPT`].
    pub settings_dropped: Vec<String>,
}

/// Why a run committed nothing (or, for [`ExecError::CommitUnknown`], may have).
#[derive(Clone, Debug, PartialEq)]
pub enum ExecError {
    /// The file lacks its maker's trailer, or its gzip data ends early: nothing ran.
    Incomplete,
    /// The file changed on disk while it was read ([`Filter::file_unchanged`]): rolled back.
    Changed,
    /// The file could not be read.
    Read(String),
    /// The splitter stopped (a statement cut at the file's end, one too long, not UTF-8).
    Split(SplitError),
    /// The filter refused a statement or a client command line.
    Refused { why: String, line: u64, statement: String },
    /// The server rejected a statement.
    Server { line: u64, statement: String, error: Box<ServerError>, known: Option<Classified> },
    /// A MySQL-family session set a client character set in which a backslash byte can be part
    /// of a character: dbee and the server could read a string's end differently.
    Charset { line: u64, charset: String },
    /// The connection failed otherwise (lost, closed).
    Db { line: Option<u64>, error: DbError },
    /// The gate was cancelled before `COMMIT`.
    Cancelled,
    /// `COMMIT` was sent and its answer did not come: the outcome is unknown.
    CommitUnknown(DbError),
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecError::Incomplete => f.write_str("the file is incomplete: it lacks the last line its tool writes at the end of a dump"),
            ExecError::Read(e) => write!(f, "the file could not be read: {e}"),
            ExecError::Split(e) => write!(f, "{e}"),
            ExecError::Refused { why, line, .. } => write!(f, "line {line}: {why}"),
            ExecError::Server { line, error, .. } => write!(f, "line {line}: {}", error.message_with_code()),
            ExecError::Charset { line, charset } => {
                write!(f, "line {line}: the file sets the client character set {charset}; only the UTF-8 family and binary are read")
            }
            ExecError::Db { line: Some(line), error } => write!(f, "line {line}: {error}"),
            ExecError::Db { line: None, error } => write!(f, "{error}"),
            ExecError::Cancelled => f.write_str("cancelled; nothing was committed"),
            ExecError::Changed => write!(f, "the file changed on disk while it was imported"),
            ExecError::CommitUnknown(e) => write!(f, "the connection failed during COMMIT, so the outcome is unknown: {e}"),
        }
    }
}

impl std::error::Error for ExecError {}

/// Whether a file's first bytes are gzip's.
pub fn is_gzip(head: &[u8]) -> bool {
    head.starts_with(&[0x1f, 0x8b])
}

/// A statement's first [`STATEMENT_CHARS`] characters, as an error names it.
pub fn statement_head(text: &[u8]) -> String {
    let head = text.get(..STATEMENT_CHARS.saturating_mul(4)).unwrap_or(text);
    String::from_utf8_lossy(head).chars().take(STATEMENT_CHARS).collect()
}

/// A statement's first words, its space runs made one space, ending in `…` when cut: the
/// progress's object.
pub fn statement_object(text: &[u8]) -> String {
    let head = text.get(..OBJECT_CHARS.saturating_mul(8)).unwrap_or(text);
    let words = String::from_utf8_lossy(head);
    let mut words = words.split_whitespace();
    let mut out = String::new();
    let mut cut = head.len() < text.len();
    for w in words.by_ref() {
        let room = OBJECT_CHARS.saturating_sub(out.chars().count()).saturating_sub(usize::from(!out.is_empty()));
        if w.chars().count() > room {
            if !out.is_empty() {
                out.push(' ');
            }
            out.extend(w.chars().take(room));
            cut = true;
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    if cut || words.next().is_some() {
        out.push('…');
    }
    out
}

/// What a server error means for an import, from its code: the cause and what it is about.
pub fn classify_server(e: &ServerError) -> Option<Classified> {
    let found = |cause, object: Option<String>| Some(Classified { cause, object });
    let m = e.message.as_str();
    match e.code.as_str() {
        // A role named by the file: undefined_object, or invalid_parameter_value from
        // `SET SESSION AUTHORIZATION`.
        "42704" | "22023" if m.starts_with("role \"") => found(Cause::RoleMissing, between(m, "role \"", '"')),
        // A setting the server does not know.
        "42704" if m.starts_with("unrecognized configuration parameter \"") => {
            found(Cause::OlderTarget, between(m, "configuration parameter \"", '"'))
        }
        "55P03" => found(Cause::LockTimeout, between(m, "on relation \"", '"')),
        "40P01" | "1213" => found(Cause::Deadlock, None),
        "1205" => found(Cause::LockTimeout, None),
        "1449" => found(Cause::DefinerMissing, between(m, "definer (", ')')),
        "1227" => found(Cause::DefinerNotAllowed, None),
        "1193" => found(Cause::OlderTarget, between(m, "variable '", '\'')),
        _ => None,
    }
}

/// Runs the file. See the module's text for the route and the guard.
pub async fn run(x: Exec<'_>) -> Result<Done, ExecError> {
    run_with(x, &[]).await
}

/// [`run`], with dbee's own statements `before` run inside the guard's transaction before the
/// file's first (PostgreSQL and SQLite: an error in them rolls back as the file's would).
pub async fn run_with(x: Exec<'_>, before: &[String]) -> Result<Done, ExecError> {
    run_around(x, before, &[]).await
}

/// [`run_with`], with dbee's own statements `after` run once the file's last statement has run
/// and its deferred keys are checked (`SET CONSTRAINTS ALL IMMEDIATE`), before what the filter
/// held back ([`Filter::before_commit`]) and `COMMIT`: an error in them rolls back as the file's
/// would.
pub async fn run_around(x: Exec<'_>, before: &[String], after: &[String]) -> Result<Done, ExecError> {
    around(x, before, after, false).await
}

/// [`run_around`] on a PostgreSQL connection whose transaction the caller has begun (`BEGIN`, and
/// whatever it ran in it, such as the locks it took): the run sends no `BEGIN` and no session
/// setting of its own, and ends that transaction, committing or rolling back, as [`run_around`]
/// ends its own.
pub async fn run_begun(x: Exec<'_>, before: &[String], after: &[String]) -> Result<Done, ExecError> {
    around(x, before, after, true).await
}

async fn around(x: Exec<'_>, before: &[String], after: &[String], begun: bool) -> Result<Done, ExecError> {
    let path = x.file.to_path_buf();
    let maker = x.maker;
    // A gzip file is read whole for its end: a cancel meanwhile answers at once, and `stopped`
    // stops the reading thread too, which would otherwise read a large file to its end after the
    // run has ended.
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stopped);
    let mut checking = tokio::task::spawn_blocking(move || check(&path, maker, &flag));
    let checked = loop {
        tokio::select! {
            r = &mut checking => break r,
            () = tokio::time::sleep(CANCEL_POLL) => {
                if x.gate.cancelled() {
                    stopped.store(true, Ordering::Relaxed);
                    return Err(ExecError::Cancelled);
                }
            }
        }
    };
    let gzip = match checked {
        Ok(Ok(Some(gzip))) => gzip,
        Ok(Ok(None)) => return Err(ExecError::Incomplete),
        Ok(Err(e)) => return Err(ExecError::Read(e)),
        Err(e) => return Err(ExecError::Read(e.to_string())),
    };
    let path = x.file.to_path_buf();
    run_reading(x, before, after, begun, move |tx| read(&path, gzip, &tx)).await
}

/// Runs what `out` gives instead of the file: a tool's output (`pg_restore -f -`, an archive
/// written as SQL). It is read once, to its end, so only the trailer at its end is checked, as a
/// file's is again before `COMMIT`; `out` must answer an error rather than its end when the tool
/// failed, so that a failed tool's output is rolled back, never committed. `x.file` is not read.
pub async fn run_piped(x: Exec<'_>, out: Box<dyn Read + Send>) -> Result<Done, ExecError> {
    run_reading(x, &[], &[], false, move |tx| {
        let n = Arc::new(AtomicU64::new(0));
        read_from(Box::new(Counted { inner: out, n: Arc::clone(&n) }), &n, &tx);
    })
    .await
}

/// [`run_piped`] on a PostgreSQL connection whose transaction the caller has begun, as
/// [`run_begun`] runs a file.
pub async fn run_piped_begun(x: Exec<'_>, out: Box<dyn Read + Send>) -> Result<Done, ExecError> {
    run_reading(x, &[], &[], true, move |tx| {
        let n = Arc::new(AtomicU64::new(0));
        read_from(Box::new(Counted { inner: out, n: Arc::clone(&n) }), &n, &tx);
    })
    .await
}

/// The run itself, its bytes from `reader` (on a blocking thread) into the channel it is given.
async fn run_reading(
    x: Exec<'_>,
    before: &[String],
    after: &[String],
    begun: bool,
    reader: impl FnOnce(mpsc::Sender<Chunk>) + Send + 'static,
) -> Result<Done, ExecError> {
    let maker = x.maker;
    let (tx, rx) = mpsc::channel(4);
    tokio::task::spawn_blocking(move || reader(tx));
    let dialect = x.conn.dialect();
    let transaction = match dialect {
        Dialect::Postgres => Some(&b"BEGIN"[..]),
        Dialect::Sqlite => Some(&b"BEGIN IMMEDIATE"[..]),
        Dialect::MySql => None,
    };
    let mut r = Runner {
        conn: x.conn,
        filter: x.filter,
        progress: x.progress,
        gate: x.gate,
        dialect,
        split: Splitter::new(dialect),
        rx,
        eof: false,
        maker,
        tail: Vec::new(),
        batch: Batch::new(BATCH_BYTES),
        done: Done::default(),
    };
    if x.gate.cancelled() {
        return Err(ExecError::Cancelled);
    }
    if dialect == Dialect::Postgres && !begun {
        // Lets the server notice within a second that dbee went away and roll back (14+; an
        // older server refuses the name, and the import goes on without it).
        let _ = x.conn.import_statement(b"SET client_connection_check_interval = 1000").await;
    }
    if let Some(begin) = transaction.filter(|_| !begun) {
        x.conn.import_statement(begin).await.map_err(|e| r.db_error(None, String::new(), e))?;
    }
    let mut ran = Ok(());
    for sql in before {
        if let Err(e) = x.conn.import_statement(sql.as_bytes()).await {
            ran = Err(r.db_error(None, sql.clone(), e));
            break;
        }
    }
    let ran = match ran {
        Ok(()) => r.all().await,
        failed => failed,
    };
    let ran = match ran {
        Ok(()) => r.held_back(dialect, after).await,
        failed => failed,
    };
    let ran = match ran {
        Ok(()) if !r.filter.file_unchanged() => Err(ExecError::Changed),
        other => other,
    };
    match (ran, transaction) {
        (Ok(()), Some(_)) => {
            if !x.gate.commit() {
                rollback(x.conn).await;
                return Err(ExecError::Cancelled);
            }
            // From here a cancel no longer stops the run: the transfer says so.
            x.progress.set_step(Some(Step::Committing));
            match x.conn.import_statement(b"COMMIT").await {
                Ok(_) => Ok(r.done),
                Err(DbError::Server(error)) => {
                    let known = classify_server(&error);
                    Err(ExecError::Server { line: 0, statement: "COMMIT".into(), error, known })
                }
                Err(e) => Err(ExecError::CommitUnknown(e)),
            }
        }
        (Ok(()), None) => Ok(r.done),
        (Err(e), Some(_)) => {
            rollback(x.conn).await;
            Err(e)
        }
        (Err(e), None) => Err(e),
    }
}

async fn rollback(conn: &dyn Connection) {
    let _ = tokio::time::timeout(ROLLBACK_WAIT, conn.import_statement(b"ROLLBACK")).await;
}

/// Whether the file is complete: `Some(gzip)` when its trailer is there, `None` when not.
/// Stops with an error once `stopped` is set.
fn check(path: &Path, maker: Maker, stopped: &AtomicBool) -> Result<Option<bool>, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut head = [0u8; 2];
    let n = read_full(&mut f, &mut head).map_err(|e| e.to_string())?;
    let gzip = is_gzip(head.get(..n).unwrap_or(&[]));
    let tail = if gzip {
        f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        let mut d = flate2::read::MultiGzDecoder::new(BufReader::new(f));
        let mut tail = Vec::with_capacity(trailer::TAIL.saturating_mul(3));
        let mut buf = vec![0u8; CHUNK];
        loop {
            if stopped.load(Ordering::Relaxed) {
                return Err("stopped".into());
            }
            match d.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    tail.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                    if tail.len() > trailer::TAIL.saturating_mul(2) {
                        tail.drain(..tail.len().saturating_sub(trailer::TAIL));
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                // Gzip data that ends early or is damaged: the file is not whole.
                Err(_) => return Ok(None),
            }
        }
        tail
    } else {
        let len = f.metadata().map_err(|e| e.to_string())?.len();
        let from = len.saturating_sub(trailer::TAIL as u64);
        f.seek(SeekFrom::Start(from)).map_err(|e| e.to_string())?;
        let mut tail = Vec::with_capacity(trailer::TAIL);
        f.take(trailer::TAIL as u64).read_to_end(&mut tail).map_err(|e| e.to_string())?;
        tail
    };
    Ok(trailer::complete(maker, &tail).then_some(gzip))
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(buf.get_mut(n..).unwrap_or(&mut [])) {
            Ok(0) => break,
            Ok(k) => n = n.saturating_add(k),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// A chunk of the file's (decompressed) bytes, and the file's bytes read so far.
type Chunk = Result<(Vec<u8>, u64), String>;

/// Counts the bytes read from the file under a decoder.
struct Counted<R> {
    inner: R,
    n: Arc<AtomicU64>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.n.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// The first statement or client line of the file at `path` (gzipped or not) that `filter`
/// refuses, as the run would refuse it ([`ExecError::Refused`]), found before anything of the file
/// runs; nothing is sent anywhere. A file that cannot be split is left to the run, which says
/// where. [`ExecError::Cancelled`] once `quit` is set.
pub fn first_refused(path: &Path, dialect: Dialect, filter: &mut dyn Filter, quit: &AtomicBool) -> Result<(), ExecError> {
    let mut f = File::open(path).map_err(|e| ExecError::Read(e.to_string()))?;
    let mut head = [0u8; 2];
    let n = read_full(&mut f, &mut head).map_err(|e| ExecError::Read(e.to_string()))?;
    let gzip = is_gzip(head.get(..n).unwrap_or(&[]));
    f.seek(SeekFrom::Start(0)).map_err(|e| ExecError::Read(e.to_string()))?;
    let mut r: Box<dyn Read> = if gzip { Box::new(flate2::read::MultiGzDecoder::new(BufReader::new(f))) } else { Box::new(BufReader::new(f)) };
    let mut split = Splitter::new(dialect);
    let mut buf = vec![0u8; CHUNK];
    let mut eof = false;
    loop {
        loop {
            let piece = match split.next_piece() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(_) => return Ok(()),
            };
            match piece {
                Piece::Statement(st) => match filter.statement(&st) {
                    Verdict::Refuse { why } => return Err(ExecError::Refused { why, line: st.line, statement: statement_head(&st.text) }),
                    Verdict::Drop { .. } if st.copy_from_stdin => {
                        return Err(ExecError::Refused {
                            why: "a COPY whose data would not be read".into(),
                            line: st.line,
                            statement: statement_head(&st.text),
                        });
                    }
                    _ => {}
                },
                Piece::Line(l) => match filter.line(&l) {
                    Verdict::Drop { .. } => {}
                    Verdict::Refuse { why } => return Err(ExecError::Refused { why, line: l.line, statement: statement_head(&l.text) }),
                    Verdict::Pass | Verdict::Rewrite { .. } => {
                        return Err(ExecError::Refused {
                            why: "a client command line is never sent to the server".into(),
                            line: l.line,
                            statement: statement_head(&l.text),
                        });
                    }
                },
                Piece::CopyData { .. } | Piece::CopyEnd { .. } => {}
            }
        }
        if eof {
            return Ok(());
        }
        if quit.load(Ordering::Relaxed) {
            return Err(ExecError::Cancelled);
        }
        match r.read(&mut buf) {
            Ok(0) => {
                eof = true;
                split.finish();
            }
            Ok(k) => {
                if split.push(buf.get(..k).unwrap_or(&[])).is_err() {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // A gzip stream that ends early or is damaged: the run says so.
            Err(_) => return Ok(()),
        }
    }
}

/// Reads the file into `tx` in chunks; the channel's end is the file's. Stops when the run
/// stops listening.
fn read(path: &Path, gzip: bool, tx: &mpsc::Sender<Chunk>) {
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            let _ = tx.blocking_send(Err(e.to_string()));
            return;
        }
    };
    let n = Arc::new(AtomicU64::new(0));
    let counted = Counted { inner: f, n: Arc::clone(&n) };
    let r: Box<dyn Read> = if gzip { Box::new(flate2::read::MultiGzDecoder::new(BufReader::new(counted))) } else { Box::new(counted) };
    read_from(r, &n, tx);
}

/// Reads `r` into `tx` in chunks, each with `n`, the bytes read so far; the channel's end is
/// `r`'s. Stops when the run stops listening.
fn read_from(mut r: Box<dyn Read + '_>, n: &AtomicU64, tx: &mpsc::Sender<Chunk>) {
    loop {
        let mut buf = vec![0u8; CHUNK];
        let got = match r.read(&mut buf) {
            Ok(0) => return,
            Ok(k) => {
                buf.truncate(k);
                Ok((buf, n.load(Ordering::Relaxed)))
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => Err(e.to_string()),
        };
        let failed = got.is_err();
        if tx.blocking_send(got).is_err() || failed {
            return;
        }
    }
}

struct Runner<'a> {
    conn: &'a dyn Connection,
    filter: &'a mut dyn Filter,
    progress: &'a Progress,
    gate: &'a ApplyGate,
    dialect: Dialect,
    split: Splitter,
    rx: mpsc::Receiver<Chunk>,
    eof: bool,
    /// Whose trailer the run must see at the end of the bytes it read.
    maker: Maker,
    /// The last bytes the run read, at most `2 × trailer::TAIL`.
    tail: Vec<u8>,
    /// Postgres: statements waiting to be sent as one pipeline.
    batch: Batch,
    done: Done,
}

/// Postgres statements waiting to be sent as one pipeline, each with its line and head.
#[derive(Default)]
struct Batch {
    texts: Vec<Vec<u8>>,
    at: Vec<(u64, String)>,
    bytes: usize,
    cap: usize,
}

impl Batch {
    fn new(cap: usize) -> Batch {
        Batch { cap, ..Batch::default() }
    }

    /// Whether the waiting statements must be sent before one of `len` bytes joins them.
    fn full_for(&self, len: usize) -> bool {
        !self.texts.is_empty() && (self.texts.len() >= PIPELINE || self.bytes.saturating_add(len) > self.cap)
    }

    fn push(&mut self, text: Vec<u8>, line: u64, head: String) {
        self.bytes = self.bytes.saturating_add(text.len());
        self.texts.push(text);
        self.at.push((line, head));
    }

    fn take(&mut self) -> (Vec<Vec<u8>>, Vec<(u64, String)>) {
        self.bytes = 0;
        (std::mem::take(&mut self.texts), std::mem::take(&mut self.at))
    }
}

impl Runner<'_> {
    /// The next piece, reading more of the file as needed; `None` at the file's end.
    async fn piece(&mut self) -> Result<Option<Piece>, ExecError> {
        loop {
            if let Some(p) = self.split.next_piece().map_err(ExecError::Split)? {
                return Ok(Some(p));
            }
            if self.eof {
                return Ok(None);
            }
            match self.rx.recv().await {
                Some(Ok((data, read))) => {
                    self.progress.bytes.store(read, Ordering::Relaxed);
                    self.keep_tail(&data);
                    self.split.push(&data).map_err(ExecError::Split)?;
                }
                Some(Err(e)) => return Err(ExecError::Read(e)),
                None => {
                    self.eof = true;
                    self.split.finish();
                }
            }
        }
    }

    async fn all(&mut self) -> Result<(), ExecError> {
        if self.dialect == Dialect::MySql {
            self.session_state(0, String::new()).await?;
        }
        while let Some(p) = self.piece().await? {
            if self.gate.cancelled() {
                return Err(ExecError::Cancelled);
            }
            match p {
                Piece::Statement(st) => self.statement(st).await?,
                Piece::Line(l) => match self.filter.line(&l) {
                    Verdict::Drop { .. } => self.done.dropped = self.done.dropped.saturating_add(1),
                    Verdict::Refuse { why } => return Err(ExecError::Refused { why, line: l.line, statement: statement_head(&l.text) }),
                    Verdict::Pass | Verdict::Rewrite { .. } => {
                        return Err(ExecError::Refused {
                            why: "a client command line is never sent to the server".into(),
                            line: l.line,
                            statement: statement_head(&l.text),
                        });
                    }
                },
                // COPY data outside a COPY: the statement before it was not run as one.
                Piece::CopyData { .. } | Piece::CopyEnd { .. } => {
                    return Err(ExecError::Refused { why: "COPY data after a COPY that was not run".into(), line: 0, statement: String::new() });
                }
            }
        }
        self.flush().await?;
        // The file may have changed since its completeness was checked: what counts is the end
        // of the bytes this run read and ran.
        if !trailer::complete(self.maker, &self.tail) {
            return Err(ExecError::Incomplete);
        }
        Ok(())
    }

    /// Keeps the last [`trailer::TAIL`] bytes read (or more, up to twice that).
    fn keep_tail(&mut self, data: &[u8]) {
        let keep = trailer::TAIL;
        if data.len() >= keep {
            self.tail.clear();
            self.tail.extend_from_slice(data.get(data.len().saturating_sub(keep)..).unwrap_or(&[]));
            return;
        }
        self.tail.extend_from_slice(data);
        if self.tail.len() > keep.saturating_mul(2) {
            self.tail.drain(..self.tail.len().saturating_sub(keep));
        }
    }

    async fn statement(&mut self, mut st: Statement) -> Result<(), ExecError> {
        let head = statement_head(&st.text);
        let text = match self.filter.statement(&st) {
            // Moved, not copied: a waiting pipeline holds each statement's text once.
            Verdict::Pass => std::mem::take(&mut st.text),
            Verdict::Rewrite { text, .. } => text,
            Verdict::Drop { why } => {
                self.done.dropped = self.done.dropped.saturating_add(1);
                if why == SETTING_UNKNOWN
                    && let Some(name) = setting_of(&st)
                    && !self.done.settings_dropped.contains(&name)
                    && self.done.settings_dropped.len() < SETTINGS_KEPT
                {
                    self.done.settings_dropped.push(name);
                }
                if st.copy_from_stdin {
                    return Err(ExecError::Refused { why: "a COPY whose data would not be read".into(), line: st.line, statement: head });
                }
                return Ok(());
            }
            Verdict::Refuse { why } => return Err(ExecError::Refused { why, line: st.line, statement: head }),
        };
        self.progress.set_object(Some(statement_object(&text)));
        if st.copy_from_stdin {
            self.flush().await?;
            return self.copy(st.line, head, &text).await;
        }
        self.done.statements = self.done.statements.saturating_add(1);
        if self.dialect == Dialect::Postgres {
            if self.batch.full_for(text.len()) {
                self.flush().await?;
            }
            self.batch.push(text, st.line, head);
            return Ok(());
        }
        let own = self.sqlite_own(&text);
        let conn = self.conn;
        let done = conn.import_statement(&text).await.map_err(|e| self.db_error(Some(st.line), head.clone(), e))?;
        if !own {
            self.rows(done.rows_affected.unwrap_or(0));
        }
        if self.dialect == Dialect::MySql {
            if let Some(no_escapes) = done.no_backslash_escapes {
                if no_escapes && let Err(why) = self.filter.session("NO_BACKSLASH_ESCAPES", &[]) {
                    return Err(ExecError::Refused { why, line: st.line, statement: head });
                }
                let reading = Reading { backslash_escapes: !no_escapes, ..self.split.reading() };
                self.split.set_reading(reading);
            }
            if st.keywords.first().is_some_and(|k| k == "SET") {
                self.session_state(st.line, head).await?;
            }
        }
        Ok(())
    }

    /// Reads how the MySQL-family session reads quotes and bytes, and tells the splitter.
    async fn session_state(&mut self, line: u64, head: String) -> Result<(), ExecError> {
        let conn = self.conn;
        let r = conn.run_untyped(SESSION_STATE, QUERY_LIMITS).await.map_err(|e| self.db_error(Some(line), SESSION_STATE.into(), e))?;
        let row = r.rows.first();
        let cell = |i: usize| row.and_then(|r| r.get(i)).and_then(|c| c.clone()).unwrap_or_default();
        let mode = cell(0).to_ascii_uppercase();
        let charset = cell(1).to_ascii_lowercase();
        let (connection, collation) = (cell(2), cell(3));
        if let Err(why) = self.filter.session(&mode, &[&charset, &connection, &collation]) {
            return Err(ExecError::Refused { why, line, statement: head });
        }
        if !CHARSETS.contains(&charset.as_str()) {
            return Err(ExecError::Charset { line, charset });
        }
        let has = |flag: &str| mode.split(',').any(|m| m.trim() == flag);
        self.split.set_reading(Reading { backslash_escapes: !has("NO_BACKSLASH_ESCAPES"), ansi_quotes: has("ANSI_QUOTES") });
        Ok(())
    }

    /// A SQLite statement that writes SQLite's own tables, as a dump's `DELETE FROM
    /// sqlite_sequence`, `INSERT INTO sqlite_stat1 …` and `ANALYZE sqlite_schema` do: its rows are
    /// none of the file's tables', so they are not counted. Read from the statement's first words
    /// (the splitter's names are dotted names only).
    fn sqlite_own(&self, text: &[u8]) -> bool {
        if self.dialect != Dialect::Sqlite {
            return false;
        }
        let head = String::from_utf8_lossy(text.get(..64).unwrap_or(text));
        let words: Vec<&str> = head.split_whitespace().take(3).collect();
        let is = |w: &str, k: &str| w.eq_ignore_ascii_case(k);
        let name = match *words.as_slice() {
            [verb, to, name, ..] if (is(verb, "INSERT") && is(to, "INTO")) || (is(verb, "DELETE") && is(to, "FROM")) => name,
            [verb, name, ..] if is(verb, "ANALYZE") => name,
            _ => return false,
        };
        name.trim_start_matches(['"', '`', '[']).get(..7).is_some_and(|h| h.eq_ignore_ascii_case("sqlite_"))
    }

    fn rows(&mut self, n: u64) {
        self.done.rows = self.done.rows.saturating_add(n);
        self.progress.rows.fetch_add(n, Ordering::Relaxed);
    }

    /// Sends the waiting Postgres statements as one pipeline.
    async fn flush(&mut self) -> Result<(), ExecError> {
        if self.batch.texts.is_empty() {
            return Ok(());
        }
        if self.gate.cancelled() {
            return Err(ExecError::Cancelled);
        }
        let (batch, at) = self.batch.take();
        let conn = self.conn;
        match conn.import_statements(&batch).await {
            Ok(rows) => {
                self.rows(rows);
                Ok(())
            }
            Err((i, e)) => {
                let (line, head) = at.get(i).cloned().unwrap_or_default();
                Err(self.db_error(Some(line), head, e))
            }
        }
    }

    /// `COPY … FROM stdin` with the data the splitter hands out up to its `\.` line.
    async fn copy(&mut self, line: u64, head: String, text: &[u8]) -> Result<(), ExecError> {
        let Ok(sql) = std::str::from_utf8(text) else {
            return Err(ExecError::Split(SplitError::Encoding { line }));
        };
        let (tx, data) = BytesIn::channel(4);
        let conn = self.conn;
        let copying = conn.copy_in(sql, data);
        let fed = self.feed(tx, line);
        let (copied, fed) = tokio::join!(copying, fed);
        fed?;
        let rows = copied.map_err(|e| self.db_error(Some(line), head, e))?;
        self.done.statements = self.done.statements.saturating_add(1);
        self.rows(rows);
        Ok(())
    }

    /// Hands the COPY data up to its `\.` line to `tx`; `tx` is dropped at the end, which ends
    /// the data.
    async fn feed(&mut self, tx: mpsc::Sender<Vec<u8>>, line: u64) -> Result<(), ExecError> {
        loop {
            match self.piece().await? {
                Some(Piece::CopyData { data, .. }) => {
                    if tx.send(data).await.is_err() {
                        // The COPY ended on the server: its error is the one to report.
                        return Ok(());
                    }
                }
                Some(Piece::CopyEnd { .. }) => return Ok(()),
                Some(_) | None => return Err(ExecError::Split(SplitError::Cut { line, what: Cut::CopyData })),
            }
        }
    }

    /// Runs the caller's `after` and then what the filter held back for the end
    /// ([`Filter::before_commit`]), after the file's last statement: on PostgreSQL first
    /// `SET CONSTRAINTS ALL IMMEDIATE`, so that a deferred key the rows break fails here, before
    /// anything held back runs, and not at `COMMIT`.
    async fn held_back(&mut self, dialect: Dialect, after: &[String]) -> Result<(), ExecError> {
        let held = self.filter.before_commit();
        if held.is_empty() && after.is_empty() {
            return Ok(());
        }
        let mut all: Vec<(Option<u64>, Vec<u8>)> = Vec::with_capacity(held.len().saturating_add(after.len()).saturating_add(1));
        if dialect == Dialect::Postgres {
            all.push((None, b"SET CONSTRAINTS ALL IMMEDIATE".to_vec()));
        }
        all.extend(after.iter().map(|sql| (None, sql.as_bytes().to_vec())));
        all.extend(held.into_iter().map(|(line, sql)| (Some(line), sql)));
        for (line, sql) in all {
            if self.gate.cancelled() {
                return Err(ExecError::Cancelled);
            }
            if let Err(e) = self.conn.import_statement(&sql).await {
                return Err(self.db_error(line, statement_head(&sql), e));
            }
            self.done.statements = self.done.statements.saturating_add(1);
        }
        Ok(())
    }

    fn db_error(&self, line: Option<u64>, statement: String, e: DbError) -> ExecError {
        match e {
            DbError::Cancelled => ExecError::Cancelled,
            DbError::Server(s) if s.meaning == Some(Meaning::Interrupted) && self.gate.cancelled() => ExecError::Cancelled,
            DbError::Server(error) => {
                let known = classify_server(&error);
                ExecError::Server { line: line.unwrap_or(0), statement, error, known }
            }
            error => ExecError::Db { line, error },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(code: &str, message: &str) -> ServerError {
        ServerError { code: code.into(), code_label: None, message: message.into(), detail: None, hint: None, position: None, meaning: None }
    }

    /// The sequence values a file of rows sets are held until its rows are in, at most
    /// 16 MiB of statement text in all: past it the file is refused, whatever the
    /// statements' count.
    #[test]
    fn held_sequence_values_are_capped_by_their_bytes() {
        let (tables, sequences) = (Vec::new(), vec!["seq".to_owned()]);
        let rows = dbee_sql::dumpfilter::postgres::Rows { schema: "s", tables: &tables, sequences: &sequences };
        let target =
            dbee_sql::dumpfilter::postgres::Target { keep_owners: false, file_has_drops: false, schemas: &[], settings: None, rows: Some(rows) };
        let mut f = RowsFilter::new(target);
        let wide = format!("SELECT pg_catalog.setval('s.seq', 1, true{});", " ".repeat(1 << 20));
        let mut refused = false;
        for st in crate::plan::statements_of(&wide.repeat(20)).unwrap() {
            match f.statement(&st) {
                Verdict::Drop { .. } => {}
                Verdict::Refuse { .. } => {
                    refused = true;
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(refused, "20 MiB of held sequence values pass");
        assert!(f.held.iter().map(|(_, t)| t.len()).sum::<usize>() <= 16 << 20);
    }

    #[test]
    fn known_cause_from_server_code() {
        let cases = [
            ("42704", "role \"app_owner\" does not exist", Some((Cause::RoleMissing, Some("app_owner")))),
            ("42704", "unrecognized configuration parameter \"transaction_timeout\"", Some((Cause::OlderTarget, Some("transaction_timeout")))),
            ("22023", "role \"app_owner\" does not exist", Some((Cause::RoleMissing, Some("app_owner")))),
            ("42704", "type \"x\" does not exist", None),
            ("55P03", "could not obtain lock on relation \"orders\"", Some((Cause::LockTimeout, Some("orders")))),
            ("55P03", "canceling statement due to lock timeout", Some((Cause::LockTimeout, None))),
            ("40P01", "deadlock detected", Some((Cause::Deadlock, None))),
            ("1213", "Deadlock found when trying to get lock; try restarting transaction", Some((Cause::Deadlock, None))),
            ("1205", "Lock wait timeout exceeded; try restarting transaction", Some((Cause::LockTimeout, None))),
            ("1449", "The user specified as a definer ('app'@'%') does not exist", Some((Cause::DefinerMissing, Some("'app'@'%'")))),
            (
                "1227",
                "Access denied; you need (at least one of) the SUPER or SET_USER_ID privilege(s) for this operation",
                Some((Cause::DefinerNotAllowed, None)),
            ),
            ("1193", "Unknown system variable 'transaction_isolation'", Some((Cause::OlderTarget, Some("transaction_isolation")))),
            ("42601", "syntax error at or near \"role \"x\" does not exist\"", None),
        ];
        for (code, message, want) in cases {
            let got = classify_server(&server(code, message)).map(|c| (c.cause, c.object));
            let want = want.map(|(c, o)| (c, o.map(str::to_owned)));
            assert_eq!(got, want, "{code} {message}");
        }
    }

    #[test]
    fn executor_object_ends_a_cut_statement_with_an_ellipsis() {
        assert_eq!(statement_object(b"CREATE TABLE public.t (\n    a integer\n)"), "CREATE TABLE public.t ( a integer )");
        let long = format!("INSERT INTO public.t VALUES ({})", "1, ".repeat(100));
        let o = statement_object(long.as_bytes());
        assert!(o.ends_with('…'), "{o}");
        assert!(o.chars().count() <= OBJECT_CHARS + 1, "{o}");
        assert!(o.starts_with("INSERT INTO public.t VALUES (1,"), "{o}");
        // A single word longer than the room is cut inside.
        let word = "x".repeat(200);
        let o = statement_object(word.as_bytes());
        assert_eq!(o.chars().count(), OBJECT_CHARS + 1);
        assert!(o.ends_with('…'));
        // A statement far longer than what is read is cut even when its words fit.
        let spaces = format!("SELECT{}1", " ".repeat(10_000));
        assert_eq!(statement_object(spaces.as_bytes()), "SELECT…");
    }

    #[test]
    fn statement_head_is_the_first_120_characters() {
        let s = "é".repeat(500);
        assert_eq!(statement_head(s.as_bytes()).chars().count(), STATEMENT_CHARS);
        assert_eq!(statement_head(b"SELECT 1"), "SELECT 1");
    }

    #[test]
    fn batch_is_sent_before_it_passes_its_byte_cap() {
        let mut b = Batch::new(100);
        assert!(!b.full_for(1000), "a statement over the cap goes alone, not refused");
        b.push(vec![b'x'; 60], 1, String::new());
        assert!(!b.full_for(40));
        assert!(b.full_for(41));
        b.push(vec![b'x'; 40], 2, String::new());
        assert!(b.full_for(1));
        let (texts, at) = b.take();
        assert_eq!((texts.len(), at.len()), (2, 2));
        assert!(!b.full_for(100));
        let mut b = Batch::new(usize::MAX);
        for i in 0..PIPELINE {
            assert!(!b.full_for(1));
            b.push(vec![b'x'], i as u64, String::new());
        }
        assert!(b.full_for(1), "and by its count");
    }

    #[test]
    fn gzip_by_its_magic_bytes() {
        assert!(is_gzip(&[0x1f, 0x8b, 8]));
        assert!(!is_gzip(b"--"));
        assert!(!is_gzip(&[0x1f]));
    }
}
