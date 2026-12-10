//! `table.export`: a table's rows streamed to a CSV file on a connection of the export's
//! own, through the session's tunnel, with progress and cancel; a cancelled or failed export
//! leaves no file. On `mysql80`, the first engine that streams.
//!
//! An export that must stay running reads a view whose last row waits for a lock the test holds
//! (`held_view`): its first 5,000 rows arrive and are written, then it waits until the lock goes
//! or the export is cancelled. No timer decides anything.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Scratch, T, TestSession, config_for, open, q, run, save, scratch_table, session_in, started, until_sql, via_ssh_to};
use dbee_config::SshAuth;
use dbee_engine::{EngineError, Json, Outcome, Session};
use dbee_testkit::{TestTarget, unique};
use serde_json::json;

/// `mysql80` as a target.
fn mysql80() -> TestTarget {
    dbee_testkit::target(common::db().server("mysql80").unwrap())
}

/// A folder of the test's own under `target/`, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-export").join(unique("export"));
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }

    /// The names in it.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The running transfer as `document.inspect` lists it, once `until` holds for it.
fn transfer_until(s: &mut Session, what: &str, until: impl Fn(&Json) -> bool) -> Json {
    let deadline = Instant::now() + T;
    loop {
        s.pump();
        let t = s.inspect()["transfers"][0].clone();
        if !t.is_null() && until(&t) {
            return t;
        }
        assert!(Instant::now() < deadline, "{what}: never seen; last {t}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn keys(v: &Json) -> Vec<&str> {
    let mut k: Vec<&str> = v.as_object().unwrap_or_else(|| panic!("not an object: {v}")).keys().map(String::as_str).collect();
    k.sort_unstable();
    k
}

/// A session connected to `t` directly.
fn connected(t: &TestTarget) -> TestSession {
    common::connected_to(t)
}

/// `scratch.<view>`: rows 1 to 5,500 of `shop.big_rows`, padded to about 120 bytes each, then row
/// 5,501, which waits for lock `key` when the server reaches it (the lock's name is made from the
/// row, else the server takes the wait for a constant and waits before any row). A view on one table is merged
/// into the statement, so its rows go out as the server reads them; the server holds back at most
/// its 16 KiB send buffer, under 150 of these rows, so while it waits the driver has sent 5 full
/// batches of 1,000 ([`HELD_ROWS`]). Made before the session connects, so its catalog has it.
fn held_view(t: &TestTarget) -> (Scratch<'_>, String, String) {
    let (view, key) = (unique("export_v"), unique("export_lock"));
    let guard = Scratch(t, vec![format!("VIEW IF EXISTS scratch.{view}")]);
    q(
        t,
        &format!(
            "CREATE ALGORITHM = MERGE VIEW scratch.{view} AS SELECT id, payload, REPEAT('.', 100) AS pad FROM shop.big_rows \
             WHERE id <= {ALL_ROWS} AND (id < {ALL_ROWS} OR GET_LOCK(CONCAT('{key}', LEFT(id, 0)), 60) + RELEASE_LOCK(CONCAT('{key}', LEFT(id, 0))) >= 0)"
        ),
    );
    (guard, view, key)
}

/// The rows a held export has written while it waits.
const HELD_ROWS: u64 = 5_000;
/// The rows of the held view.
const ALL_ROWS: u64 = 5_501;

/// Waits until the held export has written its first [`HELD_ROWS`] rows and waits for the lock.
fn until_held(s: &mut Session) -> Json {
    transfer_until(s, "5,000 rows written", |t| t["rows"] == HELD_ROWS)
}

/// The part files in `folder`.
fn part_files(folder: &Folder) -> Vec<String> {
    folder.names().into_iter().filter(|n| n.ends_with(".dbee-part")).collect()
}

/// The exported table's statement no longer runs on the server.
fn until_statement_gone(t: &TestTarget, view: &str) {
    until_sql(t, &t.running_with_sql(view), "0", "the export's statement to end");
}

#[test]
fn table_export_csv_on_mysql80_through_the_sshd() {
    let db = dbee_testkit::require_testdb!();
    let t = mysql80();
    let table = unique("export_ssh");
    let _scratch = scratch_table(&t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY, name VARCHAR(50) NULL, note TEXT NULL, raw VARBINARY(8) NULL)");
    q(&t, &format!("INSERT INTO scratch.{table} VALUES (1, 'Ann', NULL, NULL), (2, '', 'say \"hi\", ok', 0x00FF), (3, NULL, 'two\\nlines', NULL)"));
    let home = dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
    let mut s = session_in(home);
    // `mysql80` as host resolves only behind the sshd: a file proves the export went through it.
    let server = db.server("mysql80").unwrap();
    let config = via_ssh_to(server, &config_for(&t), SshAuth::Key { path: None });
    assert_eq!(config.host, "mysql80");
    let id = save(&mut s, config, Some(db.password.clone()));
    open(&mut s, json!({ "id": id }));
    let folder = Folder::new();
    let path = folder.0.join("people.csv");
    let done = run(&mut s, "table.export", json!({ "schema": "scratch", "table": table, "path": path }));
    assert_eq!(keys(&done), ["bytes", "job", "ms", "path", "rows", "scope", "warnings"]);
    assert_eq!((&done["rows"], &done["path"], &done["scope"], &done["warnings"]), (&json!(3), &json!(path), &json!("all"), &json!([])));
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "id,name,note,raw\n1,Ann,,\n2,\"\",\"say \"\"hi\"\", ok\",0x00FF\n3,,\"two\nlines\",\n");
    assert_eq!(done["bytes"], json!(text.len()));
    assert_eq!(folder.names(), ["people.csv"], "no part file left");
    assert_eq!(s.inspect()["lastTransfer"], done);
    assert_eq!(s.inspect()["transfers"], json!([]));

    // A seeded table: the file's records are the table's rows.
    let path = folder.0.join("customers.csv");
    let done = run(&mut s, "table.export", json!({ "schema": "shop", "table": "customers", "path": path, "header": false, "delimiter": "\t" }));
    let ids: Vec<String> = std::fs::read_to_string(&path).unwrap().lines().filter_map(|l| l.split('\t').next()).map(str::to_owned).collect();
    let want: Vec<String> = q(&t, "SELECT id FROM shop.customers").lines().map(str::to_owned).collect();
    assert_eq!(done["rows"], json!(want.len()));
    assert_eq!(ids.len(), want.len(), "one line per customer (no customer's text holds a line break)");
    let (mut ids, mut want) = (ids, want);
    ids.sort();
    want.sort();
    assert_eq!(ids, want);
    // The options and the folder are kept for the next export's dialog.
    let config = s.home.home.join("config");
    let kept = dbee_config::settings::load_export_options(Some(&config));
    assert_eq!((kept.format.as_str(), kept.header, kept.delimiter.as_str()), ("csv", false, "\t"));
    assert_eq!(dbee_config::settings::load_folder(Some(&config), dbee_config::settings::Folder::Export), Some(folder.0.clone()));
}

#[test]
fn export_cancel_leaves_no_file() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let mut s = connected(&t);
    let folder = Folder::new();
    let path = folder.0.join("held.csv");
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("table.export", json!({ "schema": "scratch", "table": view, "path": path })));
    let running = until_held(&mut s);
    assert_eq!(running["job"], json!(job));
    assert_eq!(part_files(&folder).len(), 1, "the rows so far go to a part file: {:?}", folder.names());
    assert_eq!(run(&mut s, "export.cancel", json!({})), json!({ "job": job, "sent": true }));
    let e = s.wait(job, T).unwrap_err();
    assert_eq!((e.code(), e.data()), ("cancelled", json!({})), "{e}");
    assert!(!path.exists());
    assert_eq!(folder.names(), Vec::<String>::new(), "no file and no part file");
    assert_eq!(s.inspect()["lastTransfer"]["code"], "cancelled");
    assert_eq!(s.inspect()["transfers"], json!([]));
    // The statement ended on the server while the lock is still held.
    until_statement_gone(&t, &view);
    drop(hold);
}

#[test]
fn export_again_after_cancel() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let mut s = connected(&t);
    let folder = Folder::new();
    let path = folder.0.join("again.csv");
    let params = json!({ "schema": "scratch", "table": view, "path": path });
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("table.export", params.clone()));
    until_held(&mut s);
    run(&mut s, "export.cancel", json!({ "job": job.0 }));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");
    drop(hold);
    // The same export again: enabled, and complete.
    assert_eq!(s.enabled("table.export"), Ok(()));
    let done = run(&mut s, "table.export", params);
    assert_eq!(done["rows"], ALL_ROWS);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count() as u64, ALL_ROWS + 1, "the header and every row");
    let pad = ".".repeat(100);
    assert!(text.starts_with(&format!("id,payload,pad\n1,payload 1,{pad}\n")), "{}", &text[..40]);
    assert!(text.ends_with(&format!("\n{ALL_ROWS},payload {ALL_ROWS},{pad}\n")));
    assert_eq!(folder.names(), ["again.csv"]);
}

#[test]
fn export_progress_counts_rows() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let mut s = connected(&t);
    let folder = Folder::new();

    // From the tree: rows counted as they are written; no total, so no share.
    let path = folder.0.join("tree.csv");
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("table.export", json!({ "schema": "scratch", "table": view, "path": path })));
    let p = until_held(&mut s);
    assert_eq!((&p["kind"], &p["from"], &p["file"]), (&json!("export"), &json!({ "schema": "scratch", "table": view }), &json!(path)));
    assert_eq!(
        (&p["total"], &p["share"], &p["step"], &p["cancellable"], &p["stopping"]),
        (&Json::Null, &Json::Null, &Json::Null, &json!(true), &json!(false))
    );
    assert!(p["bytes"].as_u64().unwrap() > HELD_ROWS * 100, "bytes written: {p}");
    assert_eq!(s.inspect()["jobs"][0]["label"], "table.export");
    drop(hold);
    let done = s.wait(job, T).unwrap();
    assert_eq!(done["rows"], ALL_ROWS);

    // From a table tab whose rows are counted: the total is the tab's, and the share follows.
    run(&mut s, "table.open", json!({ "schema": "scratch", "table": view }));
    assert_eq!(run(&mut s, "table.count", json!({}))["total"], json!({ "exact": ALL_ROWS }));
    let path = folder.0.join("tab.csv");
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("table.export", json!({ "path": path })));
    let p = until_held(&mut s);
    assert_eq!(p["total"], ALL_ROWS);
    assert!(p["from"]["tab"].is_number(), "{p}");
    let share = p["share"].as_f64().unwrap();
    assert!((share - HELD_ROWS as f64 / ALL_ROWS as f64).abs() < 1e-9, "{share}");
    drop(hold);
    assert_eq!(s.wait(job, T).unwrap()["rows"], ALL_ROWS);
}

/// The export's connection is killed half-way: the error says so, and nothing is left on disk.
#[test]
fn a_failed_export_leaves_no_file() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let mut s = connected(&t);
    let folder = Folder::new();
    let path = folder.0.join("lost.csv");
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("table.export", json!({ "schema": "scratch", "table": view, "path": path })));
    until_held(&mut s);
    let ids = q(&t, &format!("SELECT ID FROM information_schema.PROCESSLIST WHERE INFO LIKE '%{view}%' AND ID <> CONNECTION_ID()"));
    let id = ids.lines().next().unwrap_or_else(|| panic!("the export's statement is not listed: {ids:?}"));
    t.kill_connection(id).unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!((e.code(), e.data()), ("connectionLost", json!({})), "{e}");
    assert_eq!(folder.names(), Vec::<String>::new(), "no file and no part file");
    assert_eq!(s.inspect()["lastTransfer"]["code"], "connectionLost");
    // Only the export's own connection was lost: the session goes on.
    assert_eq!(s.inspect()["connection"]["lost"], false);
    assert_eq!(s.enabled("table.export"), Ok(()));
    drop(hold);
}

#[test]
fn export_to_an_unwritable_folder_is_a_file_error() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let mut s = connected(&t);
    let folder = Folder::new();
    let path = folder.0.join("no-such-folder").join("x.csv");
    // Refused before any job, so the dialog can show it under FILE.
    let e = s.execute("table.export", json!({ "schema": "shop", "table": "customers", "path": path })).unwrap_err();
    assert_eq!(e.code(), "file", "{e}");
    assert_eq!(keys(&e.data()), ["os", "path"]);
    assert_eq!(e.data()["path"], json!(path));
    assert!(!e.to_string().contains('\n'), "{e}");
    let said = match std::env::var_os("HOME").and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    };
    assert_eq!(e.to_string(), format!("dbee can't write {said}: its folder is not there."), "plain words, the home as ~");
    assert_eq!(s.inspect()["transfers"], json!([]));
    // A folder where a file goes is not replaced, even with force.
    std::fs::create_dir(folder.0.join("dir.csv")).unwrap();
    let e =
        s.execute("table.export", json!({ "schema": "shop", "table": "customers", "path": folder.0.join("dir.csv"), "force": true })).unwrap_err();
    assert_eq!(e.code(), "file", "{e}");
    assert!(folder.0.join("dir.csv").is_dir());
}

/// A file there is replaced only with `force`, and keeps its permissions.
#[test]
fn export_replaces_a_file_only_when_told() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let mut s = connected(&t);
    let folder = Folder::new();
    let path = folder.0.join("there.csv");
    std::fs::write(&path, "keep me\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let params = json!({ "schema": "shop", "table": "customers", "path": path });
    let e = s.execute("table.export", params.clone()).unwrap_err();
    assert_eq!((e.code(), e.data()), ("needsConfirm", json!({ "what": "overwriteFile" })));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me\n");
    assert_eq!(folder.names(), ["there.csv"]);
    let mut forced = params;
    forced["force"] = json!(true);
    let done = run(&mut s, "table.export", forced);
    assert_eq!(done["rows"], 500);
    assert!(std::fs::read_to_string(&path).unwrap().starts_with("id,name,email,created_at,note\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "the replaced file's mode is kept");
    }
}

#[test]
fn one_transfer_per_connection() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let mut s = connected(&t);
    let folder = Folder::new();
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("table.export", json!({ "schema": "scratch", "table": view, "path": folder.0.join("a.csv") })));
    until_held(&mut s);
    let running = &s.state().transfers[0];
    assert!(!running.stopping() && running.cancellable(), "{running:?}");
    let why = dbee_engine::transfers::EXPORT_RUNNING;
    assert_eq!(s.enabled("table.export"), Err(why.to_owned()));
    let e = s.execute("table.export", json!({ "schema": "shop", "table": "customers", "path": folder.0.join("b.csv") })).unwrap_err();
    assert_eq!(e, EngineError::Disabled { id: "table.export".into(), why: why.into() });
    let id = s.inspect()["connection"]["id"].clone();
    let e =
        s.execute("table.export", json!({ "connection": id, "schema": "shop", "table": "customers", "path": folder.0.join("c.csv") })).unwrap_err();
    assert_eq!(e.code(), "disabled", "the connection named is the busy one: {e}");
    assert!(!folder.0.join("b.csv").exists() && !folder.0.join("c.csv").exists());
    run(&mut s, "export.cancel", json!({}));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");
    drop(hold);
}

#[test]
fn browsing_goes_on_during_an_export() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let mut s = connected(&t);
    let folder = Folder::new();
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("table.export", json!({ "schema": "scratch", "table": view, "path": folder.0.join("a.csv") })));
    until_held(&mut s);
    // The browse connection is free: a table opens and pages, and a query runs.
    run(&mut s, "table.open", json!({ "schema": "shop", "table": "customers" }));
    assert_eq!(common::rows(&common::read(&mut s)), 100, "a page of customers");
    run(&mut s, "tab.newQuery", json!({ "text": "SELECT 41 + 1 AS n" }));
    let r = run(&mut s, "query.run", json!({}));
    assert_eq!((&r["results"][0]["rows"], &r["results"][0]["complete"]), (&json!(1), &json!(true)), "{r}");
    // And the export is still where it was.
    let p = transfer_until(&mut s, "still held", |t| t["rows"] == HELD_ROWS);
    assert_eq!(p["job"], json!(job));
    drop(hold);
    assert_eq!(s.wait(job, T).unwrap()["rows"], ALL_ROWS);
}

/// `table.export` to CSV on every test server and the SQLite seed: NULL, the empty string and a
/// field to quote come out alike on each, and a seeded table's records are its rows.
#[test]
fn table_export_csv_on_every_engine() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let table = unique("export_all");
        let _scratch = scratch_table(t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY, name VARCHAR(50) NULL, note TEXT NULL)");
        let scratch = t.schema("scratch");
        q(t, &format!("INSERT INTO {scratch}.{table} VALUES (1, 'Ann', NULL), (2, '', 'say \"hi\", ok'), (3, NULL, 'x')"));
        run(s, "schema.refresh", json!({}));
        let folder = Folder::new();
        let path = folder.0.join("people.csv");
        let done = run(s, "table.export", json!({ "schema": scratch, "table": table, "path": path }));
        assert_eq!(done["rows"], json!(3), "{name}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "id,name,note\n1,Ann,\n2,\"\",\"say \"\"hi\"\", ok\"\n3,,x\n", "{name}");
        // A seeded table, from the tree: one record per row.
        let shop = t.schema("shop");
        let path = folder.0.join("customers.csv");
        let done = run(s, "table.export", json!({ "schema": shop, "table": "customers", "path": path, "header": false, "delimiter": ";" }));
        let mut ids: Vec<String> = std::fs::read_to_string(&path).unwrap().lines().filter_map(|l| l.split(';').next()).map(str::to_owned).collect();
        let mut want: Vec<String> = q(t, &format!("SELECT id FROM {shop}.customers")).lines().map(str::to_owned).collect();
        assert_eq!(done["rows"], json!(want.len()), "{name}");
        ids.sort();
        want.sort();
        assert_eq!(ids, want, "{name}");
        assert_eq!(folder.names(), ["customers.csv", "people.csv"], "{name}: no part file left");
    });
}

/// Through the test sshd on one server of each server family: the service's name as the host
/// resolves only behind the sshd, so a file proves the export went through it (`mysql80`'s is
/// above).
#[test]
fn table_export_csv_through_the_sshd_on_pgnew_and_mariadbnew() {
    let db = dbee_testkit::require_testdb!();
    for server in ["pgnew", "mariadbnew"] {
        let server = db.server(server).unwrap();
        let t = dbee_testkit::target(server);
        let home = dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
        let mut s = session_in(home);
        let config = via_ssh_to(server, &config_for(&t), SshAuth::Key { path: None });
        assert_eq!(config.host, server.name);
        let id = save(&mut s, config, Some(db.password.clone()));
        open(&mut s, json!({ "id": id }));
        let folder = Folder::new();
        let path = folder.0.join("big_rows.csv");
        // The first 20,000 rows: many batches, through the tunnel.
        let view = unique("export_ssh_v");
        let _view = Scratch(&t, vec![format!("VIEW IF EXISTS scratch.{view}")]);
        q(&t, &format!("CREATE VIEW scratch.{view} AS SELECT id, payload FROM shop.big_rows WHERE id <= 20000"));
        run(&mut s, "schema.refresh", json!({}));
        let done = run(&mut s, "table.export", json!({ "schema": "scratch", "table": view, "path": path }));
        assert_eq!(done["rows"], json!(20_000), "{}", server.name);
        let text = std::fs::read_to_string(&path).unwrap();
        let mut ids: Vec<u64> = text.lines().skip(1).map(|l| l.split(',').next().unwrap().parse().unwrap()).collect();
        ids.sort_unstable();
        assert!(ids.iter().copied().eq(1..=20_000), "{}", server.name);
        assert!(text.starts_with("id,payload\n") && text.contains("\n20000,payload 20000\n"), "{}", server.name);
    }
}

/// The peak memory and the rate of a million-row export (`shop.big_rows`) of `t`: the process's
/// `VmHWM` before and after, printed, and the peak's growth bounded.
fn million_rows_sample(t: &TestTarget) {
    let mut s = connected(t);
    let folder = Folder::new();
    let path = folder.0.join("big_rows.csv");
    let hwm = || {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap()
    };
    let before = hwm();
    let began = Instant::now();
    let done = run(&mut s, "table.export", json!({ "schema": t.schema("shop"), "table": "big_rows", "path": path }));
    let took = began.elapsed();
    let after = hwm();
    let rows = done["rows"].as_u64().unwrap();
    let bytes = std::fs::metadata(&path).unwrap().len();
    println!(
        "million_rows_memory_sample on {}: {rows} rows, {bytes} bytes in {:.2} s: {:.0} rows/s, {:.1} MB/s; VmHWM {before} kB before, {after} kB after, +{} kB",
        t.name(),
        took.as_secs_f64(),
        rows as f64 / took.as_secs_f64(),
        bytes as f64 / 1e6 / took.as_secs_f64(),
        after.saturating_sub(before)
    );
    assert_eq!(rows, 1_000_000);
    assert!(after.saturating_sub(before) < 64 * 1024, "the peak grew by more than 64 MiB: {before} → {after} kB");
}

/// [`million_rows_sample`] on `mysql80`. Run alone:
/// `cargo test --workspace --test export -- --ignored --exact million_rows_memory_sample --nocapture`.
#[test]
#[ignore = "timing and memory: a million rows, run by hand"]
fn million_rows_memory_sample() {
    dbee_testkit::require_testdb!();
    million_rows_sample(&mysql80());
}

/// [`million_rows_sample`] on `pgnew`, run alone as above.
#[test]
#[ignore = "timing and memory: a million rows, run by hand"]
fn million_rows_memory_sample_pgnew() {
    let db = dbee_testkit::require_testdb!();
    million_rows_sample(&dbee_testkit::target(db.server("pgnew").unwrap()));
}

/// [`million_rows_sample`] on a copy of the SQLite seed, run alone as above.
#[test]
#[ignore = "timing and memory: a million rows, run by hand"]
fn million_rows_memory_sample_sqlite() {
    let t = dbee_testkit::targets_of(&[dbee_testkit::Kind::Sqlite]).pop().expect("the SQLite seed");
    million_rows_sample(&t);
}

/// The servers and the file a test of every engine family runs on: one Postgres, MySQL, MariaDB
/// and SQLite each.
fn one_per_engine() -> Vec<TestTarget> {
    common::engine_targets().into_iter().filter(|t| ["pgnew", "mysql80", "mariadbnew", "sqlite"].contains(&t.name().as_str())).collect()
}

/// A scratch table of each engine's own types, with NULL, empty and awkward values, made before
/// the session connects so its catalog has it: its name and the column list's DDL.
fn awkward_table(t: &TestTarget) -> (Scratch<'_>, String, &'static str) {
    let table = unique("export_fmt");
    let (ddl, rows) = match common::kind_of(t) {
        dbee_config::DbKind::Postgres => (
            "id int PRIMARY KEY, name text, note varchar(20), raw bytea, doc jsonb, amount numeric(12,3), at timestamptz, flag boolean",
            "(1, 'it''s', NULL, '\\x00ff', '{\"a\": [1, \"x\\\\y\"], \"b\": {\"c\": null}}', 12.5, '2025-01-02 03:04:05+00', true), \
             (2, '', 'back\\slash', NULL, NULL, -0.001, NULL, false), \
             (3, NULL, 'ünï \"q\"', '\\x', '[]', NULL, NULL, NULL)",
        ),
        dbee_config::DbKind::MySql | dbee_config::DbKind::MariaDb => (
            "id INT PRIMARY KEY, name TEXT, note VARCHAR(20), raw VARBINARY(16), doc JSON, amount DECIMAL(12,3), at DATETIME(3), flag TINYINT(1)",
            "(1, 'it''s', NULL, 0x00FF, '{\"a\": [1, \"x\\\\\\\\y\"], \"b\": {\"c\": null}}', 12.5, '2025-01-02 03:04:05', 1), \
             (2, '', 'back\\\\slash', NULL, NULL, -0.001, NULL, 0), \
             (3, NULL, 'ünï \"q\"', X'', '[]', NULL, NULL, NULL)",
        ),
        _ => (
            "id INTEGER PRIMARY KEY, name TEXT, note VARCHAR(20), raw BLOB, doc JSON, amount NUMERIC, at TEXT, flag INTEGER",
            "(1, 'it''s', NULL, X'00FF', '{\"a\": [1, \"x\\\\y\"], \"b\": {\"c\": null}}', 12.5, '2025-01-02 03:04:05', 1), \
             (2, '', 'back\\slash', NULL, NULL, -0.001, NULL, 0), \
             (3, NULL, 'ünï \"q\"', X'', '[]', NULL, NULL, NULL)",
        ),
    };
    let guard = scratch_table(t, &table, &format!("CREATE TABLE {{t}} ({ddl})"));
    q(t, &format!("INSERT INTO {}.{table} VALUES {rows}", t.schema("scratch")));
    (guard, table, ddl)
}

/// JSON and JSON Lines on one server of each engine: an array of objects and one object per line,
/// NULL as null, and the JSON column nested as JSON.
#[test]
fn json_and_jsonl_nest_json_columns_on_each_engine() {
    dbee_testkit::require_testdb!();
    for t in one_per_engine() {
        let name = t.name();
        let (_scratch, table, _) = awkward_table(&t);
        let mut s = connected(&t);
        let folder = Folder::new();
        let schema = t.schema("scratch");
        let path = folder.0.join("t.json");
        let done = run(&mut s, "table.export", json!({ "schema": schema, "table": table, "path": path, "format": "json" }));
        assert_eq!(done["rows"], json!(3), "{name}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.starts_with('\u{feff}'), "{name}: no byte order mark");
        let rows: Vec<Json> = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}: {text}"));
        assert_eq!(rows.len(), 3, "{name}");
        let by_id = |id: u64| rows.iter().find(|r| r["id"] == json!(id)).unwrap_or_else(|| panic!("{name}: no row {id}: {text}"));
        assert_eq!(by_id(1)["doc"]["a"], json!([1, "x\\y"]), "{name}: the JSON column nests: {text}");
        assert_eq!(by_id(1)["doc"]["b"], json!({ "c": null }), "{name}");
        assert_eq!(by_id(3)["doc"], json!([]), "{name}");
        assert_eq!((&by_id(2)["doc"], &by_id(3)["name"], &by_id(1)["note"]), (&Json::Null, &Json::Null, &Json::Null), "{name}: NULL is null");
        assert_eq!((&by_id(2)["name"], &by_id(1)["name"]), (&json!(""), &json!("it's")), "{name}");
        assert_eq!((&by_id(2)["note"], &by_id(3)["note"]), (&json!("back\\slash"), &json!("ünï \"q\"")), "{name}");
        // JSON Lines: the same objects, one per line.
        let path = folder.0.join("t.jsonl");
        run(&mut s, "table.export", json!({ "schema": schema, "table": table, "path": path, "format": "jsonl" }));
        let lines: Vec<Json> = std::fs::read_to_string(&path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines, rows, "{name}");
        assert_eq!(folder.names(), ["t.json", "t.jsonl"], "{name}");
    }
}

/// A Postgres table's CSV and JSON are printed plainly whatever the login's own settings say:
/// times in ISO with their offset, every float digit. This login prints times as `SQL, DMY` in
/// Asia/Kolkata (`… IST`, which Postgres reads back as Israel's time) and rounds floats
/// (`extra_float_digits = 0`).
#[test]
fn postgres_csv_and_json_are_printed_plainly() {
    dbee_testkit::require_testdb!();
    const PASSWORD: &str = "plain-printing";
    let t = dbee_testkit::target(common::pgnew());
    let (role, table) = (unique("plain_role"), unique("plain_t"));
    let _role = Scratch(&t, vec![format!("OWNED BY \"{role}\""), format!("ROLE IF EXISTS \"{role}\"")]);
    let _t = scratch_table(&t, &table, "CREATE TABLE {t} (id int PRIMARY KEY, at timestamptz, x float8)");
    q(&t, &format!("INSERT INTO scratch.{table} VALUES (1, '2025-01-02 03:04:05+00', 0.1::float8 + 0.2::float8)"));
    q(&t, &format!("CREATE ROLE \"{role}\" LOGIN PASSWORD '{PASSWORD}'"));
    for setting in ["DateStyle = 'SQL, DMY'", "TimeZone = 'Asia/Kolkata'", "extra_float_digits = 0"] {
        q(&t, &format!("ALTER ROLE \"{role}\" SET {setting}"));
    }
    q(&t, &format!("GRANT USAGE ON SCHEMA scratch TO \"{role}\"; GRANT SELECT ON scratch.{table} TO \"{role}\""));
    let mut s = common::session();
    let id = save(&mut s, dbee_config::ConnectionConfig { user: role.clone(), ..config_for(&t) }, Some(PASSWORD.into()));
    open(&mut s, json!({ "id": id }));
    let folder = Folder::new();
    for format in ["csv", "json"] {
        let path = folder.0.join(format!("t.{format}"));
        run(&mut s, "table.export", json!({ "schema": "scratch", "table": table, "path": path, "format": format }));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("2025-01-02 08:34:05+05:30") && text.contains("0.30000000000000004"), "{format}: {text}");
    }
}

/// SQL INSERTs, the test that matters: run against a scratch table of the same definition on the
/// same engine, they give back the same rows. One server of each engine.
#[test]
fn sql_export_round_trips_on_each_engine() {
    dbee_testkit::require_testdb!();
    for t in one_per_engine() {
        let name = t.name();
        let (_scratch, table, ddl) = awkward_table(&t);
        let copy = unique("export_copy");
        let _copy = scratch_table(&t, &copy, &format!("CREATE TABLE {{t}} ({ddl})"));
        let mut s = connected(&t);
        let folder = Folder::new();
        let schema = t.schema("scratch");
        let path = folder.0.join("t.sql");
        // The table name only, as the dialog prefills it; it is run inside the scratch schema.
        let done = run(&mut s, "table.export", json!({ "schema": schema, "table": table, "path": path, "format": "sql", "sqlTable": copy }));
        assert_eq!(done["rows"], json!(3), "{name}");
        let text = std::fs::read_to_string(&path).unwrap();
        // The file names itself and its engine; MySQL's then sets the zone its TIMESTAMP values
        // were read in, Postgres's its encoding.
        let first = match common::kind_of(&t) {
            dbee_config::DbKind::MySql | dbee_config::DbKind::MariaDb => "-- dbee rows export (MySQL)\nSET time_zone = '+00:00';\nINSERT INTO ",
            dbee_config::DbKind::Postgres => "-- dbee rows export (PostgreSQL)\nSET client_encoding = 'UTF8';\nINSERT INTO ",
            _ => "-- dbee rows export (SQLite)\nINSERT INTO ",
        };
        assert!(text.starts_with(first), "{name}: {text}");
        assert!(text.ends_with(";\n-- dbee rows export complete\n"), "{name}: the file says it is whole: {text}");
        let into = match common::kind_of(&t) {
            dbee_config::DbKind::Postgres => format!("SET search_path = {schema};\n{text}"),
            dbee_config::DbKind::Sqlite => text.clone(),
            _ => format!("USE {schema};\n{text}"),
        };
        q(&t, &into);
        let all = |table: &str| q(&t, &format!("SELECT * FROM {schema}.{table} ORDER BY id"));
        assert_eq!(all(&copy), all(&table), "{name}: the statements give back the rows: {text}");
        // The table name is required to be a name.
        let e =
            s.execute("table.export", json!({ "schema": schema, "table": table, "path": folder.0.join("x.sql"), "format": "sql", "sqlTable": "" }));
        assert_eq!(e.unwrap_err().code(), "badParams", "{name}");
    }
}

/// SQLite stores each value with its own type, whatever the column declares: the SQL export
/// writes each value as a literal of that type, so a fresh file loaded from it holds the same
/// type and the same value in every cell (reals to the last bit, text with a NUL, a blob in a
/// TEXT column, text in a BLOB column, an integer in an untyped column). Loaded by `sqlite3`.
#[test]
fn sqlite_sql_export_keeps_each_values_storage_class() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let shell = |file: &Path, sql: &str| {
        use std::io::Write as _;
        let mut child = std::process::Command::new(&sqlite3)
            .arg(file)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(sql.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let ddl = "CREATE TABLE t(id INTEGER PRIMARY KEY, anything, txt TEXT, bin BLOB, num NUMERIC);\n";
    let mut s = common::session();
    let source = s.home.home.join("classes.sqlite");
    shell(
        &source,
        &format!(
            "{ddl}INSERT INTO t VALUES \
             (1, 42, X'00FF', 'abc', 'not a number'), \
             (2, 0.30000000000000004, 'it''s', X'', 1e300), \
             (3, 'text', CAST(X'610062' AS TEXT), 1.5, X'01'), \
             (4, X'0102', 9007199254740993, -7, 2.5), \
             (5, NULL, NULL, 'x', NULL);"
        ),
    );
    let c =
        dbee_config::ConnectionConfig { name: "file".into(), kind: dbee_config::DbKind::Sqlite, file: Some(source.clone()), ..Default::default() };
    let id = save(&mut s, c, None);
    open(&mut s, json!({ "id": id }));
    let out = s.home.home.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let path = out.join("t.sql");
    let done = run(&mut s, "table.export", json!({ "schema": "main", "table": "t", "path": path, "format": "sql", "sqlTable": "t" }));
    assert_eq!(done["rows"], json!(5));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("-- dbee rows export (SQLite)\n") && text.ends_with(";\n-- dbee rows export complete\n"), "{text}");
    let back = out.join("back.sqlite");
    shell(&back, &format!("{ddl}{text}"));
    let cell = |c: &str| format!("typeof({c}) || ':' || CASE typeof({c}) WHEN 'real' THEN printf('%!.17g', {c}) ELSE hex({c}) END");
    let probe = format!("SELECT id, {}, {}, {}, {} FROM t ORDER BY id;", cell("anything"), cell("txt"), cell("bin"), cell("num"));
    let want = shell(&source, &probe);
    assert!(want.contains("integer:3432") && want.contains("real:0.30000000000000004"), "{want}");
    assert_eq!(shell(&back, &probe), want, "every cell keeps its type and value: {text}");
}

/// The same for a query tab's result held in memory, which is written without the server: a
/// complete result, and the rows shown of a cut one (which cannot be read again), each load back
/// with every cell's type and value, sorted rows included. Loaded by `sqlite3`.
#[test]
fn a_held_sqlite_result_keeps_each_values_storage_class_in_sql() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let shell = |file: &Path, sql: &str| {
        use std::io::Write as _;
        let mut child = std::process::Command::new(&sqlite3)
            .arg(file)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(sql.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let ddl = "CREATE TABLE t(id INTEGER PRIMARY KEY, anything, txt TEXT, bin BLOB, num NUMERIC);\n";
    let mut s = common::session();
    let source = s.home.home.join("held.sqlite");
    // Five rows of every class in every column, then 10,000 more, so `SELECT *` is cut.
    shell(
        &source,
        &format!(
            "{ddl}INSERT INTO t VALUES \
             (1, 42, X'00FF', 'abc', 'not a number'), \
             (2, 0.30000000000000004, 'it''s', X'', 1e300), \
             (3, 'text', CAST(X'610062' AS TEXT), 1.5, X'01'), \
             (4, X'0102', 9007199254740993, -7, 2.5), \
             (5, NULL, CAST(X'FF61' AS TEXT), 'x', 0.1);\n\
             WITH RECURSIVE n(i) AS (SELECT 6 UNION ALL SELECT i + 1 FROM n WHERE i < 10005) \
             INSERT INTO t SELECT i, i * 0.1, 'r', X'AB', i FROM n;"
        ),
    );
    let c =
        dbee_config::ConnectionConfig { name: "file".into(), kind: dbee_config::DbKind::Sqlite, file: Some(source.clone()), ..Default::default() };
    let id = save(&mut s, c, None);
    open(&mut s, json!({ "id": id }));
    let out = s.home.home.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let cell = |c: &str| format!("typeof({c}) || ':' || CASE typeof({c}) WHEN 'real' THEN printf('%!.17g', {c}) ELSE hex({c}) END");
    let probe = |rows: &str| {
        format!("SELECT id, {}, {}, {}, {} FROM t WHERE id {rows} ORDER BY id;", cell("anything"), cell("txt"), cell("bin"), cell("num"))
    };
    let loaded = |text: &str, name: &str| {
        let back = out.join(name);
        shell(&back, &format!("{ddl}{text}"));
        back
    };
    // A complete result, sorted in memory by a column of mixed classes.
    run(&mut s, "tab.newQuery", json!({ "text": "SELECT * FROM t WHERE id <= 5" }));
    let r = run(&mut s, "query.run", json!({}));
    assert_eq!(r["results"][0]["complete"], true, "{r}");
    run(&mut s, "query.sortResult", json!({ "column": 1, "dir": "desc" }));
    let path = out.join("all.sql");
    let done = run(&mut s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "t" }));
    assert_eq!((&done["rows"], &done["scope"]), (&json!(5), &json!("all")), "{done}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("-- dbee rows export (SQLite)\nINSERT INTO ") && text.ends_with(";\n-- dbee rows export complete\n"), "{text}");
    let want = shell(&source, &probe("<= 5"));
    assert!(want.contains("integer:3432") && want.contains("real:0.30000000000000004") && want.contains("text:FF61"), "{want}");
    assert_eq!(shell(&loaded(&text, "all.sqlite"), &probe("<= 5")), want, "every cell keeps its type and value: {text}");
    // The rows shown of a cut result.
    run(&mut s, "query.setText", json!({ "text": "SELECT * FROM t ORDER BY id" }));
    let r = run(&mut s, "query.run", json!({}));
    assert_eq!(r["results"][0]["complete"], false, "{r}");
    let path = out.join("shown.sql");
    let done = run(&mut s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "t", "rows": "shown" }));
    assert_eq!((&done["rows"], &done["scope"]), (&json!(10_000), &json!("shown")), "{done}");
    let back = loaded(&std::fs::read_to_string(&path).unwrap(), "shown.sqlite");
    assert_eq!(shell(&back, &probe("<= 10000")), shell(&source, &probe("<= 10000")), "every cell keeps its type and value");
    assert_eq!(shell(&back, "SELECT count(*) FROM t;"), "10000\n");
}

// ---- a table tab's filters and sort; several tables -------------------------------------------

/// `cells` as one CSV record by the writer's rules: NULL a bare empty field, the empty string
/// `""`, a field with the delimiter, a quote or a line break quoted with its quotes doubled.
fn csv_record(cells: &[Json]) -> String {
    let field = |c: &Json| match c.as_str() {
        None => String::new(),
        Some("") => "\"\"".to_owned(),
        Some(s) if s.contains([',', '"', '\n', '\r']) => format!("\"{}\"", s.replace('"', "\"\"")),
        Some(s) => s.to_owned(),
    };
    cells.iter().map(field).collect::<Vec<_>>().join(",") + "\n"
}

/// Every row the active table tab shows, page by page from its first, as CSV records, with the
/// header: what an export of the tab must write. `first` is the result that loaded page 1.
fn tab_pages_as_csv(s: &mut Session, first: Json) -> (String, u64) {
    let mut text = String::new();
    let mut rows = 0;
    let mut page = first;
    loop {
        let r = common::read(s);
        if text.is_empty() {
            let names: Vec<Json> = r["columns"].as_array().unwrap().iter().map(|c| c["name"].clone()).collect();
            text = csv_record(&names);
        }
        for row in r["rows"].as_array().unwrap() {
            text.push_str(&csv_record(row.as_array().unwrap()));
            rows += 1;
        }
        if page["hasNext"] != json!(true) {
            return (text, rows);
        }
        page = run(s, "table.page", json!({ "to": "next" }));
    }
}

/// A scratch table of 1,000 rows over ten pages: `grp` with ties and NULLs, `name` with a quote,
/// a comma and NULLs. Made before `s` refreshes its catalog.
fn tab_table(t: &TestTarget) -> (Scratch<'_>, String) {
    let table = unique("export_tab");
    let guard = scratch_table(t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY, grp INT NULL, name VARCHAR(50) NULL)");
    let values: Vec<String> = (1..=1000)
        .map(|i| {
            let grp = if i % 7 == 0 { "NULL".to_owned() } else { (i % 4).to_string() };
            let name = match i % 3 {
                0 => "'O''Brien'",
                1 => "NULL",
                _ => "'x \"y\", z'",
            };
            format!("({i}, {grp}, {name})")
        })
        .collect();
    q(t, &format!("INSERT INTO {}.{table} VALUES {}", t.schema("scratch"), values.join(", ")));
    (guard, table)
}

/// On every engine the file of a filtered and sorted tab holds exactly the rows its pages show,
/// in their order: a filter on NULL, a text filter with a quote, a sort on a column with ties.
#[test]
fn export_honours_the_tabs_filters_and_sort() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let (_scratch, table) = tab_table(t);
        run(s, "schema.refresh", json!({}));
        let schema = t.schema("scratch");
        let folder = Folder::new();
        let cases = [
            (json!([{ "column": "grp", "op": "isNull", "value": "" }]), None),
            (json!([{ "column": "name", "op": "eq", "value": "O'Brien" }]), Some(("grp", "desc"))),
            (json!([]), Some(("grp", "asc"))),
            (json!([{ "column": "name", "op": "like", "value": "%\"y\",%" }]), Some(("name", "asc"))),
        ];
        for (i, (filters, sort)) in cases.into_iter().enumerate() {
            common::open_table(s, schema, &table);
            let mut first = run(s, "table.setFilters", json!({ "filters": filters }));
            if let Some((column, dir)) = sort {
                first = run(s, "table.sort", json!({ "column": column, "dir": dir }));
            }
            let (want, rows) = tab_pages_as_csv(s, first);
            assert!(rows > 100, "{name} case {i}: more than one page ({rows})");
            // From the first page again: the export is of the tab, not of the page shown.
            run(s, "table.page", json!({ "to": "first" }));
            let path = folder.0.join(format!("case{i}.csv"));
            let done = run(s, "table.export", json!({ "path": path }));
            assert_eq!(done["rows"], json!(rows), "{name} case {i}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), want, "{name} case {i}: {filters} {sort:?}");
            run(s, "tab.close", json!({}));
        }
    });
}

/// Every format on every engine, from a filtered tab: the file parses and holds the tab's rows.
#[test]
fn export_each_format_on_every_engine() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let (_scratch, table) = tab_table(t);
        run(s, "schema.refresh", json!({}));
        common::open_table(s, t.schema("scratch"), &table);
        run(s, "table.setFilters", json!({ "filters": [{ "column": "grp", "op": "eq", "value": "2" }] }));
        let want = q(t, &format!("SELECT count(*) FROM {}.{table} WHERE grp = 2", t.schema("scratch")));
        let folder = Folder::new();
        for format in ["csv", "json", "jsonl", "sql"] {
            let path = folder.0.join(format!("t.{format}"));
            let done = run(s, "table.export", json!({ "path": path, "format": format }));
            assert_eq!(done["rows"].to_string(), want, "{name} {format}");
            let text = std::fs::read_to_string(&path).unwrap();
            let n = match format {
                "csv" => text.lines().count() - 1,
                "json" => serde_json::from_str::<Vec<Json>>(&text).unwrap().len(),
                "jsonl" => text.lines().filter(|l| serde_json::from_str::<Json>(l).unwrap().is_object()).count(),
                _ => text.lines().filter(|l| l.starts_with("  (")).count(),
            };
            assert_eq!(n.to_string(), want, "{name} {format}: {}", &text[..text.len().min(300)]);
        }
    });
}

/// `schema.exportTables`: one file per table, named `<schema>.<table>.<ext>`, in a folder it makes;
/// files there are replaced only when told (`overwriteFiles`).
#[test]
fn export_tables_writes_one_file_each() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let schema = t.schema("scratch");
        let (a, b, other) = (unique("export_a"), unique("export_b"), unique("export_c"));
        let _a = scratch_table(t, &a, "CREATE TABLE {t} (id INT PRIMARY KEY, name VARCHAR(20) NULL)");
        let _b = scratch_table(t, &b, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let _c = scratch_table(t, &other, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        q(t, &format!("INSERT INTO {schema}.{a} VALUES (1, 'x'), (2, NULL), (3, '')"));
        run(s, "schema.refresh", json!({}));
        let outer = Folder::new();
        let folder = outer.0.join("tables");
        let params = json!({ "schema": schema, "tables": [a, b], "folder": folder, "format": "csv" });
        let done = run(s, "schema.exportTables", params.clone());
        assert_eq!(keys(&done), ["bytes", "files", "folder", "job", "ms", "rows", "warnings"], "{name}");
        assert_eq!((&done["rows"], &done["folder"]), (&json!(3), &json!(folder)), "{name}");
        let (fa, fb) = (folder.join(format!("{schema}.{a}.csv")), folder.join(format!("{schema}.{b}.csv")));
        assert_eq!(done["files"], json!([{ "table": a, "path": fa, "rows": 3 }, { "table": b, "path": fb, "rows": 0 }]), "{name}");
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "id,name\n1,x\n2,\n3,\"\"\n", "{name}");
        assert_eq!(std::fs::read_to_string(&fb).unwrap(), "id\n", "{name}");
        let mut names: Vec<String> = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        let mut want = vec![format!("{schema}.{a}.csv"), format!("{schema}.{b}.csv")];
        want.sort();
        assert_eq!(names, want, "{name}: one file each, nothing else");
        // Again: the files are there, so it asks, and changes nothing.
        std::fs::write(&fb, "keep\n").unwrap();
        let e = s.execute("schema.exportTables", params.clone()).unwrap_err();
        assert_eq!((e.code(), e.data()), ("needsConfirm", json!({ "what": "overwriteFiles" })), "{name}");
        assert_eq!(std::fs::read_to_string(&fb).unwrap(), "keep\n");
        let mut forced = params;
        forced["force"] = json!(true);
        run(s, "schema.exportTables", forced);
        assert_eq!(std::fs::read_to_string(&fb).unwrap(), "id\n", "{name}");
        // A table the schema lacks is refused before anything is written.
        let e = s.execute("schema.exportTables", json!({ "schema": schema, "tables": ["no_such_table"], "folder": outer.0.join("x") })).unwrap_err();
        assert_eq!(e.code(), "badParams", "{name}: {e}");
        assert!(!outer.0.join("x").exists(), "{name}");
    });
}

/// An export that only asks whether to replace its files changes nothing on disk, and no export
/// reads back a file another one left beside its target: `….dbee-old` names and other files of
/// the folder stay as they are, also when the forced export then replaces its own file.
#[test]
fn an_asking_export_changes_nothing_on_disk() {
    dbee_testkit::require_testdb!();
    let t = dbee_testkit::targets_of(&[dbee_testkit::Kind::Sqlite]).pop().expect("the SQLite seed");
    let schema = t.schema("scratch");
    let a = unique("export_a");
    let _a = scratch_table(&t, &a, "CREATE TABLE {t} (id INT PRIMARY KEY)");
    let mut s = connected(&t);
    let folder = Folder::new();
    let target = folder.0.join(format!("{schema}.{a}.csv"));
    std::fs::write(&target, "the last export\n").unwrap();
    let old_names = [
        folder.0.join(format!(".dbee-999999999-0-{schema}.{a}.csv.dbee-old")),
        folder.0.join(format!("{schema}.{a}.csv.dbee-old")),
        folder.0.join(".dbee-999999999-1-notes.csv.dbee-old"),
    ];
    for (i, old) in old_names.iter().enumerate() {
        std::fs::write(old, format!("older {i}\n")).unwrap();
    }
    let notes = folder.0.join("notes.csv");
    std::fs::write(&notes, "written by the user since\n").unwrap();
    let before = folder.names();
    let params = json!({ "schema": schema, "tables": [a], "folder": folder.0 });
    let e = s.execute("schema.exportTables", params.clone()).unwrap_err();
    assert_eq!((e.code(), e.data()), ("needsConfirm", json!({ "what": "overwriteFiles" })));
    assert_eq!(folder.names(), before, "a question touches no file");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "the last export\n");
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "written by the user since\n");
    let mut forced = params;
    forced["force"] = json!(true);
    let done = run(&mut s, "schema.exportTables", forced);
    assert_eq!(done.get("restored"), None, "{done}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "id\n");
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "written by the user since\n");
    for (i, old) in old_names.iter().enumerate() {
        assert_eq!(std::fs::read_to_string(old).unwrap(), format!("older {i}\n"), "{}", old.display());
    }
    assert_eq!(folder.names(), before, "no name added or taken away");
}

/// The third of five tables fails: the two files written before it are there, whole, and the
/// error says which files were written and which were not, after a full stop that ends the
/// server's words; the files of the tables not written are as they were. A destination that is a
/// link (here to a file outside the folder) is replaced by the export's own file when its table
/// is written, and left as it was when it is not: the linked file is never read or written, and
/// no other name appears in the folder.
#[cfg(unix)]
#[test]
fn the_third_of_five_tables_fails() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let schema = t.schema("scratch");
        let (a, b, v, d, e) = (unique("export_a"), unique("export_b"), unique("export_v"), unique("export_d"), unique("export_e"));
        let _a = scratch_table(t, &a, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let _b = scratch_table(t, &b, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let _d = scratch_table(t, &d, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let _e = scratch_table(t, &e, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let _v = Scratch(t, vec![format!("VIEW IF EXISTS {schema}.{v}")]);
        q(t, &format!("INSERT INTO {schema}.{a} VALUES (1), (2), (3)"));
        // A view whose second row is an error on the server.
        let boom = match common::kind_of(t) {
            dbee_config::DbKind::Sqlite => format!("SELECT id, json(CASE WHEN id >= 2 THEN 'x' ELSE '1' END) AS boom FROM {schema}.{a}"),
            _ => format!("SELECT x.id, (SELECT k.id FROM {schema}.{a} k WHERE x.id >= 2) AS boom FROM {schema}.{a} x"),
        };
        q(t, &format!("CREATE VIEW {schema}.{v} AS {boom}"));
        run(s, "schema.refresh", json!({}));
        let outer = Folder::new();
        // Into a folder the export makes, failing on its first table: the folder goes.
        let made = outer.0.join("made");
        let err = common::run_err(s, "schema.exportTables", json!({ "schema": schema, "tables": [v, a], "folder": made }));
        assert_eq!(err.code(), "server", "{name}: {err}");
        assert!(!made.exists(), "{name}: the folder it made is gone: {:?}", std::fs::read_dir(&made).map(|d| d.count()));
        assert_eq!(s.inspect()["transfers"], json!([]));
        // Into a folder that is there, replacing what is there.
        let there = outer.0.join("there");
        std::fs::create_dir(&there).unwrap();
        let victim = outer.0.join("victim.txt");
        std::fs::write(&victim, "not the export's\n").unwrap();
        let file = |table: &str| there.join(format!("{schema}.{table}.csv"));
        std::os::unix::fs::symlink(&victim, file(&a)).unwrap();
        std::fs::write(file(&d), "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, file(&e)).unwrap();
        let tables = [&a, &b, &v, &d, &e];
        let err = common::run_err(s, "schema.exportTables", json!({ "schema": schema, "tables": tables, "folder": there, "force": true }));
        assert_eq!(err.code(), "server", "{name}: {err}");
        let written = json!([{ "table": a, "path": file(&a), "rows": 3 }, { "table": b, "path": file(&b), "rows": 0 }]);
        assert_eq!(err.data()["written"], written, "{name}: {}", err.data());
        let not_written: Vec<Json> = [&v, &d, &e].iter().map(|t| json!({ "table": t, "path": file(t) })).collect();
        assert_eq!(err.data()["notWritten"], json!(not_written), "{name}: {}", err.data());
        let said = err.to_string();
        for table in tables {
            assert!(said.contains(&format!("{schema}.{table}.csv")), "{name}: the message names {table}: {said}");
        }
        assert!(said.contains(". Written: ") && !said.contains(") Written: "), "{name}: no full stop before Written: {said}");
        assert!(std::fs::symlink_metadata(file(&a)).unwrap().file_type().is_file(), "{name}: the link is replaced");
        assert_eq!(std::fs::read_to_string(file(&a)).unwrap(), "id\n1\n2\n3\n", "{name}");
        assert_eq!(std::fs::read_to_string(file(&b)).unwrap(), "id\n", "{name}");
        assert_eq!(std::fs::read_to_string(file(&d)).unwrap(), "keep\n", "{name}");
        assert_eq!(std::fs::read_link(file(&e)).unwrap(), victim, "{name}: the link of a table not written stays");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "not the export's\n", "{name}");
        let mut names: Vec<String> = [&a, &b, &d, &e].iter().map(|t| format!("{schema}.{t}.csv")).collect();
        names.sort();
        let mut left: Vec<String> = std::fs::read_dir(&there).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, names, "{name}: no other name");
        assert_eq!(outer.names(), ["there", "victim.txt"], "{name}");
    });
}

/// Several tables on `mysql80`: progress as tables done of tables in all, the table being written
/// as the object; a cancel keeps the first table's file, finished before it, and says so.
#[test]
fn export_tables_progress_and_cancel() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let a = unique("export_a");
    let _a = scratch_table(&t, &a, "CREATE TABLE {t} (id INT PRIMARY KEY)");
    q(&t, &format!("INSERT INTO scratch.{a} VALUES (1), (2)"));
    let mut s = connected(&t);
    let folder = Folder::new();
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("schema.exportTables", json!({ "schema": "scratch", "tables": [a, view], "folder": folder.0 })));
    // The first table's 2 rows, then the view's first 5,000.
    let p = transfer_until(&mut s, "5,002 rows written", |t| t["rows"] == HELD_ROWS + 2);
    assert_eq!((&p["from"], &p["itemsDone"], &p["itemsTotal"]), (&json!({ "schema": "scratch" }), &json!(1), &json!(2)), "{p}");
    assert_eq!(p["object"], json!(format!("scratch.{view}")), "{p}");
    assert_eq!(p["share"], json!(0.5), "{p}");
    assert_eq!(run(&mut s, "export.cancel", json!({})), json!({ "job": job, "sent": true }));
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "cancelled", "{e}");
    let first = folder.0.join(format!("scratch.{a}.csv"));
    assert_eq!(e.data()["written"], json!([{ "table": a, "path": first, "rows": 2 }]), "{}", e.data());
    assert_eq!(e.data()["notWritten"], json!([{ "table": view, "path": folder.0.join(format!("scratch.{view}.csv")) }]), "{}", e.data());
    assert_eq!(folder.names(), [format!("scratch.{a}.csv")], "the finished table's file, and no part file");
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "id\n1\n2\n");
    drop(hold);
    until_statement_gone(&t, &view);
}

/// A file made at a later table's place while the export runs (by someone else, or as another
/// table's of this export on a folder that ignores case) is never replaced, and the job does not
/// ask: the export ends with the file error that says a file appeared there, naming the files
/// written and the one not, and the file stays as it was.
#[test]
fn a_file_made_at_a_later_tables_place_ends_the_export_with_a_file_error() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let (a, c) = (unique("export_a"), unique("export_c"));
    let _a = scratch_table(&t, &a, "CREATE TABLE {t} (id INT PRIMARY KEY)");
    let _c = scratch_table(&t, &c, "CREATE TABLE {t} (id INT PRIMARY KEY)");
    q(&t, &format!("INSERT INTO scratch.{a} VALUES (1), (2)"));
    let mut s = connected(&t);
    let folder = Folder::new();
    let file = |table: &str| folder.0.join(format!("scratch.{table}.csv"));
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("schema.exportTables", json!({ "schema": "scratch", "tables": [a, view, c], "folder": folder.0 })));
    // The first table's file done, the view held: then a file at the third table's place.
    let p = transfer_until(&mut s, "5,002 rows written", |t| t["rows"] == HELD_ROWS + 2);
    assert_eq!(p["itemsDone"], json!(1), "{p}");
    std::fs::write(file(&c), "not the export's\n").unwrap();
    drop(hold);
    let e = s.wait(job, T).unwrap_err();
    assert_eq!((e.code(), &e.data()["path"]), ("file", &json!(file(&c))), "{e}");
    let written = json!([{ "table": a, "path": file(&a), "rows": 2 }, { "table": view, "path": file(&view), "rows": ALL_ROWS }]);
    assert_eq!(e.data()["written"], written, "{}", e.data());
    assert_eq!(e.data()["notWritten"], json!([{ "table": c, "path": file(&c) }]), "{}", e.data());
    let said = e.to_string();
    let end = format!(
        ": a file appeared there after the export started (another table of this export whose file name this folder does not tell \
         apart from `{c}`'s, or a file made meanwhile): it was not replaced. Written: scratch.{a}.csv, scratch.{view}.csv. \
         Not written: scratch.{c}.csv."
    );
    assert!(said.starts_with("dbee can't write ") && said.ends_with(&end), "{said}");
    assert_eq!(std::fs::read_to_string(file(&c)).unwrap(), "not the export's\n", "the file made meanwhile stays as it was");
}

/// Exports a parent table, a view that waits, and a child table of `t` together, and writes a
/// parent row and its child while the view waits: the rows are in neither file, so the child's
/// file names no parent the parent's file lacks. On a server the view waits for a lock the test
/// holds until its rows are written. On SQLite it counts for about a second, and the test's write
/// starts meanwhile and waits for the file's lock.
fn one_snapshot_on(t: &TestTarget) {
    let name = t.name();
    let schema = t.schema("scratch");
    let (parent, wait, child, key) = (unique("export_p"), unique("export_w"), unique("export_c"), unique("export_lock"));
    let _p = scratch_table(t, &parent, "CREATE TABLE {t} (id INT PRIMARY KEY)");
    let _c = scratch_table(t, &child, "CREATE TABLE {t} (id INT PRIMARY KEY, parent_id INT)");
    q(t, &format!("INSERT INTO {schema}.{parent} VALUES (1), (2)"));
    q(t, &format!("INSERT INTO {schema}.{child} VALUES (1, 1), (2, 2)"));
    let waits = if t.is_file() { t.slow_condition_sql(1) } else { t.waits_for_lock_sql(&key) };
    // MySQL 5.7 makes no view over a derived table, which the wait's condition reads, without a
    // default database.
    let in_schema = match common::kind_of(t) {
        dbee_config::DbKind::MySql | dbee_config::DbKind::MariaDb => format!("USE {schema}; "),
        _ => String::new(),
    };
    let _w = Scratch(t, vec![format!("VIEW IF EXISTS {schema}.{wait}")]);
    q(t, &format!("{in_schema}CREATE VIEW {schema}.{wait} AS SELECT id FROM {schema}.{parent} WHERE {waits}"));
    let mut s = connected(t);
    let folder = Folder::new();
    let hold = (!t.is_file()).then(|| t.hold_lock(&key).unwrap());
    let job = started(s.execute("schema.exportTables", json!({ "schema": schema, "tables": [parent, wait, child], "folder": folder.0 })));
    transfer_until(&mut s, "the parent's file written", |p| p["itemsDone"] == 1);
    let write = format!("BEGIN; INSERT INTO {schema}.{parent} VALUES (3); INSERT INTO {schema}.{child} VALUES (3, 3); COMMIT");
    // SQLite: the write's COMMIT waits for the export's read lock, as long as the export runs.
    q(t, &if t.is_file() { format!("PRAGMA busy_timeout = 60000; {write}") } else { write });
    drop(hold);
    s.wait(job, T).unwrap_or_else(|e| panic!("{name}: {e}"));
    let read = |table: &str| std::fs::read_to_string(folder.0.join(format!("{schema}.{table}.csv"))).unwrap();
    let (parents, children) = (read(&parent), read(&child));
    let ids: Vec<&str> = parents.lines().skip(1).collect();
    let named: Vec<&str> = children.lines().skip(1).filter_map(|l| l.split(',').nth(1)).collect();
    assert!(named.iter().all(|p| ids.contains(p)), "{name}: the child's file names a parent the parent's file lacks: {named:?}, {ids:?}");
    assert_eq!((parents.as_str(), children.as_str()), ("id\n1\n2\n", "id,parent_id\n1,1\n2,2\n"), "{name}");
}

/// Several tables are read in one snapshot on every server. On MySQL and MariaDB the export's
/// connection has autocommit off at REPEATABLE READ, so its first read opens a transaction whose
/// view every later read shares, with or without `START TRANSACTION WITH CONSISTENT SNAPSHOT`:
/// there the test fails when the tables are read in transactions of their own or at READ
/// COMMITTED.
#[test]
fn several_tables_are_read_in_one_snapshot() {
    dbee_testkit::require_testdb!();
    for t in common::engine_targets().iter().filter(|t| !t.is_file()) {
        one_snapshot_on(t);
    }
}

/// Several tables of a SQLite file are read in one snapshot.
#[test]
fn several_sqlite_tables_are_read_in_one_snapshot() {
    for t in common::engine_targets().iter().filter(|t| t.is_file()) {
        one_snapshot_on(t);
    }
}

/// Several tables on `mysql80` into a folder the export makes, held on its first table until
/// `end` stops it: the job's error, then nothing is left, the folder neither.
fn unfinished_into_a_new_folder(end: impl FnOnce(&mut Session)) -> String {
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let a = unique("export_a");
    let _a = scratch_table(&t, &a, "CREATE TABLE {t} (id INT PRIMARY KEY)");
    q(&t, &format!("INSERT INTO scratch.{a} VALUES (1), (2)"));
    let mut s = connected(&t);
    let outer = Folder::new();
    let folder = outer.0.join("made");
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("schema.exportTables", json!({ "schema": "scratch", "tables": [view, a], "folder": folder })));
    until_held(&mut s);
    end(&mut s);
    let code = match s.wait(job, T) {
        Ok(v) => format!("answered {v}"),
        Err(e) => e.code().to_owned(),
    };
    // A job whose connection closed may end after its answer was dropped: give it the time a
    // stop takes.
    let deadline = Instant::now() + T;
    while folder.exists() && Instant::now() < deadline {
        s.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !folder.exists(),
        "the folder it made is gone: {:?}",
        std::fs::read_dir(&folder).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
    );
    assert_eq!(outer.names(), Vec::<String>::new());
    drop(hold);
    until_statement_gone(&t, &view);
    code
}

/// CANCEL while a several-table export runs into a folder it made.
#[test]
fn an_unfinished_export_removes_the_empty_folder_it_made_on_cancel() {
    dbee_testkit::require_testdb!();
    let code = unfinished_into_a_new_folder(|s| {
        run(s, "export.cancel", json!({}));
    });
    assert_eq!(code, "cancelled");
}

/// A disconnect that stops a several-table export running into a folder it made.
#[test]
fn an_unfinished_export_removes_the_empty_folder_it_made_on_close() {
    dbee_testkit::require_testdb!();
    unfinished_into_a_new_folder(|s| {
        run(s, "connection.close", json!({ "force": true }));
    });
}

/// A disconnect while a several-table export runs asks first; answered (`force`), the close stops
/// the export, waits until it has ended `cancelled` with nothing left, and only then closes.
#[test]
fn an_answered_close_stops_the_export_then_closes() {
    dbee_testkit::require_testdb!();
    let code = unfinished_into_a_new_folder(|s| {
        let e = s.execute("connection.close", json!({})).unwrap_err();
        assert_eq!(e.data()["what"], "transferRunning", "{e}");
        assert!(e.to_string().contains("tables is still running. Disconnecting stops it: the files already written stay"), "{e}");
        let done = match s.execute("connection.close", json!({ "force": true })) {
            Ok(Outcome::Started(close)) => s.wait(close, T).unwrap_or_else(|e| panic!("{e} {}", e.data())),
            other => panic!("the close waits for the export: {other:?}"),
        };
        assert!(done.get("closed").is_some(), "{done}");
        assert!(s.state().connections.is_empty(), "closed after the export ended");
    });
    assert_eq!(code, "cancelled");
}

/// A disconnect answered COMMIT: when the COMMIT fails (a deferred foreign key), the close stops
/// there: the export still runs and the connection stays open.
#[test]
fn an_answered_close_whose_commit_fails_stops_nothing() {
    dbee_testkit::require_testdb!();
    let t = common::pg14_target();
    let (parent, child, view, key) = (unique("close_p"), unique("close_c"), unique("close_v"), unique("close_lock"));
    let _p = scratch_table(&t, &parent, "CREATE TABLE {t} (id int PRIMARY KEY)");
    let _c = scratch_table(&t, &child, &format!("CREATE TABLE {{t}} (pid int REFERENCES scratch.{parent} DEFERRABLE INITIALLY DEFERRED)"));
    let _v = Scratch(&t, vec![format!("VIEW IF EXISTS scratch.{view}")]);
    q(&t, &format!("CREATE VIEW scratch.{view} AS SELECT g FROM generate_series(1, 10) AS g WHERE {}", t.waits_for_lock_sql(&key)));
    let mut s = connected(&t);
    let folder = Folder::new();
    let hold = t.hold_lock(&key).unwrap();
    let export = started(s.execute("schema.exportTables", json!({ "schema": "scratch", "tables": [view], "folder": folder.0.join("out") })));
    run(&mut s, "tab.newQuery", json!({ "text": format!("BEGIN; INSERT INTO scratch.{child} VALUES (999)") }));
    run(&mut s, "query.run", json!({}));
    let e = s.execute("connection.close", json!({})).unwrap_err();
    assert_eq!(e.code(), "needsTransactionEnd", "the transaction's question first: {e}");
    assert!(e.data()["lost"].as_str().is_some_and(|l| l.contains("is still running. Disconnecting stops it")), "{}", e.data());
    let r = match s.execute("connection.close", json!({ "end": "commit" })) {
        Ok(Outcome::Started(close)) => s.wait(close, T),
        other => panic!("{other:?}"),
    };
    let e = r.unwrap_err();
    assert_eq!(e.data()["serverCode"], "23503", "{e} {}", e.data());
    assert_eq!(s.state().connections.len(), 1, "the connection stays open");
    assert!(s.state().transfers.iter().any(|t| t.job == export), "the export still runs");
    run(&mut s, "export.cancel", json!({ "job": export }));
    assert_eq!(s.wait(export, T).unwrap_err().code(), "cancelled");
    drop(hold);
}

/// Through the test sshd on `pgnew` and `mariadbnew`: a filtered tab and several tables.
#[test]
fn table_export_through_the_sshd_per_family() {
    let db = dbee_testkit::require_testdb!();
    for server in ["pgnew", "mariadbnew"] {
        let server = db.server(server).unwrap();
        let t = dbee_testkit::target(server);
        let (_scratch, table) = tab_table(&t);
        let home = dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
        let mut s = session_in(home);
        let config = via_ssh_to(server, &config_for(&t), SshAuth::Key { path: None });
        let id = save(&mut s, config, Some(db.password.clone()));
        open(&mut s, json!({ "id": id }));
        common::open_table(&mut s, "scratch", &table);
        run(&mut s, "table.setFilters", json!({ "filters": [{ "column": "grp", "op": "eq", "value": "1" }] }));
        let first = run(&mut s, "table.sort", json!({ "column": "name", "dir": "desc" }));
        let (want, _) = tab_pages_as_csv(&mut s, first);
        let folder = Folder::new();
        let path = folder.0.join("tab.csv");
        run(&mut s, "table.export", json!({ "path": path }));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), want, "{}", server.name);
        let done =
            run(&mut s, "schema.exportTables", json!({ "schema": "scratch", "tables": [table], "folder": folder.0.join("all"), "format": "jsonl" }));
        assert_eq!(done["rows"], json!(1000), "{}", server.name);
    }
}

/// Several tables with `force` over a file that was there: the first table's file replaces it;
/// the second table's file, which appeared while the export ran, is never replaced, and the
/// error says which file was written.
#[test]
fn a_file_made_during_the_export_is_never_replaced() {
    dbee_testkit::require_testdb!();
    let t = mysql80();
    let (_view_guard, view, key) = held_view(&t);
    let a = unique("export_a");
    let _a = scratch_table(&t, &a, "CREATE TABLE {t} (id INT PRIMARY KEY)");
    q(&t, &format!("INSERT INTO scratch.{a} VALUES (1), (2)"));
    let mut s = connected(&t);
    let folder = Folder::new();
    let first = folder.0.join(format!("scratch.{a}.csv"));
    std::fs::write(&first, "keep\n").unwrap();
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("schema.exportTables", json!({ "schema": "scratch", "tables": [a, view], "folder": folder.0, "force": true })));
    transfer_until(&mut s, "5,002 rows written", |t| t["rows"] == HELD_ROWS + 2);
    let late = folder.0.join(format!("scratch.{view}.csv"));
    std::fs::write(&late, "theirs\n").unwrap();
    drop(hold);
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "file", "{e}");
    assert_eq!(e.data()["written"], json!([{ "table": a, "path": first, "rows": 2 }]), "{}", e.data());
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "id\n1\n2\n", "replaced, as the export was told");
    assert_eq!(std::fs::read_to_string(&late).unwrap(), "theirs\n");
    let mut want = vec![format!("scratch.{a}.csv"), format!("scratch.{view}.csv")];
    want.sort();
    assert_eq!(folder.names(), want, "no part file left");
    until_statement_gone(&t, &view);
}

/// The dialog data of `command` with `params` and `dialog: true`.
fn dialog_data(s: &mut Session, command: &str, mut params: Json) -> Json {
    params["dialog"] = json!(true);
    s.take_ui_requests();
    run(s, command, params);
    match s.take_ui_requests().pop() {
        Some(dbee_engine::UiRequest::Dialog { data, .. }) => data,
        other => panic!("{command}: no dialog: {other:?}"),
    }
}

/// The folder every export dialog proposes is `folder`; `suggested` is the name proposed in it.
#[test]
fn every_export_dialog_names_its_folder_folder() {
    dbee_testkit::require_testdb!();
    common::for_sqlite(|t, s| {
        let schema = t.schema("shop");
        let table = dialog_data(s, "table.export", json!({ "schema": schema, "table": "customers" }));
        let tables = dialog_data(s, "schema.exportTables", json!({ "schema": schema }));
        run(s, "tab.newQuery", json!({ "text": "SELECT 1 AS one" }));
        run(s, "query.run", json!({}));
        let query = dialog_data(s, "query.export", json!({}));
        for data in [&table, &tables, &query] {
            assert!(data.get("folder").is_some() && data.get("suggestedFolder").is_none(), "{data}");
            assert!(data["suggested"].as_str().is_some_and(|n| !n.is_empty() && !n.contains('/')), "{data}");
        }
    });
}

/// The query export dialog sends the table name a SQL file's INSERTs would name.
#[test]
fn query_export_dialog_sends_sql_table() {
    dbee_testkit::require_testdb!();
    common::for_sqlite(|_, s| {
        run(s, "tab.newQuery", json!({ "text": "SELECT 1 AS one" }));
        run(s, "query.run", json!({}));
        let data = dialog_data(s, "query.export", json!({}));
        assert!(data["sqlTable"].as_str().is_some_and(|n| !n.is_empty()), "{data}");
        let n = data["sqlTable"].as_str().unwrap();
        assert!(data["suggested"].as_str().unwrap().starts_with(n), "{data}");
    });
}

/// The table export dialog says whose rows it exports: `tab` when they are a table tab's (its
/// filters and sort), absent when they are the whole table's.
#[test]
fn table_export_dialog_says_tab_or_table() {
    dbee_testkit::require_testdb!();
    common::for_sqlite(|t, s| {
        let schema = t.schema("shop");
        let whole = dialog_data(s, "table.export", json!({ "schema": schema, "table": "customers" }));
        assert!(whole.get("tab").is_none(), "{whole}");
        let opened = common::open_table(s, schema, "customers");
        let tab = opened["tab"].clone();
        let of_tab = dialog_data(s, "table.export", json!({}));
        assert_eq!(of_tab["tab"], tab, "{of_tab}");
    });
}

/// A table whose name is 300 bytes: its file's name is cut to the file system's 255 and the part
/// file beside it is short, so the export writes it; the single table's suggested name is cut
/// the same way.
#[test]
fn export_tables_writes_a_300_byte_table_name() {
    dbee_testkit::require_testdb!();
    common::for_sqlite(|t, s| {
        let prefix = unique("long");
        let table = format!("{prefix}{}", "x".repeat(300 - prefix.len()));
        let _t = scratch_table(t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let schema = t.schema("scratch");
        q(t, &format!("INSERT INTO {schema}.{table} VALUES (1)"));
        run(s, "schema.refresh", json!({}));
        let folder = Folder::new();
        let done = run(s, "schema.exportTables", json!({ "schema": schema, "tables": [table], "folder": folder.0, "format": "csv" }));
        assert_eq!(done["rows"], 1, "{done}");
        let names = folder.names();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].len() <= 255 && names[0].ends_with(".csv"), "{names:?}");
        let data = dialog_data(s, "table.export", json!({ "schema": schema, "table": table }));
        assert!(data["suggested"].as_str().is_some_and(|n| !n.is_empty() && n.len() <= 255), "{data}");
    });
}

/// A CR inside a value is written so that the stock `mysql` client, reading the file, keeps it
/// (it turns a raw CR LF into LF); the numbers of number columns are written as numbers.
#[test]
fn a_cr_inside_a_value_survives_the_mysql_client() {
    let db = dbee_testkit::require_testdb!();
    let client = dbee_testkit::require_tool!(dbee_testkit::on_path("mysql"), "mysql");
    let server = db.server("mysql80").unwrap();
    let t = mysql80();
    let table = unique("export_cr");
    let _t = scratch_table(&t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY, v TEXT, d DECIMAL(10,2), f DOUBLE)");
    let schema = t.schema("scratch");
    q(&t, &format!("INSERT INTO {schema}.{table} VALUES (1, CONCAT('line1', CHAR(13), CHAR(10), 'line2', CHAR(13)), 0.50, -2.25)"));
    let mut s = connected(&t);
    let folder = Folder::new();
    let path = folder.0.join("cr.sql");
    run(&mut s, "table.export", json!({ "schema": schema, "table": table, "path": path, "format": "sql" }));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains('\r'), "no raw CR: {text:?}");
    assert!(text.contains("(1, ") && text.contains(", 0.50, -2.25)"), "numbers as numbers: {text}");
    let before = q(&t, &format!("SELECT HEX(v), d, f FROM {schema}.{table}"));
    q(&t, &format!("DELETE FROM {schema}.{table}"));
    let loaded = std::process::Command::new(&client)
        .args(["--host=127.0.0.1", &format!("--port={}", server.port), "--user=root", &format!("--database={schema}")])
        .env("MYSQL_PWD", common::pw())
        .stdin(std::fs::File::open(&path).unwrap())
        .output()
        .unwrap();
    assert!(loaded.status.success(), "{}", String::from_utf8_lossy(&loaded.stderr));
    assert_eq!(q(&t, &format!("SELECT HEX(v), d, f FROM {schema}.{table}")), before, "the file loads back to the same value");
}

/// PostgreSQL inheritance: a table tab of a parent shows its children's rows too, and its export
/// (of the tab, or of the table by name) writes what the tab shows. Exported beside other tables,
/// a parent's file leaves a child's rows to the child's own file, so no row is written twice: a
/// child not exported stays in its parent's file. A partitioned table keeps every row.
#[test]
fn an_inheritance_childs_rows_are_written_once() {
    dbee_testkit::require_testdb!();
    for t in [common::pg14_target(), dbee_testkit::target(common::pgnew())] {
        let name = t.name();
        let schema = t.schema("scratch");
        let (parent, kid, grand, whole) = (unique("inh_parent"), unique("inh_kid"), unique("inh_grand"), unique("inh_whole"));
        let _drop = Scratch(&t, vec![format!("TABLE IF EXISTS {schema}.{parent} CASCADE"), format!("TABLE IF EXISTS {schema}.{whole} CASCADE")]);
        q(&t, &format!("CREATE TABLE {schema}.{parent} (id INT PRIMARY KEY)"));
        q(&t, &format!("CREATE TABLE {schema}.{kid} () INHERITS ({schema}.{parent})"));
        q(&t, &format!("CREATE TABLE {schema}.{grand} () INHERITS ({schema}.{kid})"));
        q(&t, &format!("CREATE TABLE {schema}.{whole} (id INT) PARTITION BY RANGE (id)"));
        q(&t, &format!("CREATE TABLE {schema}.{whole}_low PARTITION OF {schema}.{whole} FOR VALUES FROM (0) TO (10)"));
        q(&t, &format!("CREATE TABLE {schema}.{whole}_high PARTITION OF {schema}.{whole} FOR VALUES FROM (10) TO (100)"));
        q(&t, &format!("INSERT INTO {schema}.{parent} VALUES (1)"));
        q(&t, &format!("INSERT INTO {schema}.{kid} VALUES (2)"));
        q(&t, &format!("INSERT INTO {schema}.{grand} VALUES (3)"));
        q(&t, &format!("INSERT INTO {schema}.{whole} VALUES (4), (11)"));
        let mut s = connected(&t);
        let folder = Folder::new();
        // The tab, and the table by name: what the tab shows.
        let first = common::open_table(&mut s, schema, &parent);
        let (shown, rows) = tab_pages_as_csv(&mut s, first);
        assert_eq!((shown.as_str(), rows), ("id\n1\n2\n3\n", 3), "{name}: the tab shows the children's rows");
        let tab_file = folder.0.join("tab.csv");
        run(&mut s, "table.export", json!({ "path": tab_file }));
        assert_eq!(std::fs::read_to_string(&tab_file).unwrap(), shown, "{name}: the tab's export");
        let named = folder.0.join("named.csv");
        run(&mut s, "table.export", json!({ "schema": schema, "table": parent, "path": named }));
        assert_eq!(std::fs::read_to_string(&named).unwrap(), shown, "{name}: the table by name");
        // Several tables: each row in one file.
        let file = |dir: &Path, table: &str| std::fs::read_to_string(dir.join(format!("{schema}.{table}.csv"))).unwrap();
        let several = |s: &mut Session, dir: &str, tables: Json| {
            let dir = folder.0.join(dir);
            run(s, "schema.exportTables", json!({ "schema": schema, "tables": tables, "folder": dir, "format": "csv" }));
            dir
        };
        let dir = several(&mut s, "pk", json!([parent, kid]));
        assert_eq!((file(&dir, &parent), file(&dir, &kid)), ("id\n1\n".to_owned(), "id\n2\n3\n".to_owned()), "{name}: parent and child");
        let dir = several(&mut s, "pgw", json!([parent, grand, whole]));
        let got = (file(&dir, &parent), file(&dir, &grand), file(&dir, &whole));
        assert_eq!(
            got,
            ("id\n1\n2\n".to_owned(), "id\n3\n".to_owned(), "id\n4\n11\n".to_owned()),
            "{name}: parent and grandchild, and a partitioned table"
        );
    }
}
