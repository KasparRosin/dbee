//! `database.export` on Postgres: the server's own `pg_dump`, through the
//! connection's SSH tunnel as well as directly, into a file through a part file, with progress,
//! cancel and the tool's failures.
//!
//! The exports dump the seeded database `dbee` and change nothing. A test that needs the tool to
//! wait holds `LOCK TABLE shop.orders` in a client session of its own (`dbee_testkit::hold`):
//! `pg_dump` then waits for its share lock. The exports of this file run one at a time
//! ([`serial`]), so such a lock never holds up another test's export.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use common::{T, TestSession, open, pgnew, pw, save, server_config, session, session_adjusted, session_in, via_ssh_to};
use dbee_config::{ConnectionConfig, SshAuth, SslMode};
use dbee_dump::tools::{Found, ToolEnv, ToolFamily, found_major, search};
use dbee_engine::{JobId, Json, Outcome};
use dbee_testkit::{Server, require_testdb, require_tool, temp_home};
use serde_json::json;

// ---- helpers -----------------------------------------------------------------------------------

static SERIAL: Mutex<()> = Mutex::new(());

/// One export of this file at a time.
fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every log record of this test binary, as text.
static LOG: Mutex<String> = Mutex::new(String::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        let mut log = LOG.lock().unwrap_or_else(PoisonError::into_inner);
        log.push_str(&format!("{} {}: {}\n", record.level(), record.target(), record.args()));
    }
    fn flush(&self) {}
}

fn capture_log() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        log::set_logger(&Capture).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
    });
}

/// The Postgres tools of this machine, as dbee would search for them.
fn pg_tools() -> dbee_dump::tools::Search {
    search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres)
}

/// The Postgres set of exactly `major` on this machine.
fn set_of(major: u32) -> Option<Found> {
    found_major(&pg_tools(), ToolFamily::Postgres, major)
}

/// A session connected to `server` through the test sshd, with the host as the sshd's service name
/// (`pgnew`), which resolves only behind the sshd.
fn through_sshd(server: &Server) -> TestSession {
    let db = common::db();
    let mut s = session_in(temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line)));
    let config = via_ssh_to(server, &server_config(server), SshAuth::Key { path: None });
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    s
}

/// A session connected to `server` directly with `config` changed by `adjust`.
fn direct(server: &Server, adjust: impl FnOnce(&mut ConnectionConfig)) -> TestSession {
    let mut s = session();
    let mut config = server_config(server);
    adjust(&mut config);
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    s
}

fn started(o: Result<Outcome, dbee_engine::EngineError>) -> JobId {
    match o {
        Ok(Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    }
}

/// The names of `shop`'s tables on `server`, sorted: `kinds` are `pg_class.relkind`s (`r` a table
/// with rows of its own, `p` a partitioned one).
fn shop_tables(server: &Server, kinds: &str) -> Vec<String> {
    let sql = format!(
        "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'shop' AND c.relkind = ANY ('{{{kinds}}}') ORDER BY 1"
    );
    dbee_testkit::psql(server, &sql).unwrap().lines().map(str::to_owned).collect()
}

/// What `pg_restore -l` lists of the archive at `file`: the `shop` tables of entries of type
/// `what` (`TABLE`, `TABLE DATA`), sorted.
fn archive_tables(pg_restore: &Path, file: &Path, what: &str) -> Vec<String> {
    let marker = format!(" {what} shop ");
    let out = std::process::Command::new(pg_restore).arg("-l").arg(file).output().unwrap();
    assert!(out.status.success(), "pg_restore -l: {}", String::from_utf8_lossy(&out.stderr));
    let mut tables: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once(marker.as_str()).map(|(_, rest)| rest.split(' ').next().unwrap_or_default().to_owned()))
        .collect();
    tables.sort();
    tables
}

/// Rows of `pg_stat_activity` of `application_name` on `server`.
fn backends(server: &Server, application_name: &str) -> String {
    dbee_testkit::psql(server, &format!("SELECT count(*) FROM pg_stat_activity WHERE application_name = '{application_name}'"))
        .unwrap()
        .trim()
        .to_owned()
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < deadline, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The pid and `application_name` of the running `pg_dump` of export job `job`, found by its
/// name on its command line (`dbee-export-<job>-<16 hex>`), other than the pids in `not`. Only
/// this test process's own children are looked at: another test's or a person's `pg_dump` with the
/// same small job number is never matched (and never sent a signal).
fn tool_of(job: JobId, not: &[u32]) -> (u32, String) {
    let marker = format!("application_name='dbee-export-{}-", job.0);
    let me = std::process::id();
    let mut found = None;
    until("pg_dump to start", || {
        found = std::fs::read_dir("/proc").unwrap().flatten().find_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            if parent_of(pid)? != me {
                return None;
            }
            let cmdline = String::from_utf8_lossy(&std::fs::read(e.path().join("cmdline")).ok()?).into_owned();
            let (_, rest) = cmdline.split_once(&marker)?;
            let name = format!("dbee-export-{}-{}", job.0, rest.split('\'').next()?);
            (!not.contains(&pid)).then_some((pid, name))
        });
        found.is_some()
    });
    found.unwrap()
}

/// The parent pid of `pid`, from `/proc/<pid>/stat` (its fourth field, after the name in
/// parentheses, which may itself hold spaces and parentheses).
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after) = stat.rsplit_once(')')?;
    after.split_whitespace().nth(1)?.parse().ok()
}

fn tool_pid(job: JobId) -> u32 {
    tool_of(job, &[]).0
}

fn proc_text(pid: u32, what: &str) -> String {
    String::from_utf8_lossy(&std::fs::read(format!("/proc/{pid}/{what}")).unwrap()).replace('\0', " ")
}

/// Sends `SIGKILL` to its pid when dropped during a panic: a tool a failed test stopped never
/// outlives it.
struct KillOnUnwind(u32);

impl Drop for KillOnUnwind {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = std::process::Command::new("kill").args(["-KILL", &self.0.to_string()]).status();
        }
    }
}

/// The export dialog's data for the session's connection.
fn dialog_of(s: &mut TestSession) -> Json {
    s.run_blocking("database.export", json!({ "dialog": true }), T).unwrap();
    match s.take_ui_requests().pop() {
        Some(dbee_engine::UiRequest::Dialog { name: "exportDatabase", data }) => data,
        other => panic!("{other:?}"),
    }
}

/// A stand-in Postgres tool set in `dir`: `pg_dump` and `pg_restore` that answer `--version` with
/// `version` (after `pause` seconds) and otherwise run `body`.
fn stub_set(dir: &Path, version: &str, pause: u32, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    for tool in ["pg_dump", "pg_restore"] {
        let path = dir.join(tool);
        let text = format!("#!/bin/sh\nif [ \"$1\" = --version ]; then sleep {pause}; echo '{tool} (PostgreSQL) {version}'; exit 0; fi\n{body}\n");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// An isolated session connected to `server` that searches only `tool_dirs`, writing into its
/// own allowed home (returned).
fn isolated(server: &Server, tool_dirs: Vec<PathBuf>) -> (TestSession, dbee_testkit::TempHome) {
    let home = temp_home(None, None);
    let dirs = vec![home.home.clone()];
    let mut s = session_adjusted(|o| {
        o.allowed_targets = Some(vec![("127.0.0.1".into(), server.port)]);
        o.allowed_dirs = Some(dirs);
    });
    s.set_tool_dirs(tool_dirs);
    let id = save(&mut s, server_config(server), Some(pw()));
    open(&mut s, json!({ "id": id }));
    (s, home)
}

/// A fresh folder under `target/` for stand-in tools.
fn stub_dir(name: &str) -> PathBuf {
    let dir = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique(name));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The files in `dir`, sorted.
fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// A folder of its own for a test's files.
fn out_dir(s: &TestSession, name: &str) -> PathBuf {
    let dir = s.home.home.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---- the acceptance tests ----------------------------------------------------------------------

/// Through the sshd, with the host given as `pgnew`, a name only the sshd's network resolves: the
/// file lands, it is a real archive of the database, and the server's own major made it.
#[test]
fn database_export_pgnew_through_the_sshd() {
    require_testdb!();
    let server = pgnew();
    let set = require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = through_sshd(server);
    let dir = out_dir(&s, "out");
    let path = dir.join("dbee.dump");
    let done = s.run_blocking("database.export", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["path"], json!(path));
    assert!(done["tool"]["version"].as_str().unwrap().starts_with(&format!("{}.", server.major())), "{done}");
    assert_eq!(done["tool"]["path"], json!(set.path_of("pg_dump")));
    assert_eq!(done["bytes"], json!(std::fs::metadata(&path).unwrap().len()));
    // Every table, and the rows of each that has rows of its own (a partitioned table has none).
    let restore = set.path_of("pg_restore");
    assert!(shop_tables(server, "r").len() > 5);
    assert_eq!(archive_tables(&restore, &path, "TABLE"), shop_tables(server, "r,p"));
    assert_eq!(archive_tables(&restore, &path, "TABLE DATA"), shop_tables(server, "r"));
    assert_eq!(files(&dir), ["dbee.dump"], "no part file left");
    assert_eq!(s.inspect()["transfers"], json!([]));
    assert_eq!(s.inspect()["lastTransfer"]["path"], json!(path));
}

/// Directly on pg14 the 14 tools run, though newer ones are installed: the server's own major.
#[test]
fn database_export_pg14_uses_pg_dump_14() {
    require_testdb!();
    let server = common::pg14();
    let set = require_tool!(set_of(14), "pg_dump 14");
    let _one = serial();
    let mut s = direct(server, |_| {});
    let path = out_dir(&s, "out").join("dbee.dump");
    let done = s.run_blocking("database.export", json!({ "path": path, "format": "archive" }), T).unwrap();
    assert_eq!(done["tool"]["path"], json!(set.path_of("pg_dump")), "{done}");
    assert!(done["tool"]["version"].as_str().unwrap().starts_with("14."), "{done}");
    assert_eq!(archive_tables(&set.path_of("pg_restore"), &path, "TABLE"), shop_tables(server, "r,p"));
    assert_eq!(archive_tables(&set.path_of("pg_restore"), &path, "TABLE DATA"), shop_tables(server, "r"));
}

/// What `pg_restore -l` lists of the archive at `file`: the names of `schema`'s entries of type
/// `what` (`TABLE DATA`, `SEQUENCE SET`), sorted.
fn archive_entries(pg_restore: &Path, file: &Path, what: &str, schema: &str) -> Vec<String> {
    let marker = format!(" {what} {schema} ");
    let out = std::process::Command::new(pg_restore).arg("-l").arg(file).output().unwrap();
    assert!(out.status.success(), "pg_restore -l: {}", String::from_utf8_lossy(&out.stderr));
    let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once(marker.as_str()).map(|(_, rest)| rest.split(' ').next().unwrap_or_default().to_owned()))
        .collect();
    names.sort();
    names
}

/// The rows of each `COPY <table> …` block of the plain SQL `text`, by table.
fn copied_rows(text: &str) -> std::collections::BTreeMap<String, usize> {
    let mut rows = std::collections::BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        match &current {
            Some(_) if line == "\\." => current = None,
            Some(table) => *rows.entry(table.clone()).or_insert(0) += 1,
            None => {
                if let Some(rest) = line.strip_prefix("COPY ") {
                    let table = rest.split(' ').next().unwrap().to_owned();
                    rows.insert(table.clone(), 0);
                    current = Some(table);
                }
            }
        }
    }
    rows
}

/// A picked partitioned table comes with every partition's rows, and a picked inheritance parent
/// with its children's, on a tool older than 16 (each listed from the catalog) and a newer one
/// (`--table-and-children`); a picked table's owned sequence comes with it.
#[test]
fn a_picked_partitioned_table_brings_its_partitions_rows() {
    require_testdb!();
    let _one = serial();
    for server in [common::pg14(), pgnew()] {
        let set = require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
        let restore = set.path_of("pg_restore");
        let (parent, child) = (dbee_testkit::unique("m4b_inh"), dbee_testkit::unique("m4b_inh_child"));
        let _ = dbee_testkit::psql(
            server,
            "DO $$DECLARE r record; BEGIN FOR r IN SELECT relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND relname LIKE 'm4b\\_inh%' AND relkind = 'r' LOOP EXECUTE format('DROP TABLE IF EXISTS public.%I CASCADE', r.relname); END LOOP; END$$",
        );
        let _drop = dbee_testkit::DropAtEnd::new(server, [format!("TABLE IF EXISTS public.{parent} CASCADE")]);
        dbee_testkit::psql(
            server,
            &format!(
                "CREATE TABLE public.{parent} (id int); CREATE TABLE public.{child} () INHERITS (public.{parent}); \
                 INSERT INTO public.{parent} VALUES (1); INSERT INTO public.{child} VALUES (2), (3)"
            ),
        )
        .unwrap();
        let mut s = direct(server, |_| {});
        let dir = out_dir(&s, &format!("parts-{}", server.major()));
        let picked =
            json!([{ "schema": "shop", "table": "events" }, { "schema": "shop", "table": "customers" }, { "schema": "public", "table": parent }]);
        let archive = dir.join("picked.dump");
        let done = s.run_blocking("database.export", json!({ "path": archive, "tables": picked }), T).unwrap_or_else(|e| panic!("{e} {}", e.data()));
        let partitions = ["events_2025".to_owned(), "events_2026".to_owned()];
        let what = format!("pg{} with tool {}: {done}", server.major(), done["tool"]["version"]);
        assert_eq!(
            archive_entries(&restore, &archive, "TABLE DATA", "shop"),
            ["customers".to_owned(), partitions[0].clone(), partitions[1].clone()],
            "{what}"
        );
        let mut inherited = vec![parent.clone(), child.clone()];
        inherited.sort();
        assert_eq!(archive_entries(&restore, &archive, "TABLE DATA", "public"), inherited, "{what}");
        assert_eq!(archive_entries(&restore, &archive, "SEQUENCE SET", "shop"), ["customers_id_seq"], "{what}");
        let plain = dir.join("picked.sql");
        s.run_blocking("database.export", json!({ "path": plain, "tables": picked, "format": "sql" }), T)
            .unwrap_or_else(|e| panic!("{e} {}", e.data()));
        let rows = copied_rows(&std::fs::read_to_string(&plain).unwrap());
        let count = |from: &str| dbee_testkit::psql(server, &format!("SELECT count(*) FROM {from}")).unwrap().trim().parse::<usize>().unwrap();
        for p in &partitions {
            assert_eq!(rows.get(&format!("shop.{p}")), Some(&count(&format!("ONLY shop.{p}"))), "{what}: {rows:?}");
        }
        assert_eq!(rows.get(&format!("public.{child}")), Some(&2), "{what}: {rows:?}");
        assert_eq!(rows.values().sum::<usize>(), count("shop.events") + count("ONLY shop.customers") + 3, "{what}: {rows:?}");
    }
}

/// On Postgres, tables are picked in the connection's database only: another database's are
/// refused before anything runs.
#[test]
fn picked_tables_of_another_postgres_database_are_refused() {
    require_testdb!();
    let mut s = direct(pgnew(), |_| {});
    let path = out_dir(&s, "other").join("x.dump");
    let e = s
        .execute("database.export", json!({ "path": path, "database": "postgres", "tables": [{ "schema": "shop", "table": "events" }] }))
        .unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
}

/// The export dialog says a ≥ 17 tool will be needed to read the file of a 17+ server, and not
/// for pg14's.
#[test]
fn needs_tool17_set_for_pgnew() {
    require_testdb!();
    assert!(pgnew().major() >= 17, "pgnew is the newest Postgres");
    let dialog = |s: &mut TestSession| {
        s.run_blocking("database.export", json!({ "dialog": true }), T).unwrap();
        match s.take_ui_requests().pop() {
            Some(dbee_engine::UiRequest::Dialog { name: "exportDatabase", data }) => data,
            other => panic!("{other:?}"),
        }
    };
    let mut s = direct(pgnew(), |_| {});
    assert_eq!(dialog(&mut s)["needsTool17"], true);
    // pg14 before a search: not known, as a tool of 17 or newer may be chosen.
    let mut s = direct(common::pg14(), |_| {});
    assert_eq!(dialog(&mut s)["needsTool17"], Json::Null);
}

/// On pg14 with `pg_dump` 18 chosen (the user's pick), the tool state says per format what the
/// file will need to be restored, and the dialog says a ≥ 17 tool will be needed; with the
/// server's own 14, nothing is needed.
#[test]
fn restore_needs_follows_the_chosen_tool_on_pg14() {
    require_testdb!();
    let env = ToolEnv::of_this_machine(Vec::new(), Vec::new());
    let set18 = require_tool!(found_major(&search(&env, ToolFamily::Postgres), ToolFamily::Postgres, 18), "pg_dump 18");
    let set14 = require_tool!(found_major(&search(&env, ToolFamily::Postgres), ToolFamily::Postgres, 14), "pg_dump 14");
    let dialog = |s: &mut TestSession| {
        s.run_blocking("database.export", json!({ "dialog": true }), T).unwrap();
        match s.take_ui_requests().pop() {
            Some(dbee_engine::UiRequest::Dialog { name: "exportDatabase", data }) => data,
            other => panic!("{other:?}"),
        }
    };
    let mut s = direct(common::pg14(), |_| {});
    let needs = |state: &Json| -> Vec<Json> { state["formats"].as_array().unwrap().iter().map(|f| f["restoreNeeds"].clone()).collect() };
    let state = s.run_blocking("database.findTools", json!({}), T).unwrap();
    assert_eq!(state["chosen"]["path"], json!(set14.path_of("pg_dump")), "{state}");
    assert_eq!(needs(&state), [Json::Null, Json::Null], "{state}");
    assert_eq!(dialog(&mut s)["needsTool17"], false);

    let picked = s.run_blocking("database.setTool", json!({ "family": "postgres", "path": set18.folder }), T).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(picked["chosen"]["path"], json!(set18.path_of("pg_dump")), "{picked}");
    let state = s.run_blocking("database.findTools", json!({}), T).unwrap();
    assert_eq!(state["chosen"]["path"], json!(set18.path_of("pg_dump")), "{state}");
    assert_eq!(needs(&state), [json!({ "tool": "pg_restore", "atLeast": "17" }), json!({ "tool": "psql", "atLeast": "17" })], "{state}");
    assert_eq!(dialog(&mut s)["needsTool17"], true);
}

/// While `pg_dump` runs, the password is on neither its command line nor in its environment, and
/// never in dbee's log; only the password file's path is.
#[test]
fn password_absent_from_cmdline_environ_and_log() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    capture_log();
    let _one = serial();
    let password = pw();
    let mut s = through_sshd(server);
    let path = out_dir(&s, "out").join("dbee.dump");
    let held = dbee_testkit::hold(server, "LOCK TABLE shop.orders IN ACCESS EXCLUSIVE MODE").unwrap();
    let job = started(s.execute("database.export", json!({ "path": path })));
    let pid = tool_pid(job);
    let cmdline = proc_text(pid, "cmdline");
    let environ = proc_text(pid, "environ");
    assert!(!cmdline.contains(&password) && !environ.contains(&password), "{cmdline}\n{environ}");
    assert!(environ.contains("PGPASSFILE=") && !environ.contains("PGPASSWORD"), "{environ}");
    assert!(!environ.contains("HOME=") && !environ.contains("PATH="), "built, not inherited: {environ}");
    drop(held);
    s.wait(job, T).unwrap();
    let log = LOG.lock().unwrap().clone();
    assert!(log.contains("pg_dump"), "the run is logged: {log}");
    assert!(!log.contains(&password), "{log}");
}

/// The loopback forward a tool used through SSH is closed by the job's end, not by itself: the
/// tool fails on its first connection (a missing database; TLS required after the browse
/// connection's TLS, so libpq connects once), which leaves one of the forward's two accepts
/// unused, and right after the job its port refuses.
#[test]
fn forward_port_closed_after_the_job() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = through_sshd(server);
    let path = out_dir(&s, "out").join("dbee.dump");
    let e = s.run_blocking("database.export", json!({ "path": path, "database": "m4_no_such_db" }), T).unwrap_err();
    assert_eq!((e.code(), &e.data()["known"]), ("toolFailed", &json!("databaseMissing")), "{e} {}", e.data());
    let last = s.inspect()["lastTransfer"].clone();
    let command = last["command"].as_str().unwrap();
    assert!(command.contains("hostaddr='127.0.0.1'") && command.contains("host='pgnew'"), "{command}");
    let port: u16 = command.split("port='").nth(1).and_then(|r| r.split('\'').next()).unwrap().parse().unwrap();
    assert_ne!(port, server.port);
    // Dropping the forward aborts its task; give the runtime a moment to run the abort.
    std::thread::sleep(Duration::from_millis(200));
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err(), "the forward still listens on {port}");
}

/// A cancel ends the tool and its backend on the server, and leaves no file and no part file.
#[test]
fn cancel_leaves_no_file_and_no_backend() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = through_sshd(server);
    let dir = out_dir(&s, "out");
    let held = dbee_testkit::hold(server, "LOCK TABLE shop.orders IN ACCESS EXCLUSIVE MODE").unwrap();
    let job = started(s.execute("database.export", json!({ "path": dir.join("dbee.dump") })));
    let (pid, name) = tool_of(job, &[]);
    // Stopped below: should an assertion fail before the cancel ends it, the stopped tool would
    // keep its backend, in an open transaction, on the shared server.
    let _kill = KillOnUnwind(pid);
    until("the tool's backend", || backends(server, &name) == "1");
    let running = s.inspect()["transfers"][0].clone();
    assert_eq!((&running["kind"], &running["cancellable"]), (&json!("databaseExport"), &json!(true)), "{running}");
    // The tool is stopped, so its socket stays open and its own end cannot end the backend: only
    // dbee's control connection can, before the tool is killed after the grace time.
    let alive = || Path::new(&format!("/proc/{pid}")).exists() && !proc_text(pid, "stat").contains(" Z ");
    assert!(std::process::Command::new("kill").args(["-STOP", &pid.to_string()]).status().unwrap().success());
    let sent = s.run_blocking("export.cancel", json!({ "job": job.0 }), T).unwrap();
    assert_eq!(sent["sent"], true);
    until("the backend to end, or the tool", || backends(server, &name) == "0" || !alive());
    assert!(alive(), "the backend ended only with the tool: the control connection did not end it");
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
    assert_eq!(backends(server, &name), "0", "the backend is gone, though the lock is still held");
    assert!(!Path::new(&format!("/proc/{pid}")).exists() || proc_text(pid, "stat").contains(" Z "), "the tool ended");
    assert_eq!(files(&dir), Vec::<String>::new(), "no file, no part file");
    drop(held);
}

/// Two windows on one server, each exporting, their jobs of the same number: a cancel in one ends
/// only its own tool and backend; the other's export goes on and lands.
#[test]
fn cancel_ends_only_its_own_export() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let (mut one, mut two) = (direct(server, |_| {}), direct(server, |_| {}));
    let (dir_one, dir_two) = (out_dir(&one, "out"), out_dir(&two, "out"));
    let held = dbee_testkit::hold(server, "LOCK TABLE shop.orders IN ACCESS EXCLUSIVE MODE").unwrap();
    let job_one = started(one.execute("database.export", json!({ "path": dir_one.join("a.dump") })));
    let (pid_one, name_one) = tool_of(job_one, &[]);
    let job_two = started(two.execute("database.export", json!({ "path": dir_two.join("b.dump") })));
    let (pid_two, name_two) = tool_of(job_two, &[pid_one]);
    assert_eq!(job_one, job_two, "the same job number in both windows");
    assert_ne!(name_one, name_two);
    until("both backends", || backends(server, &name_one) == "1" && backends(server, &name_two) == "1");
    one.run_blocking("export.cancel", json!({ "job": job_one.0 }), T).unwrap();
    assert_eq!(one.wait(job_one, T).unwrap_err().code(), "cancelled");
    assert_eq!(backends(server, &name_one), "0");
    assert_eq!(backends(server, &name_two), "1", "the other window's backend is untouched");
    assert!(Path::new(&format!("/proc/{pid_two}")).exists(), "the other window's tool runs on");
    drop(held);
    let done = two.wait(job_two, T).unwrap_or_else(|e| panic!("{e} {}", e.data()));
    assert_eq!(done["path"], json!(dir_two.join("b.dump")));
    assert!(done["tables"].as_u64().unwrap() > 5, "its rows arrived: {done}");
    assert_eq!(files(&dir_one), Vec::<String>::new());
}

/// With only the 14 tools on `DBEE_TOOLS_PATH` (an isolated run searches nowhere else), an export
/// of pgnew is `toolMissing`, naming what is needed and why the 14 does not fit; not a tool failure.
#[test]
fn only_older_tools_is_tool_missing() {
    require_testdb!();
    let server = pgnew();
    let set = require_tool!(set_of(14), "pg_dump 14");
    let _one = serial();
    let home = temp_home(None, None);
    let dirs = vec![home.home.clone()];
    let mut s = session_adjusted(|o| {
        o.allowed_targets = Some(vec![("127.0.0.1".into(), server.port)]);
        o.allowed_dirs = Some(dirs);
    });
    // The session's own home is not the one allowed above: export into the allowed one.
    s.set_tool_dirs(vec![set.folder.clone()]);
    let id = save(&mut s, server_config(server), Some(pw()));
    open(&mut s, json!({ "id": id }));
    let path = home.home.join("dbee.dump");
    let e = s.run_blocking("database.export", json!({ "path": path }), T).unwrap_err();
    assert_eq!(e.code(), "toolMissing", "{e} {}", e.data());
    let d = e.data();
    assert_eq!(d["needs"], json!({ "tool": "pg_dump", "atLeast": server.major().to_string() }));
    assert_eq!(d["chosen"], Json::Null);
    assert_eq!(d["found"].as_array().unwrap().len(), 1, "nothing outside DBEE_TOOLS_PATH: {d}");
    assert_eq!(d["found"][0]["fits"], false);
    assert_eq!(d["found"][0]["why"]["code"], "tooOld");
    assert!(!path.exists());
}

/// libpq with the runner's TLS parameters, in every mode the test servers allow, on both majors:
/// the certificate files dbee names but never makes (`require`, and `verify-full` with the CA) are
/// read as absent, and the user's own `~/.postgresql` never counts.
#[test]
fn tls_modes_with_real_libpq() {
    require_testdb!();
    let ca = common::db().ca_file.clone();
    for server in [common::pg14(), pgnew()] {
        let Some(_) = set_of(server.major()) else {
            require_tool!(None::<()>, format!("pg_dump {}", server.major()));
            return;
        };
        let _one = serial();
        for (mode, with_ca) in
            [(SslMode::Disable, false), (SslMode::Prefer, false), (SslMode::Require, false), (SslMode::VerifyCa, true), (SslMode::VerifyFull, true)]
        {
            let mut s = direct(server, |c| {
                c.ssl_mode = mode;
                c.ca_file = with_ca.then(|| ca.clone());
            });
            let path = out_dir(&s, "out").join("s.sql");
            let done = s.run_blocking("database.export", json!({ "path": path, "what": "structure", "format": "sql" }), T);
            let done = done.unwrap_or_else(|e| panic!("{} {mode:?}: {e} {}", server.name, e.data()));
            assert!(std::fs::read_to_string(&path).unwrap().contains("CREATE TABLE shop.orders"), "{} {mode:?}: {done}", server.name);
        }
    }
}

/// A real tool's failure is `toolFailed` with its first error line and its output, and the
/// classifier names a missing database as such.
#[test]
fn a_missing_database_is_tool_failed_with_its_output() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = direct(server, |_| {});
    let dir = out_dir(&s, "out");
    let e = s.run_blocking("database.export", json!({ "path": dir.join("x.dump"), "database": "m4_no_such_db" }), T).unwrap_err();
    assert_eq!(e.code(), "toolFailed", "{e} {}", e.data());
    let d = e.data();
    assert_eq!((&d["tool"], &d["exit"]), (&json!("pg_dump"), &json!(1)), "{d}");
    assert!(d["firstLine"].as_str().unwrap().contains("database \"m4_no_such_db\" does not exist"), "{d}");
    assert_eq!((&d["known"], &d["object"]), (&json!("databaseMissing"), &json!("m4_no_such_db")), "{d}");
    let last = s.inspect()["lastTransfer"].clone();
    assert_eq!(last["code"], "toolFailed");
    assert!(last["command"].as_str().unwrap().contains("pg_dump") && !last["command"].as_str().unwrap().contains(&pw()), "{last}");
    assert!(last["output"].as_str().unwrap().contains("does not exist"), "{last}");
    assert_eq!(files(&dir), Vec::<String>::new());
}

/// A file already there is asked about at once; with `force` it is replaced.
#[test]
fn a_file_there_needs_confirm_then_force_replaces_it() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = direct(server, |_| {});
    let path = out_dir(&s, "out").join("s.sql");
    std::fs::write(&path, "old").unwrap();
    let e = s.execute("database.export", json!({ "path": path, "format": "sql", "what": "structure" })).unwrap_err();
    assert_eq!((e.code(), e.data()["what"].as_str()), ("needsConfirm", Some("overwriteFile")), "{e} {}", e.data());
    s.run_blocking("database.export", json!({ "path": path, "format": "sql", "what": "structure", "force": true }), T).unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().contains("PostgreSQL database dump"));
}

/// The dialog lists the tables the footer counts and the result names: one number, partitions
/// counted with their parent.
#[test]
fn the_table_count_is_one_number_everywhere() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = direct(server, |_| {});
    let listed = dialog_of(&mut s)["tables"].as_array().unwrap().len() as u64;
    let path = out_dir(&s, "out").join("dbee.dump");
    let held = dbee_testkit::hold(server, "LOCK TABLE shop.orders IN ACCESS EXCLUSIVE MODE").unwrap();
    let job = started(s.execute("database.export", json!({ "path": path })));
    let total = s.inspect()["transfers"][0]["itemsTotal"].clone();
    drop(held);
    let done = s.wait(job, T).unwrap_or_else(|e| panic!("{e} {}", e.data()));
    assert_eq!((total, done["tables"].clone()), (json!(listed), json!(listed)), "{done}");
}

/// A tool's failure kept as `lastTransfer` says how many of its output lines were left out, and
/// names its job.
#[test]
fn last_transfer_says_what_it_cut() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = direct(server, |_| {});
    let path = out_dir(&s, "out").join("x.dump");
    let job = started(s.execute("database.export", json!({ "path": path, "database": "m4_no_such_db" })));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "toolFailed");
    let last = s.inspect()["lastTransfer"].clone();
    assert_eq!(last["dropped"], json!(0), "{last}");
    // A tool that writes more lines than are kept: the first ones are cut, and counted.
    let tools = stub_dir("chatty");
    stub_set(&tools, &format!("{}.99", server.major()), 0, "i=0; while [ $i -lt 1000 ]; do echo \"line $i\" >&2; i=$((i+1)); done; exit 1");
    let (mut s, home) = isolated(server, vec![tools]);
    let e = s.run_blocking("database.export", json!({ "path": home.home.join("x.dump") }), T).unwrap_err();
    assert_eq!(e.code(), "toolFailed", "{e}");
    let last = s.inspect()["lastTransfer"].clone();
    let kept = last["output"].as_str().unwrap().lines().count() as u64;
    assert!(kept < 1000, "{kept}");
    assert_eq!(last["dropped"].as_u64().unwrap() + kept, 1000, "{last}");
    assert!(last["output"].as_str().unwrap().ends_with("line 999"), "the last lines are kept: {last}");
}

#[test]
fn last_transfer_names_its_job() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = direct(server, |_| {});
    let path = out_dir(&s, "out").join("x.dump");
    let job = started(s.execute("database.export", json!({ "path": path, "database": "m4_no_such_db" })));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "toolFailed");
    assert_eq!(s.inspect()["lastTransfer"]["job"], json!(job), "{}", s.inspect()["lastTransfer"]);
}

/// After a reconnect the server may be another one: the tool state found before is dropped.
#[test]
fn reconnect_drops_the_cached_tool_state() {
    require_testdb!();
    let server = pgnew();
    require_tool!(set_of(server.major()), format!("pg_dump {}", server.major()));
    let _one = serial();
    let mut s = common::exclusive_session();
    let id = save(&mut s, server_config(server), Some(pw()));
    open(&mut s, json!({ "id": id }));
    s.run_blocking("database.findTools", json!({}), T).unwrap();
    assert!(dialog_of(&mut s)["tool"].is_object());
    dbee_testkit::kill_dbee_connections(server).unwrap();
    assert_eq!(s.run_blocking("schema.refresh", json!({}), T).unwrap_err().code(), "connectionLost");
    s.run_blocking("connection.reconnect", json!({}), T).unwrap();
    assert_eq!(dialog_of(&mut s)["tool"], Json::Null);
}

/// A tool that ends 0 without writing, or writes an archive without its `PGDMP` start, made no
/// export: no file is left.
#[test]
fn an_empty_file_or_an_archive_without_pgdmp_fails() {
    require_testdb!();
    let server = pgnew();
    let _one = serial();
    let version = format!("{}.99", server.major());
    for (name, body, format) in [("empty", "exit 0", "archive"), ("text", "echo not an archive; exit 0", "archive"), ("empty plain", "exit 0", "sql")]
    {
        let tools = stub_dir(name);
        stub_set(&tools, &version, 0, body);
        let (mut s, home) = isolated(server, vec![tools]);
        let path = home.home.join("x.dump");
        let e = s.run_blocking("database.export", json!({ "path": path, "format": format }), T).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{name}: {e} {}", e.data());
        assert_eq!(e.data()["exit"], json!(0), "{name}: {}", e.data());
        assert!(!path.exists(), "{name}");
    }
}

/// An isolated run reads and writes only inside its own folders: the tool's password file is in a
/// folder under the run's home, not in the system's temp folder.
#[test]
fn isolated_run_keeps_its_password_folder_in_its_home() {
    require_testdb!();
    let server = pgnew();
    let _one = serial();
    let tools = stub_dir("pgpassfile");
    stub_set(&tools, &format!("{}.99", server.major()), 0, "echo \"$PGPASSFILE\"; exit 0");
    let (mut s, home) = isolated(server, vec![tools]);
    let path = home.home.join("x.sql");
    s.run_blocking("database.export", json!({ "path": path, "format": "sql" }), T).unwrap_or_else(|e| panic!("{e} {}", e.data()));
    let pgpass = std::fs::read_to_string(&path).unwrap();
    assert!(Path::new(pgpass.trim()).starts_with(&home.home), "{pgpass}");
}

/// A cancel while the tools are still being looked for ends the job at once, not after the search.
#[test]
fn a_cancel_during_the_tool_search_ends_the_job_at_once() {
    require_testdb!();
    let server = pgnew();
    let _one = serial();
    let version = format!("{}.99", server.major());
    let base = stub_dir("slow");
    let dirs: Vec<PathBuf> = (0..4).map(|i| base.join(i.to_string())).collect();
    for d in &dirs {
        stub_set(d, &version, 3, "exit 0");
    }
    let (mut s, home) = isolated(server, dirs);
    let job = started(s.execute("database.export", json!({ "path": home.home.join("x.dump") })));
    std::thread::sleep(Duration::from_millis(300));
    let at = Instant::now();
    s.run_blocking("export.cancel", json!({ "job": job.0 }), T).unwrap();
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");
    assert!(at.elapsed() < Duration::from_secs(2), "the cancel waited {:?} for the search", at.elapsed());
}

/// The tool state says, per format, whether the chosen tool fits: a `pg_dump` 14 older than the
/// plain-SQL fix writes an archive, not plain SQL.
#[test]
fn tool_state_says_which_formats_the_tool_fits() {
    require_testdb!();
    let server = common::pg14();
    let _one = serial();
    let tools = stub_dir("old14");
    stub_set(&tools, "14.18", 0, "exit 1");
    let (mut s, _home) = isolated(server, vec![tools]);
    let state = s.run_blocking("database.findTools", json!({}), T).unwrap();
    assert_eq!(
        state["formats"],
        json!([
            { "format": "archive", "fits": true, "needs": { "tool": "pg_dump", "atLeast": "14" }, "restoreNeeds": null },
            { "format": "sql", "fits": false, "needs": { "tool": "pg_dump", "atLeast": "14.19" }, "restoreNeeds": null },
        ]),
        "{state}"
    );
}

/// Each format's `fits` says what an export in that format would get: the plain format chooses
/// its own set, which may be another, newer one than the archive's.
#[test]
fn each_format_fits_by_its_own_choice() {
    require_testdb!();
    let server = common::pg14();
    let _one = serial();
    let base = stub_dir("performat");
    stub_set(&base.join("14"), "14.18", 0, "exit 1");
    stub_set(&base.join("15"), "15.20", 0, "exit 1");
    let (mut s, _home) = isolated(server, vec![base.join("14"), base.join("15")]);
    let state = s.run_blocking("database.findTools", json!({}), T).unwrap();
    assert_eq!(state["chosen"]["version"], json!("14.18"), "{state}");
    assert_eq!(
        state["formats"],
        json!([
            { "format": "archive", "fits": true, "needs": { "tool": "pg_dump", "atLeast": "14" }, "restoreNeeds": null },
            { "format": "sql", "fits": true, "needs": { "tool": "pg_dump", "atLeast": "14.19" }, "restoreNeeds": null },
        ]),
        "{state}"
    );
}

/// The import dialog's data for the session's connection.
fn import_dialog_of(s: &mut TestSession) -> Json {
    s.run_blocking("database.import", json!({ "dialog": true }), T).unwrap();
    match s.take_ui_requests().pop() {
        Some(dbee_engine::UiRequest::Dialog { name: "importDatabase", data }) => data,
        other => panic!("{other:?}"),
    }
}

#[test]
fn import_dialog_says_why_replace_cannot_start() {
    require_testdb!();
    let mut s = common::connected();
    assert_eq!(import_dialog_of(&mut s)["replaceRefused"], Json::Null);
    common::run(&mut s, "tab.newQuery", json!({ "text": "BEGIN" }));
    common::run(&mut s, "query.run", json!({}));
    let data = import_dialog_of(&mut s);
    assert_eq!(data["replaceRefused"]["code"], "openTransaction", "{data}");
    assert!(data["replaceRefused"]["message"].as_str().is_some_and(|m| m.contains("Commit or roll it back")), "{data}");
    common::run(&mut s, "query.setText", json!({ "text": "ROLLBACK" }));
    common::run(&mut s, "query.run", json!({}));
    assert_eq!(import_dialog_of(&mut s)["replaceRefused"], Json::Null);
}

/// A change staged in a table tab and not applied: REPLACE would lose it. Nothing is applied.
#[test]
fn import_dialog_names_staged_edits() {
    require_testdb!();
    let mut s = common::connected();
    common::open_table(&mut s, "shop", "customers");
    assert_eq!(import_dialog_of(&mut s)["replaceRefused"], Json::Null);
    common::set_cell(&mut s, 0, "note", "staged by a test, never applied");
    let data = import_dialog_of(&mut s);
    assert_eq!(data["replaceRefused"]["code"], "stagedEdits", "{data}");
    assert!(data["replaceRefused"]["message"].as_str().is_some_and(|m| m.starts_with("A table tab has changes not applied")), "{data}");
    common::run(&mut s, "edit.reset", json!({}));
    assert_eq!(import_dialog_of(&mut s)["replaceRefused"], Json::Null);
}
