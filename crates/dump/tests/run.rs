//! The tool runner: the run folder and its password files, the
//! sweep, the clean environment, the pipes, the output ring, cancel and kill on drop; and the
//! password files and `--` read by the real tools. The stand-in tools are shell scripts, so these
//! tests run on Unix only.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use dbee_config::SslMode;
use dbee_dump::command::{ToolCommand, mysql, pg};
use dbee_dump::run::{self, Cause, Exit, Limits, RunError};
use dbee_dump::secrets::RunDir;
use dbee_dump::tls::{TlsInput, ToolTls, Via, tls_plan};
use dbee_dump::tools::{Found, ToolEnv, ToolFamily, Version, search};

// ---- helpers -----------------------------------------------------------------------------------

/// A fresh folder under `target/dump-run/`.
fn scratch(name: &str) -> PathBuf {
    let dir = dbee_testkit::repo_root().join("target").join("dump-run").join(dbee_testkit::unique(name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An executable script `dir/name` with `body` after `#!/bin/sh`.
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let _writing = FORKS.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Held for writing while a stub is written, for reading while a tool starts: a test on another
/// thread that forked while this one's script was still open for writing would hold that
/// descriptor in its child until the child runs its program, and starting the script then fails
/// with `ETXTBSY` ("Text file busy"). Only freshly written stubs meet this.
static FORKS: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// `run::start`, never while a stub is being written.
fn start(cmd: ToolCommand, limits: Limits, on_line: Option<run::OnLine>) -> Result<run::Running, RunError> {
    let _forking = FORKS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    run::start(cmd, limits, on_line)
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn alive(pid: u32) -> bool {
    // A zombie still has its /proc entry; its state is `Z`.
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.rsplit(')').next().unwrap_or("").trim_start().starts_with('Z'))
}

/// Postgres 18's `pg_dump`, exactly that major.
fn pg_dump_18() -> Option<PathBuf> {
    // The search starts programs: never while a stub is being written.
    let _forking = FORKS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = ToolEnv::of_this_machine(Vec::new(), Vec::new());
    search(&env, ToolFamily::Postgres)
        .found
        .into_iter()
        .find(|f: &Found| f.reported.as_ref().is_some_and(|r| r.version.major == 18))
        .map(|f| f.path_of("pg_dump"))
}

/// `name` beside the first `mysqldump` that reports MySQL itself: a MariaDB package's
/// `mysqldump` or `my_print_defaults`, earlier on `PATH`, is never taken for MySQL's.
fn mysql_tool(name: &str) -> Option<PathBuf> {
    let _forking = FORKS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = ToolEnv::of_this_machine(Vec::new(), Vec::new());
    search(&env, ToolFamily::Mysql)
        .found
        .into_iter()
        .find(|f: &Found| f.tool == "mysqldump" && f.reported.as_ref().is_some_and(|r| r.family == ToolFamily::Mysql))
        .map(|f| f.path_of(name))
        .filter(|p| p.is_file())
}

/// A run's lines through `on_line` as they come.
fn line_channel() -> (Option<run::OnLine>, mpsc::Receiver<String>) {
    let (tx, rx) = mpsc::channel();
    (Some(Box::new(move |l: &str| drop(tx.send(l.to_owned())))), rx)
}

// ---- the folder and the password files ---------------------------------------------------------

#[test]
fn password_files_are_0600_in_a_0700_folder_and_removed() {
    let base = scratch("files");
    let run = RunDir::create(&base).unwrap();
    let dir = run.path().to_path_buf();
    let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
    let rest = name.strip_prefix(&format!("dbee-{}-", std::process::id())).unwrap();
    assert!(rest.len() == 16 && rest.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{name}");
    assert_eq!(dir.parent(), Some(base.as_path()));
    assert_eq!(mode(&dir), 0o700);
    let pgpass = run.pgpass("pw:1").unwrap();
    let my_cnf = run.my_cnf("pw\"1").unwrap();
    let empty = run.empty_login_file().unwrap();
    for f in [&pgpass, &my_cnf, &empty] {
        assert_eq!(mode(f), 0o600, "{}", f.display());
        assert_eq!(f.parent(), Some(dir.as_path()));
    }
    assert_eq!(std::fs::read(&empty).unwrap(), b"");
    // A second file of the same kind is never written over: it is made new each time.
    assert!(run.pgpass("other").is_err());
    let other = RunDir::create(&base).unwrap();
    assert_ne!(other.path(), dir);
    drop(run);
    assert!(!dir.exists());
    drop(other);
    assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
}

#[test]
fn sweep_removes_only_own_dead_folders_never_follows_links() {
    let base = scratch("sweep");
    let outside = scratch("sweep-outside");
    let make = |name: &str, files: &[&str]| {
        let d = base.join(name);
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        for f in files {
            std::fs::write(d.join(f), "x").unwrap();
        }
        d
    };
    // Its process is gone: the lock is free.
    let dead = make("dbee-4000001-0123456789abcdef", &["lock", "pgpass", "my.cnf"]);
    // Live in this process: another RunDir holds its lock.
    let live = RunDir::create(&base).unwrap();
    std::fs::write(live.path().join("pgpass"), "x").unwrap();
    // Not dbee's own: a file of another name, a wrong name, a folder others may enter.
    let foreign = make("dbee-4000002-0123456789abcdef", &["lock", "notes.txt"]);
    let short = make("dbee-4000003-0123", &["lock"]);
    let upper = make("dbee-4000004-0123456789ABCDEF", &["lock"]);
    let open = make("dbee-4000005-0123456789abcdef", &["lock"]);
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Links: a folder name that is a link, a lock that is a link, a file that is a link. The folder
    // linked to is private and holds only a run folder's names, so only the link check keeps it.
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(outside.join("lock"), "keep").unwrap();
    std::fs::write(outside.join("pgpass"), "keep").unwrap();
    std::os::unix::fs::symlink(&outside, base.join("dbee-4000006-0123456789abcdef")).unwrap();
    let lock_link = make("dbee-4000007-0123456789abcdef", &[]);
    std::os::unix::fs::symlink(outside.join("lock"), lock_link.join("lock")).unwrap();
    let file_link = make("dbee-4000008-0123456789abcdef", &["lock"]);
    std::os::unix::fs::symlink(outside.join("pgpass"), file_link.join("pgpass")).unwrap();
    // Made a moment ago and not yet locked: its process may be about to lock it.
    let young = make("dbee-4000009-0123456789abcdef", &[]);
    // A sub-folder is not dbee's either.
    let nested = make("dbee-4000010-0123456789abcdef", &["lock"]);
    std::fs::create_dir(nested.join("pgpass")).unwrap();

    // Its lock was let go long ago; the live one is as old, and its lock is held.
    let an_hour = Duration::from_secs(3600);
    std::fs::File::open(&dead).unwrap().set_modified(std::time::SystemTime::now() - an_hour).unwrap();
    std::fs::File::open(live.path()).unwrap().set_modified(std::time::SystemTime::now() - an_hour).unwrap();

    let run = RunDir::create(&base).unwrap();
    assert_eq!(run.sweep_others(), 1);
    assert!(!dead.exists());
    for kept in [live.path(), &foreign, &short, &upper, &open, &lock_link, &file_link, &young, &nested, run.path()] {
        assert!(kept.exists(), "{} was removed", kept.display());
    }
    assert!(base.join("dbee-4000006-0123456789abcdef").symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(outside.join("lock")).unwrap(), "keep");
    assert_eq!(std::fs::read_to_string(outside.join("pgpass")).unwrap(), "keep");
    // The live one's own drop removes it.
    let live_path = live.path().to_path_buf();
    drop(live);
    assert!(!live_path.exists());
}

/// A folder another dbee made a moment ago holds a lock file it has not locked yet: a free lock
/// there is not a dead process, and the folder stays.
#[test]
fn a_new_run_folder_is_not_swept_before_its_lock() {
    let base = scratch("sweep-young");
    let young = base.join("dbee-4000011-0123456789abcdef");
    std::fs::create_dir(&young).unwrap();
    std::fs::set_permissions(&young, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(young.join("lock"), "").unwrap();
    let run = RunDir::create(&base).unwrap();
    assert_eq!(run.sweep_others(), 0);
    assert!(young.join("lock").exists());
}

/// A dead run's folder, with its password file, goes at the next run's sweep once it is half a
/// minute old: the age only covers the moment between making a folder and locking it.
#[test]
fn a_dead_run_folder_goes_after_seconds() {
    let base = scratch("sweep-seconds");
    let dead = base.join("dbee-4000012-0123456789abcdef");
    std::fs::create_dir(&dead).unwrap();
    std::fs::set_permissions(&dead, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(dead.join("lock"), "").unwrap();
    std::fs::write(dead.join("pgpass"), "*:*:*:*:secret").unwrap();
    std::fs::File::open(&dead).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(30)).unwrap();
    let run = RunDir::create(&base).unwrap();
    assert_eq!(run.sweep_others(), 1);
    assert!(!dead.exists());
}

// ---- the process ------------------------------------------------------------------------------

#[test]
fn child_env_has_no_pg_or_mysql_vars() {
    let base = scratch("env");
    let run = RunDir::create(&base).unwrap();
    let env_tool = script(&base, "env-tool", "env; pwd");
    let plan = tls_plan(&TlsInput {
        family: ToolFamily::Postgres,
        tool: Version { major: 18, minor: 0, patch: 0 },
        mode: SslMode::Disable,
        ca: None,
        browse_tls: false,
        via: Via::Direct,
        allow_public_key: false,
        fingerprint: None,
        ssl_fp: false,
    })
    .unwrap();
    let ToolTls::Libpq(tls) = plan else { panic!("{plan:?}") };
    let mut cmd = ToolCommand::new(&env_tool, &run);
    let target = pg::PgTarget { host: "pgnew", port: 5432, forward: None, user: "u", database: "d", application_name: "dbee-export-1" };
    pg::connect(&mut cmd, &run, &target, "secret-pw", &tls).unwrap();
    let mut running = start(cmd, Limits::default(), None).unwrap();
    let mut out = String::new();
    running.take_stdout().unwrap().read_to_string(&mut out).unwrap();
    assert!(running.wait().unwrap().success());
    let mut lines: Vec<&str> = out.lines().collect();
    let cwd = lines.pop().unwrap();
    assert_eq!(cwd, run.path().to_str().unwrap());
    let names: Vec<&str> = lines.iter().filter_map(|l| l.split_once('=').map(|(n, _)| n)).collect();
    // The shell adds `PWD`, `SHLVL` and `_` of its own; everything else is dbee's.
    let own: Vec<&str> = names.iter().copied().filter(|n| !["PWD", "SHLVL", "_", "OLDPWD"].contains(n)).collect();
    assert_eq!(own.iter().filter(|n| n.starts_with("PG") || n.starts_with("MYSQL")).copied().collect::<Vec<_>>(), ["PGPASSFILE"], "{out}");
    let mut sorted = own.clone();
    sorted.sort();
    assert_eq!(sorted, ["LANG", "LC_ALL", "PGPASSFILE"], "{out}");
    assert!(!out.contains("secret-pw"));
    // The test's own environment had these (plan/dev/run passes PATH and HOME at least).
    assert!(std::env::var_os("PATH").is_some());
}

#[test]
fn tool_reads_stdin_and_writes_stdout_only() {
    let base = scratch("pipes");
    let run = RunDir::create(&base).unwrap();
    let cat = script(&base, "cat-tool", "echo started >&2; cat; echo done >&2");
    let mut cmd = ToolCommand::new(&cat, &run);
    cmd.stdin = true;
    let mut running = start(cmd, Limits::default(), None).unwrap();
    let mut stdin = running.take_stdin().unwrap();
    let mut stdout = running.take_stdout().unwrap();
    assert!(running.take_stdin().is_none() && running.take_stdout().is_none());
    // More than a pipe holds, with every byte value: written and read at once.
    let data: Vec<u8> = (0..3 * 1024 * 1024).map(|i: u32| (i % 251) as u8).collect();
    let sent = data.clone();
    let writer = std::thread::spawn(move || {
        stdin.write_all(&sent).unwrap();
    });
    let mut got = Vec::new();
    stdout.read_to_end(&mut got).unwrap();
    writer.join().unwrap();
    let ended = running.wait().unwrap();
    assert!(ended.success());
    assert!(got == data, "stdout differs: {} bytes", got.len());
    assert_eq!(ended.lines, ["started", "done"]);
    // Nothing but the run's own files in its folder.
    assert_eq!(std::fs::read_dir(run.path()).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>(), ["lock"]);

    // Without stdin the tool reads an empty input; without stdout dbee gets none.
    let mut cmd = ToolCommand::new(&cat, &run);
    cmd.stdout = false;
    let mut running = start(cmd, Limits::default(), None).unwrap();
    assert!(running.take_stdin().is_none() && running.take_stdout().is_none());
    assert!(running.wait().unwrap().success());

    // A program that is not there is an error naming the tool, not a panic.
    let cmd = ToolCommand::new(base.join("no-such-tool"), &run);
    match start(cmd, Limits::default(), None) {
        Err(RunError::Start { tool, .. }) => assert_eq!(tool, "no-such-tool"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn tool_output_is_ringed_and_hides_the_password() {
    let base = scratch("ring");
    let run = RunDir::create(&base).unwrap();
    let noisy = script(
        &base,
        "noisy",
        "i=0; while [ $i -lt 500 ]; do echo \"line $i\" >&2; i=$((i+1)); done; \
         head -c 100000 /dev/zero | tr '\\0' x >&2; echo >&2; echo 'login with hunter22 failed' >&2; exit 3",
    );
    let mut cmd = ToolCommand::new(&noisy, &run);
    cmd.hide.push("hunter22".into());
    let limits = Limits { ring_lines: 50, ring_bytes: 16 * 1024, ..Limits::default() };
    let (on_line, rx) = line_channel();
    let ended = start(cmd, limits, on_line).unwrap().wait().unwrap();
    assert_eq!(ended.exit, Exit::Code(3));
    assert!(!ended.success());
    assert!(ended.lines.len() <= 50 && ended.lines.iter().map(String::len).sum::<usize>() <= 16 * 1024);
    assert_eq!(ended.lines.last().unwrap(), &format!("login with {} failed", run::HIDDEN));
    assert!(ended.lines.iter().all(|l| l.len() <= limits.line_bytes + run::CUT.len()));
    assert!(ended.dropped > 450);
    let seen: Vec<String> = rx.try_iter().collect();
    assert_eq!(seen.len(), 502);
    assert!(seen.iter().all(|l| !l.contains("hunter22")));
    assert_eq!(ended.first_line(), format!("login with {} failed", run::HIDDEN));
}

#[test]
fn cancel_sends_sigterm_then_sigkill() {
    let base = scratch("cancel");
    let run = RunDir::create(&base).unwrap();
    // Notes the TERM and carries on: only the KILL ends it.
    let stubborn = script(&base, "stubborn", "trap 'echo got-term >&2' TERM; echo ready >&2; while :; do sleep 0.05; done");
    let limits = Limits { grace: Duration::from_millis(800), ..Limits::default() };
    let (on_line, rx) = line_channel();
    let running = start(ToolCommand::new(&stubborn, &run), limits, on_line).unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), "ready");
    let canceller = running.canceller();
    let at = Instant::now();
    canceller.cancel();
    canceller.cancel();
    let ended = running.wait().unwrap();
    let took = at.elapsed();
    assert_eq!(ended.exit, Exit::Signal(9), "{ended:?}");
    assert!(ended.cancelled);
    assert!(ended.lines.iter().any(|l| l == "got-term"), "{:?}", ended.lines);
    assert!(took >= limits.grace && took < limits.grace + Duration::from_secs(3), "{took:?}");

    // A tool that ends on TERM ends at once, by that signal.
    let polite = script(&base, "polite", "echo ready >&2; exec sleep 30");
    let (on_line, rx) = line_channel();
    let running = start(ToolCommand::new(&polite, &run), Limits::default(), on_line).unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), "ready");
    let at = Instant::now();
    running.canceller().cancel();
    let ended = running.wait().unwrap();
    assert_eq!(ended.exit, Exit::Signal(15));
    assert!(at.elapsed() < Duration::from_secs(2));

    // Cancelling a tool that already ended does nothing.
    let quick = script(&base, "quick", "exit 0");
    let running = start(ToolCommand::new(&quick, &run), Limits::default(), None).unwrap();
    let canceller = running.canceller();
    let ended = running.wait().unwrap();
    canceller.cancel();
    assert!(ended.success() && !ended.cancelled);
}

#[test]
fn kill_on_drop_kills_the_tool() {
    let base = scratch("drop");
    let run = RunDir::create(&base).unwrap();
    let stubborn = script(&base, "stubborn", "trap '' TERM; echo ready >&2; exec sleep 30");
    let (on_line, rx) = line_channel();
    let running = start(ToolCommand::new(&stubborn, &run), Limits::default(), on_line).unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), "ready");
    let pid = running.pid();
    assert!(alive(pid));
    let at = Instant::now();
    drop(running);
    assert!(at.elapsed() < Duration::from_secs(3));
    // Killed and reaped: no process, not even a zombie, under that pid.
    assert!(!Path::new(&format!("/proc/{pid}")).exists() || !alive(pid));
}

// ---- the real tools read what dbee writes ------------------------------------------------------

/// A stand-in Postgres server on `127.0.0.1` that asks for a clear-text password and gives back
/// the one it received.
fn password_catcher() -> (u16, std::thread::JoinHandle<Option<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        // A tool that ends before it connects must not leave the test waiting for ever.
        listener.set_nonblocking(true).ok()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut s = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        };
        s.set_nonblocking(false).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
        let mut len = [0u8; 4];
        s.read_exact(&mut len).ok()?;
        let mut startup = vec![0u8; u32::from_be_bytes(len) as usize - 4];
        s.read_exact(&mut startup).ok()?;
        // AuthenticationCleartextPassword.
        s.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).ok()?;
        let mut head = [0u8; 5];
        s.read_exact(&mut head).ok()?;
        let mut body = vec![0u8; u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize - 4];
        s.read_exact(&mut body).ok()?;
        let msg = b"SFATAL\0C28P01\0Mstand-in\0\0";
        let mut err = vec![b'E'];
        err.extend_from_slice(&(msg.len() as u32 + 4).to_be_bytes());
        err.extend_from_slice(msg);
        let _ = s.write_all(&err);
        Some(String::from_utf8_lossy(body.strip_suffix(b"\0")?).into_owned())
    });
    (port, handle)
}

#[test]
fn pgpass_escapes_read_by_real_libpq() {
    let pg_dump = dbee_testkit::require_tool!(pg_dump_18(), "pg_dump 18");
    let base = scratch("pgpass");
    for password in [r"a:b\c", r"\:\\::", "*:*:*", "ends with \\", " sp ace #'\""] {
        let run = RunDir::create(&base).unwrap();
        let (port, catcher) = password_catcher();
        let mut cmd = ToolCommand::new(&pg_dump, &run);
        let target = pg::PgTarget { host: "127.0.0.1", port, forward: None, user: "u", database: "d", application_name: "dbee-export-t" };
        let tls = dbee_dump::tls::LibpqTls { sslmode: "disable", root: dbee_dump::tls::Root::Unused, cert_mode: true, via: Via::Direct };
        pg::connect(&mut cmd, &run, &target, password, &tls).unwrap();
        cmd.flag("--schema-only");
        cmd.stdout = false;
        let ended = start(cmd, Limits::default(), None).unwrap().wait().unwrap();
        assert_eq!(catcher.join().unwrap().as_deref(), Some(password), "{ended:?}");
        assert!(!ended.success());
        assert!(ended.lines.iter().all(|l| !l.contains(password)), "{:?}", ended.lines);
    }
}

/// A connection with no password whose server asks for one: `pg_dump` neither asks on a terminal
/// nor waits, and the run fails as a wrong password, within the deadline.
#[test]
fn an_empty_password_fails_as_password_wrong() {
    let pg_dump = dbee_testkit::require_tool!(pg_dump_18(), "pg_dump 18");
    let base = scratch("nopassword");
    let run = RunDir::create(&base).unwrap();
    let (port, catcher) = password_catcher();
    let mut cmd = ToolCommand::new(&pg_dump, &run);
    let target = pg::PgTarget { host: "127.0.0.1", port, forward: None, user: "u", database: "d", application_name: "dbee-export-t" };
    let tls = dbee_dump::tls::LibpqTls { sslmode: "disable", root: dbee_dump::tls::Root::Unused, cert_mode: true, via: Via::Direct };
    pg::connect(&mut cmd, &run, &target, "", &tls).unwrap();
    cmd.flag("--schema-only");
    cmd.stdout = false;
    let running = start(cmd, Limits::default(), None).unwrap();
    let canceller = running.canceller();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(running.wait());
    });
    let ended = match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(ended) => ended.unwrap(),
        Err(_) => {
            canceller.cancel();
            panic!("pg_dump waited for a password");
        }
    };
    assert!(!ended.success(), "{ended:?}");
    assert_eq!(ended.known().map(|k| k.cause), Some(Cause::PasswordWrong), "{:?}", ended.lines);
    assert_eq!(catcher.join().unwrap(), None, "no password was sent");
}

#[test]
fn my_cnf_escapes_read_by_real_tools() {
    let mariadb_dump = dbee_testkit::require_tool!(dbee_testkit::on_path("mariadb-dump"), "mariadb-dump");
    let print_defaults = dbee_testkit::require_tool!(mysql_tool("my_print_defaults"), "my_print_defaults (MySQL)");
    let base = scratch("mycnf");
    for password in [r#"a"b\c"#, "# not a comment ;", " lead and trail ", "l1\nl2\tt", "'\"'\\\\", "é ünïcode"] {
        let run = RunDir::create(&base).unwrap();
        let my_cnf = run.my_cnf(password).unwrap();
        // MariaDB's own reader, as mariadb-dump would start.
        let mut cmd = ToolCommand::new(&mariadb_dump, &run);
        cmd.option("--defaults-file", &my_cnf).unwrap().flag("--print-defaults");
        let mut running = start(cmd, Limits::default(), None).unwrap();
        let mut out = String::new();
        running.take_stdout().unwrap().read_to_string(&mut out).unwrap();
        assert!(running.wait().unwrap().success());
        let printed = out.lines().skip(1).collect::<Vec<_>>().join("\n");
        assert_eq!(printed.trim_end().strip_prefix("--password="), Some(password.trim_end()), "{out:?}");
        // MySQL's own reader (`-s` shows the password).
        let mut cmd = ToolCommand::new(&print_defaults, &run);
        cmd.option("--defaults-file", &my_cnf).unwrap().flag("-s").flag("client");
        let mut running = start(cmd, Limits::default(), None).unwrap();
        let mut out = String::new();
        running.take_stdout().unwrap().read_to_string(&mut out).unwrap();
        assert!(running.wait().unwrap().success());
        assert_eq!(out.strip_suffix('\n').and_then(|o| o.strip_prefix("--password=")), Some(password), "{out:?}");
    }
}

/// `-- --help` after dbee's arguments: read as an option, the tool would print its help and end
/// 0 without connecting; read as a database name it tries the (closed) port and fails.
#[test]
fn names_after_double_dash_are_not_options_for_real_tools() {
    let mysqldump = dbee_testkit::require_tool!(mysql_tool("mysqldump"), "mysqldump (MySQL)");
    let mariadb_dump = dbee_testkit::require_tool!(dbee_testkit::on_path("mariadb-dump"), "mariadb-dump");
    let base = scratch("dashes");
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for (tool, family) in [(&mysqldump, ToolFamily::Mysql), (&mariadb_dump, ToolFamily::Mariadb)] {
        let run = RunDir::create(&base).unwrap();
        let plain = if family == ToolFamily::Mariadb { "--skip-ssl" } else { "--ssl-mode=DISABLED" };
        let tls = dbee_dump::tls::MyTls { args: vec![plain.into()], note: None };
        let target = mysql::MyTarget { host: "127.0.0.1", port: closed, forward: None, user: "root" };
        let mut cmd = ToolCommand::new(tool, &run);
        mysql::connect(&mut cmd, &run, &target, "pw", &tls).unwrap();
        cmd.names(&["--help", "--xml"]).unwrap();
        let mut running = start(cmd, Limits::default(), None).unwrap();
        let mut out = String::new();
        running.take_stdout().unwrap().read_to_string(&mut out).unwrap();
        let ended = running.wait().unwrap();
        assert!(!ended.success(), "{}: {out}", tool.display());
        assert!(!out.contains("Usage"), "{}: {out}", tool.display());
        assert!(ended.lines.iter().any(|l| l.contains("2003") || l.contains("Can't connect")), "{}: {:?}", tool.display(), ended.lines);
    }
}

/// The output matcher against a real `pg_dump`'s own words (pgnew): a wrong password names the
/// user, a missing database names the database.
#[test]
fn matcher_names_a_wrong_password_and_a_missing_database() {
    let db = dbee_testkit::require_testdb!();
    let pg_dump = dbee_testkit::require_tool!(pg_dump_18(), "pg_dump 18");
    let server = db.server("pgnew").unwrap();
    let base = scratch("matcher");
    let missing = dbee_testkit::unique("m4_missing");
    for (password, database, cause, object) in [
        ("not the password", "dbee", Cause::PasswordWrong, "postgres"),
        (db.password.as_str(), missing.as_str(), Cause::DatabaseMissing, missing.as_str()),
    ] {
        let run = RunDir::create(&base).unwrap();
        let mut cmd = ToolCommand::new(&pg_dump, &run);
        let target =
            pg::PgTarget { host: "127.0.0.1", port: server.port, forward: None, user: "postgres", database, application_name: "dbee-export-t" };
        let tls = dbee_dump::tls::LibpqTls { sslmode: "prefer", root: dbee_dump::tls::Root::Unused, cert_mode: true, via: Via::Direct };
        pg::connect(&mut cmd, &run, &target, password, &tls).unwrap();
        cmd.flag("--schema-only");
        cmd.stdout = false;
        let ended = start(cmd, Limits::default(), None).unwrap().wait().unwrap();
        assert!(!ended.success(), "{:?}", ended.lines);
        let known = ended.known().unwrap_or_else(|| panic!("not classified: {:?}", ended.lines));
        assert_eq!((known.cause, known.object.as_deref()), (cause, Some(object)), "{:?}", ended.lines);
    }
}
