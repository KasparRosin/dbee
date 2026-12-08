//! `query.export`: a query result to a file. A complete result is written from the rows
//! held, without the server; a cut one that only reads runs again in full on a connection of its
//! own, in a read-only transaction, with the tab's session settings copied; a statement that may
//! change data never runs twice, and then only the rows shown are written.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Scratch, T, TestSession, connected_to, q, run, scratch_table};
use dbee_engine::{EngineError, JobId, Json, Outcome, Session, UiRequest};
use dbee_testkit::{TestTarget, unique};
use serde_json::json;

/// A folder of the test's own under `target/`, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-export").join(unique("qexport"));
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }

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

fn kind(t: &TestTarget) -> dbee_config::DbKind {
    common::kind_of(t)
}

fn is_mysql_family(t: &TestTarget) -> bool {
    matches!(kind(t), dbee_config::DbKind::MySql | dbee_config::DbKind::MariaDb)
}

/// A new query tab with `text`, run: the run's result.
fn query(s: &mut Session, text: &str) -> Json {
    run(s, "tab.newQuery", json!({ "text": text }));
    run(s, "query.run", json!({}))
}

/// Runs `text` in the active query tab.
fn again(s: &mut Session, text: &str) -> Json {
    run(s, "query.setText", json!({ "text": text }));
    run(s, "query.run", json!({}))
}

/// The `queryExport` dialog's data for the active tab's result `result`.
fn dialog(s: &mut Session, result: usize) -> Json {
    s.take_ui_requests();
    run(s, "query.export", json!({ "dialog": true, "result": result }));
    match s.take_ui_requests().pop() {
        Some(UiRequest::Dialog { name: "queryExport", data }) => data,
        other => panic!("no queryExport dialog: {other:?}"),
    }
}

/// The lines of a CSV file without its header.
fn records(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path).unwrap().lines().skip(1).map(str::to_owned).collect()
}

/// `SELECT … FROM shop.big_rows WHERE id <= n` in `t`'s dialect: `n` rows, cut at 10,000 in a tab.
fn big(t: &TestTarget, columns: &str, n: u64) -> String {
    format!("SELECT {columns} FROM {}.big_rows WHERE id <= {n} ORDER BY id", t.schema("shop"))
}

fn started(r: Result<Outcome, EngineError>) -> JobId {
    match r {
        Ok(Outcome::Started(job)) => job,
        other => panic!("no job started: {other:?}"),
    }
}

/// On every engine: a cut result runs again and every row is written; `rows: "shown"` writes the
/// 10,000 held; a complete result is written from memory (its rows are gone from the server by
/// then).
#[test]
fn query_export_past_ten_thousand_rows() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let folder = Folder::new();
        let r = query(s, &big(t, "id, payload", 25_000));
        assert_eq!((&r["results"][0]["rows"], &r["results"][0]["complete"]), (&json!(10_000), &json!(false)), "{name}");
        let d = dialog(s, 0);
        assert_eq!((&d["complete"], &d["rerun"], &d["why"], &d["shown"]), (&json!(false), &json!(true), &Json::Null, &json!(10_000)), "{name}: {d}");
        assert_eq!(d["rowsSeen"], r["results"][0]["rowsSeen"], "{name}");
        let path = folder.0.join("all.csv");
        let done = run(s, "query.export", json!({ "path": path, "result": 0 }));
        assert_eq!((&done["rows"], &done["scope"]), (&json!(25_000), &json!("all")), "{name}: {done}");
        let ids: Vec<u64> = records(&path).iter().map(|l| l.split(',').next().unwrap().parse().unwrap()).collect();
        assert!(ids.iter().copied().eq(1..=25_000), "{name}: every row, in the statement's order");
        let path = folder.0.join("shown.csv");
        let done = run(s, "query.export", json!({ "path": path, "result": 0, "rows": "shown" }));
        assert_eq!((&done["rows"], &done["scope"]), (&json!(10_000), &json!("shown")), "{name}");
        assert_eq!(records(&path).len(), 10_000, "{name}");

        // A complete result: written from the rows held, not run again.
        let table = unique("qexport_held");
        let _scratch = scratch_table(t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY, name VARCHAR(20) NULL)");
        let scratch = t.schema("scratch");
        q(t, &format!("INSERT INTO {scratch}.{table} VALUES (1, 'a'), (2, NULL), (3, '')"));
        let r = again(s, &format!("SELECT id, name FROM {scratch}.{table} ORDER BY id"));
        assert_eq!(r["results"][0]["complete"], true, "{name}");
        q(t, &format!("DELETE FROM {scratch}.{table}"));
        let d = dialog(s, 0);
        assert_eq!((&d["complete"], &d["rerun"]), (&json!(true), &json!(false)), "{name}");
        let path = folder.0.join("held.csv");
        let done = run(s, "query.export", json!({ "path": path }));
        assert_eq!(done["rows"], 3, "{name}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "id,name\n1,a\n2,\n3,\"\"\n", "{name}: the rows held");
        assert_eq!(folder.names(), ["all.csv", "held.csv", "shown.csv"], "{name}: no part file left");
    });
}

/// A statement that changes data is never run twice: the dialog says it won't run again, an
/// export of all its rows is refused, and only the rows shown are written. On each engine a
/// statement that writes and returns more than 10,000 rows; MySQL, which has no RETURNING, locks
/// rows instead.
#[test]
fn query_export_of_a_writing_statement_offers_shown_rows_only() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let table = unique("qexport_w");
        let _scratch = scratch_table(t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let scratch = t.schema("scratch");
        let shop = t.schema("shop");
        let (sql, code) = match kind(t) {
            dbee_config::DbKind::MySql if !t.name().starts_with("mariadb") => {
                (format!("SELECT id FROM {shop}.big_rows WHERE id <= 10001 FOR UPDATE"), "locksRows")
            }
            _ => (format!("INSERT INTO {scratch}.{table} SELECT id FROM {shop}.big_rows WHERE id <= 10001 RETURNING id"), "changesData"),
        };
        let r = query(s, &sql);
        assert_eq!(r["results"][0]["complete"], false, "{name}: {r}");
        let count = || q(t, &format!("SELECT count(*) FROM {scratch}.{table}"));
        let before = count();
        let d = dialog(s, 0);
        assert_eq!((&d["rerun"], &d["why"]["code"]), (&json!(false), &json!(code)), "{name}: {d}");
        assert!(d["why"]["message"].as_str().unwrap().contains("10,000 rows shown"), "{name}: {d}");
        let folder = Folder::new();
        let e = s.execute("query.export", json!({ "path": folder.0.join("all.csv") })).unwrap_err();
        assert_eq!(e.code(), "disabled", "{name}: {e}");
        let done = run(s, "query.export", json!({ "path": folder.0.join("shown.csv"), "rows": "shown" }));
        assert_eq!((&done["rows"], &done["scope"]), (&json!(10_000), &json!("shown")), "{name}");
        assert_eq!(count(), before, "{name}: not run again");
    });
}

/// What words cannot tell, the read-only transaction refuses: a function that writes, called by
/// a statement that reads, is not run again with its writes (Postgres, MySQL, MariaDB; SQLite has
/// no function a statement can write through).
/// A statement that writes through a function: words cannot tell, so the dialog offers a re-run,
/// which the server's read-only transaction refuses. The export says so in the user's terms: the
/// statement tried to write, it was not run again, nothing was written; the rows shown can still be
/// exported. Never that the connection is read-only, which it is not.
#[test]
fn a_rerun_refused_by_the_read_only_transaction_says_so() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if kind(t) == dbee_config::DbKind::Sqlite {
            return;
        }
        let name = t.name();
        let (table, function) = (unique("qexport_t"), unique("qexport_f"));
        let _scratch = scratch_table(t, &table, "CREATE TABLE {t} (id INT NULL)");
        let _function = Scratch(t, vec![format!("FUNCTION IF EXISTS scratch.{function}")]);
        if kind(t) == dbee_config::DbKind::Postgres {
            q(
                t,
                &format!(
                    "CREATE FUNCTION scratch.{function}(n int) RETURNS int LANGUAGE sql AS $$ INSERT INTO scratch.{table} VALUES (n) RETURNING n $$"
                ),
            );
        } else {
            // DETERMINISTIC only so that a server with binary logging takes it; through dbee's own
            // splitter, which keeps the body's `;` inside it where the client would split.
            query(
                s,
                &format!(
                    "CREATE FUNCTION scratch.{function}(n INT) RETURNS INT DETERMINISTIC MODIFIES SQL DATA BEGIN INSERT INTO scratch.{table} VALUES (n); RETURN n; END"
                ),
            );
        }
        let r = query(s, &format!("SELECT scratch.{function}(id) AS n FROM shop.big_rows WHERE id <= 10001"));
        assert_eq!(r["results"][0]["complete"], false, "{name}: {r}");
        let count = || q(t, &format!("SELECT count(*) FROM scratch.{table}"));
        let before = count();
        assert_eq!(before, "10001", "{name}: the tab's own run wrote");
        let d = dialog(s, 0);
        assert_eq!(d["rerun"], true, "{name}: words cannot tell: {d}");
        let folder = Folder::new();
        let e = common::run_err(s, "query.export", json!({ "path": folder.0.join("f.csv") }));
        assert_eq!(e.code(), "rerunWrites", "{name}: {e} {}", e.data());
        assert_eq!(e.data()["shown"], 10_000, "{name}: {}", e.data());
        assert_eq!(e.data()["rerun"], true, "{name}: the failure came from the re-run: {}", e.data());
        let said = e.to_string();
        assert!(said.contains("tried to write") && said.contains("not run it again") && said.contains("Nothing was written"), "{name}: {said}");
        assert!(!said.contains("read-only"), "{name}: {said}");
        assert_eq!(count(), before, "{name}: nothing written by the second run");
        assert_eq!(folder.names(), Vec::<String>::new(), "{name}: no file");
        // The rows shown are still there to export.
        let done = run(s, "query.export", json!({ "path": folder.0.join("shown.csv"), "rows": "shown" }));
        assert_eq!(done["rows"], 10_000, "{name}: {done}");
        assert_eq!(count(), before, "{name}");
    });
}

/// The re-run sees the tab's session: a time zone set in the tab (Postgres and MySQL family).
#[test]
fn rerun_copies_session_settings_pg_and_mysql() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let (set, select) = match kind(t) {
            dbee_config::DbKind::Postgres => ("SET TIME ZONE 'Asia/Kathmandu'", "id, to_char(TIMESTAMPTZ '2025-01-01 00:00:00+00', 'HH24:MI') AS at"),
            dbee_config::DbKind::Sqlite => return,
            _ => ("SET time_zone = '+05:45'", "id, CAST(CONVERT_TZ('2025-01-01 00:00:00', '+00:00', @@session.time_zone) AS CHAR) AS at"),
        };
        let name = t.name();
        query(s, set);
        let r = again(s, &big(t, select, 10_001));
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let folder = Folder::new();
        let path = folder.0.join("tz.csv");
        let done = run(s, "query.export", json!({ "path": path }));
        assert_eq!(done["rows"], 10_001, "{name}");
        let last = records(&path).pop().unwrap();
        assert!(last.contains("05:45"), "{name}: the tab's time zone: {last}; {done}");
    });
}

/// Postgres: settings set with `set_config` and list settings such as `search_path` are seen by
/// the re-run.
#[test]
fn pg_rerun_copies_set_config_settings() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if kind(t) != dbee_config::DbKind::Postgres {
            return;
        }
        let name = t.name();
        query(s, "SELECT set_config('search_path', 'scratch, \"$user\", public', false), set_config('application_name', 'dbee test tab', false)");
        let r = again(
            s,
            "SELECT n, current_setting('search_path') AS sp, current_setting('application_name') AS app FROM generate_series(1, 10001) AS n",
        );
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let d = dialog(s, 0);
        assert_eq!(d["differs"], json!([]), "{name}: settings are copied, not listed: {d}");
        let folder = Folder::new();
        let path = folder.0.join("sp.csv");
        run(s, "query.export", json!({ "path": path }));
        let last = records(&path).pop().unwrap();
        assert_eq!(last, "10001,\"scratch, \"\"$user\"\", public\",dbee test tab", "{name}");
    });
}

/// MySQL and MariaDB: the user variables the statement reads, the session variables that differ
/// from the global ones, and the tab's database.
#[test]
fn mysql_rerun_copies_user_variables_and_variables_by_thread() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        query(s, "SET @since = 4000");
        again(s, "SET SESSION div_precision_increment = 7");
        let r = again(s, "SELECT id, @since AS since, 1/3 AS third FROM shop.big_rows WHERE id > @since AND id <= 24000 ORDER BY id");
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let d = dialog(s, 0);
        assert_eq!(d["rerun"], true, "{name}: {d}");
        let folder = Folder::new();
        let path = folder.0.join("vars.csv");
        let done = run(s, "query.export", json!({ "path": path }));
        assert_eq!(done["rows"], 20_000, "{name}: {done}");
        let first = records(&path).swap_remove(0);
        assert_eq!(first, "4001,4000,0.3333333", "{name}: {done}");
    });
}

/// MySQL and MariaDB: the re-run runs in the tab's database (`USE` in the tab).
#[test]
fn query_export_on_mysql_uses_the_tabs_database() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        query(s, "USE scratch");
        let r = again(s, "SELECT id, DATABASE() AS db FROM shop.big_rows WHERE id <= 10001");
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let d = dialog(s, 0);
        assert_eq!((&d["rerun"], &d["database"]["database"]), (&json!(true), &json!("scratch")), "{name}: {d}");
        let folder = Folder::new();
        let path = folder.0.join("db.csv");
        run(s, "query.export", json!({ "path": path }));
        assert_eq!(records(&path).pop().unwrap(), "10001,scratch", "{name}");
    });
}

/// What a fresh session cannot have is named before the export: the tab's open transaction and
/// a temporary table the statement reads. Each item is `{code, message}`, with `object` when it
/// names one.
#[test]
fn differs_names_open_transaction_and_temp_tables() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let tmp = unique("tmp_totals");
        let begin = if kind(t) == dbee_config::DbKind::Postgres || kind(t) == dbee_config::DbKind::Sqlite { "BEGIN" } else { "START TRANSACTION" };
        if is_mysql_family(t) {
            // A temporary table lives in a database.
            query(s, "USE scratch");
            again(s, begin);
        } else {
            query(s, begin);
        }
        again(s, &format!("CREATE TEMPORARY TABLE {tmp} (n INT)"));
        let r = again(s, &format!("SELECT b.id FROM {}.big_rows b WHERE b.id <= 10001 AND NOT EXISTS (SELECT 1 FROM {tmp})", t.schema("shop")));
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let d = dialog(s, 0);
        assert_eq!((&d["rerun"], &d["transactionOpen"]), (&json!(true), &json!(true)), "{name}: {d}");
        let codes: Vec<&str> = d["differs"].as_array().unwrap().iter().map(|i| i["code"].as_str().unwrap()).collect();
        assert!(codes.contains(&"openTransaction") && codes.contains(&"temporaryTable"), "{name}: {d}");
        let temp = d["differs"].as_array().unwrap().iter().find(|i| i["code"] == "temporaryTable").unwrap();
        assert_eq!(temp["object"], json!(tmp), "{name}");
        run(s, "query.rollback", json!({}));
    });
}

#[test]
fn differs_items_are_code_and_message() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let begin = if is_mysql_family(t) { "START TRANSACTION" } else { "BEGIN" };
        query(s, begin);
        again(s, &big(t, "id", 10_001));
        let d = dialog(s, 0);
        let items = d["differs"].as_array().unwrap();
        assert!(!items.is_empty(), "{name}: {d}");
        for item in items {
            let mut keys: Vec<&str> = item.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert!(keys == ["code", "message"] || keys == ["code", "message", "object"], "{name}: {item}");
            assert!(item["message"].as_str().is_some_and(|m| !m.is_empty()), "{name}: {item}");
        }
        // MariaDB's session variables cannot be read by thread: the dialog says so beforehand.
        if t.name().starts_with("mariadb") {
            assert!(items.iter().any(|i| i["code"] == "sessionSettingsUnknown"), "{name}: {d}");
        }
        run(s, "query.rollback", json!({}));
    });
}

/// SQLite: a new connection lacks what a statement set on the tab's session (a PRAGMA such as
/// `case_sensitive_like`, which cannot be read back), and dbee copies none of it. A result made
/// after such a statement says some settings are unknown; one on a session that only read says
/// nothing.
#[test]
fn a_moved_sqlite_session_says_its_settings_are_unknown() {
    common::for_sqlite(|t, s| {
        query(s, &big(t, "id", 10_001));
        assert_eq!(dialog(s, 0)["differs"], json!([]));
        again(s, "PRAGMA case_sensitive_like = ON");
        again(s, &big(t, "id", 10_001));
        let d = dialog(s, 0);
        assert_eq!(d["rerun"], json!(true), "{d}");
        let codes: Vec<&str> = d["differs"].as_array().unwrap().iter().map(|i| i["code"].as_str().unwrap()).collect();
        assert_eq!(codes, ["sessionSettingsUnknown"], "{d}");
    });
}

/// While the tab's query connection runs another tab's statement, the settings cannot be read:
/// the result is not run again, and only the rows shown can be written.
#[test]
fn busy_query_connection_disables_rows_all() {
    let db = dbee_testkit::require_testdb!();
    let t = dbee_testkit::target(db.server("pgnew").unwrap());
    let mut s = connected_to(&t);
    query(&mut s, "SELECT n FROM generate_series(1, 10001) AS n");
    let cut = s.inspect()["query"]["tab"].clone();
    run(&mut s, "tab.newQuery", json!({ "text": "SELECT pg_sleep(30)" }));
    let job = started(s.execute("query.run", json!({})));
    common::until_running(&t, "pg_sleep(30)");
    // The running tab's own export waits for its query, as the menu does.
    let early = Folder::new();
    let e = s.execute("query.export", json!({ "path": early.0.join("r.csv") })).unwrap_err();
    assert_eq!(e.code(), "disabled", "{e}");
    assert!(e.to_string().contains("Wait for the query to finish."), "{e}");
    run(&mut s, "tab.activate", json!({ "tab": cut }));
    s.take_ui_requests();
    run(&mut s, "query.export", json!({ "dialog": true, "tab": cut }));
    let Some(UiRequest::Dialog { data: d, .. }) = s.take_ui_requests().pop() else { panic!("no dialog") };
    assert_eq!((&d["rerun"], &d["why"]["code"]), (&json!(false), &json!("settingsUnreadable")), "{d}");
    let folder = Folder::new();
    let e = s.execute("query.export", json!({ "tab": cut, "path": folder.0.join("a.csv") })).unwrap_err();
    assert_eq!(e.code(), "disabled", "{e}");
    let done = run(&mut s, "query.export", json!({ "tab": cut, "path": folder.0.join("s.csv"), "rows": "shown" }));
    assert_eq!(done["rows"], 10_000);
    // The sleeping tab, active again, is cancelled.
    let sleeping = s.inspect()["tabs"].as_array().unwrap().last().unwrap()["id"].clone();
    run(&mut s, "tab.activate", json!({ "tab": sleeping }));
    let _ = s.execute("query.cancel", json!({}));
    let _ = s.wait(job, T);
}

/// The footer draws a re-run's `object` as given: a statement cut to its first words ends with
/// `…`. A cancel leaves no file. On `mysql80`, whose held view keeps the re-run running.
#[test]
fn query_export_object_ends_a_cut_statement_with_an_ellipsis() {
    let db = dbee_testkit::require_testdb!();
    let t = dbee_testkit::target(db.server("mysql80").unwrap());
    let (view, key) = (unique("qexport_v"), unique("qexport_lock"));
    let _view = Scratch(&t, vec![format!("VIEW IF EXISTS scratch.{view}")]);
    q(
        &t,
        &format!(
            "CREATE ALGORITHM = MERGE VIEW scratch.{view} AS SELECT id, REPEAT('.', 100) AS pad FROM shop.big_rows \
             WHERE id <= 12001 AND (id < 12001 OR GET_LOCK(CONCAT('{key}', LEFT(id, 0)), 60) + RELEASE_LOCK(CONCAT('{key}', LEFT(id, 0))) >= 0)"
        ),
    );
    let mut s: TestSession = connected_to(&t);
    let statement = format!("SELECT   id,\n  pad, 'a long statement whose first words are all the footer can show' AS note FROM scratch.{view}");
    let r = query(&mut s, &statement);
    assert_eq!(r["results"][0]["complete"], false);
    let folder = Folder::new();
    let path = folder.0.join("held.csv");
    let hold = t.hold_lock(&key).unwrap();
    let job = started(s.execute("query.export", json!({ "path": path })));
    let deadline = Instant::now() + T;
    let running = loop {
        s.pump();
        let r = s.inspect()["transfers"][0].clone();
        if r["rows"].as_u64().is_some_and(|n| n >= 10_000) {
            break r;
        }
        assert!(Instant::now() < deadline, "never held: {r}");
        std::thread::sleep(Duration::from_millis(10));
    };
    let object = running["object"].as_str().unwrap();
    assert!(object.ends_with('…') && object.starts_with("SELECT id, pad, 'a long"), "{object}");
    assert!(!object.contains('\n') && object.chars().count() <= 61, "{object}");
    assert_eq!(running["total"], r["results"][0]["rowsSeen"]);
    run(&mut s, "export.cancel", json!({}));
    assert_eq!(s.wait(job, T).unwrap_err().code(), "cancelled");
    assert_eq!(folder.names(), Vec::<String>::new(), "no file and no part file");
    drop(hold);
}

/// A type any role may create, named to end the cast and the `INSERT` around it: the SQL file
/// still holds the `INSERT` statements and nothing else.
#[test]
fn a_hostile_type_name_cannot_end_the_insert() {
    dbee_testkit::require_testdb!();
    let t = common::pg14_target();
    let table = unique("hostile_type");
    let ty = format!("int4));DROP TABLE {table};--");
    let _scratch = common::Scratch(&t, vec![format!("TABLE IF EXISTS scratch.{table}"), format!("TYPE IF EXISTS scratch.\"{ty}\"")]);
    q(
        &t,
        &format!(
            "CREATE TYPE scratch.\"{ty}\" AS ENUM ('a'); CREATE TABLE scratch.{table} (id int, v scratch.\"{ty}\"); INSERT INTO scratch.{table} VALUES (1, 'a'), (2, 'a')"
        ),
    );
    let mut s: TestSession = connected_to(&t);
    let r = query(&mut s, &format!("SELECT * FROM scratch.{table} ORDER BY id"));
    assert_eq!(r["results"][0]["complete"], true, "{r}");
    let folder = Folder::new();
    let path = folder.0.join("rows.sql");
    run(&mut s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "copy" }));
    let text = std::fs::read_to_string(&path).unwrap();
    let statements = dbee_sql::lexer::statements(dbee_sql::Dialect::Postgres, &text);
    assert_eq!(statements.len(), 2, "{text}");
    assert!(statements.iter().skip(1).all(|r| text[r.clone()].starts_with("INSERT INTO \"copy\"")), "{text}");
    let head = "-- dbee rows export (PostgreSQL)\nSET client_encoding = 'UTF8';\nINSERT INTO ";
    assert!(text.starts_with(head) && text.ends_with(";\n-- dbee rows export complete\n"), "{text}");
    assert!(!text.contains("DROP TABLE") || text.contains(&format!("\"{}\"", ty.replace('"', "\"\""))), "{text}");
}

/// The tab's session reads text as SJIS and holds a setting whose value, read that way, would end
/// dbee's quoting: the re-run does not run, and the table keeps its rows.
#[test]
fn an_encoding_trick_in_the_tab_writes_nothing() {
    dbee_testkit::require_testdb!();
    let t = common::pg14_target();
    let table = unique("enc_trick");
    let _scratch = scratch_table(&t, &table, "CREATE TABLE {t} (id int)");
    q(&t, &format!("INSERT INTO scratch.{table} VALUES (1), (2), (3)"));
    let mut s: TestSession = connected_to(&t);
    // `ﾑ―', false); DELETE FROM scratch.<table>; --` in SJIS.
    let mut bytes = vec![0xd1u8, 0x81, 0x5c];
    bytes.extend_from_slice(format!("', false); DELETE FROM scratch.{table}; --").as_bytes());
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    query(&mut s, &format!("SELECT set_config('zz.x', convert_from('\\x{hex}'::bytea, 'SJIS'), false)"));
    let _ = s.run_blocking("query.setText", json!({ "text": "SET client_encoding = 'SJIS'" }), T);
    let _ = s.run_blocking("query.run", json!({}), T);
    let r = again(&mut s, "SELECT n FROM generate_series(1, 10001) AS n");
    assert_eq!(r["results"][0]["complete"], false, "{r}");
    let folder = Folder::new();
    let _ = s.run_blocking("query.export", json!({ "path": folder.0.join("n.csv") }), T);
    assert_eq!(q(&t, &format!("SELECT count(*) FROM scratch.{table}")), "3", "the table keeps its rows");
}

/// A re-run that fails (here: the tab's session reads text as SJIS, which the re-run refuses to
/// copy) leaves the tab's open transaction as it was: its uncommitted row is committed after.
#[test]
fn a_failed_export_leaves_the_tabs_transaction_open() {
    dbee_testkit::require_testdb!();
    let t = common::pg14_target();
    let table = unique("tx_kept");
    let _scratch = scratch_table(&t, &table, "CREATE TABLE {t} (id int)");
    let mut s: TestSession = connected_to(&t);
    query(&mut s, "BEGIN");
    again(&mut s, &format!("INSERT INTO scratch.{table} VALUES (1)"));
    let _ = s.run_blocking("query.setText", json!({ "text": "SET client_encoding = 'SJIS'" }), T);
    let _ = s.run_blocking("query.run", json!({}), T);
    let r = again(&mut s, "SELECT n FROM generate_series(1, 10001) AS n");
    assert_eq!(r["results"][0]["complete"], false, "{r}");
    let folder = Folder::new();
    let e = s.run_blocking("query.export", json!({ "path": folder.0.join("n.csv") }), T).unwrap_err();
    assert!(e.to_string().contains("SJIS"), "{e}");
    assert_eq!(q(&t, &format!("SELECT count(*) FROM scratch.{table}")), "0", "not committed yet");
    again(&mut s, "SET client_encoding = 'UTF8'");
    again(&mut s, "COMMIT");
    assert_eq!(q(&t, &format!("SELECT count(*) FROM scratch.{table}")), "1", "the tab's transaction was still open");
}

/// A tab whose session reads as another role than its login (`SET SESSION AUTHORIZATION`,
/// `SET ROLE`) does not run a cut result again: a connection of its own would read as the login,
/// past what the role may see. The export fails as a re-run's, names the role and leaves no
/// file; the rows shown can still be written.
#[test]
fn a_tab_reading_as_another_role_is_not_run_again() {
    dbee_testkit::require_testdb!();
    let t = common::pg14_target();
    let role = unique("rerun_role");
    let _role = Scratch(&t, vec![format!("ROLE IF EXISTS \"{role}\"")]);
    q(&t, &format!("CREATE ROLE \"{role}\""));
    let mut s: TestSession = connected_to(&t);
    for (set, reset) in
        [(format!("SET SESSION AUTHORIZATION \"{role}\""), "RESET SESSION AUTHORIZATION"), (format!("SET ROLE \"{role}\""), "RESET ROLE")]
    {
        query(&mut s, &set);
        let r = again(&mut s, "SELECT n, current_user AS who FROM generate_series(1, 10001) AS n");
        assert_eq!(r["results"][0]["complete"], false, "{set}: {r}");
        let folder = Folder::new();
        let path = folder.0.join("n.csv");
        let e = s.run_blocking("query.export", json!({ "path": path }), T).unwrap_err();
        assert_eq!(e.data()["rerun"], true, "{set}: {e} [{}] {}", e.code(), e.data());
        assert!(e.to_string().contains(&role), "{set}: {e}");
        assert!(folder.names().is_empty(), "{set}: {:?}", folder.names());
        run(&mut s, "query.export", json!({ "path": path, "rows": "shown" }));
        let shown = records(&path);
        assert!(!shown.is_empty() && shown.iter().all(|r| r.ends_with(&format!(",{role}"))), "{set}: {:?}", shown.first());
        again(&mut s, reset);
    }
}

/// The re-run copies no setting of how text is read or sent, nor one that would end its
/// transaction: Postgres `backslash_quote` and `idle_in_transaction_session_timeout`.
///
/// Postgres only. On MySQL a copied `character_set_*` or `collation_*` cannot be seen on the test
/// servers: they run with `performance_schema` off, so the re-run copies only its fixed list
/// (`time_zone`, `sql_mode` and four limits), which holds no encoding setting whatever the guard
/// does; a re-run that copied them is not caught here (a mutation that copies them passed).
#[test]
fn the_rerun_never_copies_encoding_settings() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if kind(t) != dbee_config::DbKind::Postgres {
            return;
        }
        let name = t.name();
        query(s, "SET backslash_quote = 'on'");
        again(s, "SET idle_in_transaction_session_timeout = '1h'");
        let r = again(
            s,
            "SELECT n, current_setting('backslash_quote') AS bq, current_setting('idle_in_transaction_session_timeout') AS idle \
             FROM generate_series(1, 10001) AS n",
        );
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let folder = Folder::new();
        let path = folder.0.join("enc.csv");
        let done = run(s, "query.export", json!({ "path": path }));
        let last = records(&path).pop().unwrap();
        for copied in ["on", "1h"] {
            assert!(!last.split(',').any(|v| v == copied), "{name}: {copied} copied: {last}; {done}");
        }
    });
}

/// The editor's text changes after a cut result: the re-run runs the statement that made the
/// rows, not the text now at its place.
#[test]
fn a_rerun_runs_the_statement_that_made_the_result() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let r = query(s, &big(t, "id", 10_001));
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        run(s, "query.setText", json!({ "text": big(t, "id", 10_009) }));
        let d = dialog(s, 0);
        assert_eq!(d["statement"], json!(big(t, "id", 10_001)), "{name}: {d}");
        let folder = Folder::new();
        let path = folder.0.join("ran.csv");
        let done = run(s, "query.export", json!({ "path": path }));
        assert_eq!(done["rows"], 10_001, "{name}: {done}");
        assert_eq!(records(&path).pop().unwrap(), "10001", "{name}");
    });
}

/// MySQL and MariaDB: the query session is shared by the connection's tabs; a re-run of one tab's
/// result runs in that tab's database, whichever database another tab moved the session to.
#[test]
fn query_export_on_mysql_uses_its_own_tabs_database() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        query(s, "USE scratch");
        let r = again(s, "SELECT id, DATABASE() AS db FROM shop.big_rows WHERE id <= 10001");
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let tab_a = s.inspect()["query"]["tab"].clone();
        query(s, "USE shop");
        again(s, "SELECT 1");
        let folder = Folder::new();
        let path = folder.0.join("db.csv");
        run(s, "query.export", json!({ "tab": tab_a, "path": path }));
        assert_eq!(records(&path).pop().unwrap(), "10001,scratch", "{name}");
    });
}

/// The dialog's `why` and each `differs` item are the engine's words: a code, a sentence and the
/// object they are about.
#[test]
fn query_export_why_and_differs_are_words() {
    dbee_testkit::require_testdb!();
    common::for_sqlite(|t, s| {
        let tmp = unique("tmp_words");
        query(s, &format!("CREATE TEMPORARY TABLE {tmp} (n INT)"));
        let r = again(s, &format!("SELECT b.id FROM {}.big_rows b WHERE b.id <= 10001 AND NOT EXISTS (SELECT 1 FROM {tmp})", t.schema("shop")));
        assert_eq!(r["results"][0]["complete"], false);
        let d = dialog(s, 0);
        let differs: Vec<dbee_engine::transfers::Words> = serde_json::from_value(d["differs"].clone()).unwrap();
        let temp = differs.iter().find(|w| w.code == "temporaryTable").unwrap();
        assert_eq!(temp.object.as_deref(), Some(tmp.as_str()), "{d}");
        assert!(!temp.message.is_empty());
        let why: Option<dbee_engine::transfers::Words> = serde_json::from_value(d["why"].clone()).unwrap();
        assert_eq!(why, None, "{d}");
    });
}

/// A name the result has twice: in JSON, JSON Lines and SQL each column gets a name of its own
/// (`a_3` here, as `a_2` is taken), with the warning `columnRenamed`; CSV keeps its header.
#[test]
fn repeated_column_names_are_renamed_in_json_jsonl_and_sql() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let r = query(s, "SELECT 1 AS a, 2 AS a, 3 AS a_2");
        assert_eq!(r["results"][0]["complete"], true, "{name}: {r}");
        let folder = Folder::new();
        for format in ["json", "jsonl", "sql", "csv"] {
            let path = folder.0.join(format!("r.{format}"));
            let done = run(s, "query.export", json!({ "path": path, "format": format }));
            let text = std::fs::read_to_string(&path).unwrap();
            if format == "csv" {
                assert_eq!(text.lines().next(), Some("a,a,a_2"), "{name}");
                assert_eq!(done["warnings"], json!([]), "{name}: {done}");
                continue;
            }
            // MySQL's SQL file may also say its zone cannot be named (`zoneNotNamed`).
            let renamed = done["warnings"].as_array().unwrap().iter().find(|w| w["code"] == "columnRenamed").cloned().unwrap_or_default();
            assert_eq!(renamed["object"], "a_3", "{name} {format}: {done}");
            // Each key once, in the result's order, with its own value (a number, or on SQLite,
            // where an expression has no declared type, its text).
            let pairs = |row: &Json| -> Vec<(String, String)> {
                row.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_owned))).collect()
            };
            let want: Vec<(String, String)> =
                [("a", "1"), ("a_3", "2"), ("a_2", "3")].iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
            match format {
                "json" => {
                    let v: Json = serde_json::from_str(&text).unwrap();
                    assert_eq!(pairs(&v[0]), want, "{name}: {text}");
                }
                "jsonl" => {
                    let v: Json = serde_json::from_str(text.trim()).unwrap();
                    assert_eq!(pairs(&v), want, "{name}: {text}");
                }
                _ => assert!(text.contains("a_3") && text.contains("a_2"), "{name}: {text}"),
            }
        }
    });
}

/// The query session is shared by a connection's tabs. Once a statement that may change what a
/// result read has run on it since (another tab's `SET`, a `set_config`), the result is not run
/// again: the dialog says why, an export of all its rows is refused, the rows shown export.
#[test]
fn a_session_changed_since_the_result_means_no_rerun() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let (select, changes): (&str, &[&str]) = match kind(t) {
            dbee_config::DbKind::Postgres => (
                "SELECT n, current_setting('application_name') AS app FROM generate_series(1, 10001) AS n",
                &["SET application_name = 'changed'", "SELECT set_config('application_name', 'changed', false)"],
            ),
            dbee_config::DbKind::Sqlite => return,
            _ => (
                "SELECT id, @@session.div_precision_increment AS dpi FROM shop.big_rows WHERE id <= 10001 ORDER BY id",
                &["SET SESSION div_precision_increment = 9"],
            ),
        };
        let name = t.name();
        for change in changes {
            let r = query(s, select);
            assert_eq!(r["results"][0]["complete"], false, "{name}");
            let tab_a = s.inspect()["query"]["tab"].clone();
            assert_eq!(dialog(s, 0)["rerun"], true, "{name}");
            query(s, change);
            run(s, "tab.activate", json!({ "tab": tab_a }));
            let folder = Folder::new();
            let path = folder.0.join("all.csv");
            let d = dialog(s, 0);
            assert_eq!((&d["rerun"], &d["why"]["code"]), (&json!(false), &json!("sessionChanged")), "{name} {change}: {d}");
            let e = match s.run_blocking("query.export", json!({ "tab": tab_a, "path": path }), common::T) {
                Ok(done) => panic!("{name} {change}: run again: {done}, its last row {:?}", records(&path).pop()),
                Err(e) => e,
            };
            assert_eq!(e.code(), "disabled", "{name} {change}: {e}");
            let done = run(s, "query.export", json!({ "tab": tab_a, "path": folder.0.join("shown.csv"), "rows": "shown" }));
            assert_eq!((&done["rows"], &done["scope"]), (&json!(10_000), &json!("shown")), "{name}");
        }
    });
}

/// MySQL and MariaDB: `SELECT …; USE other;` in one run. The first result ran in the tab's
/// database, which its re-run uses, not the one the run ended in.
#[test]
fn a_rerun_runs_in_the_database_its_statement_ran_in() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        query(s, "USE shop");
        let r = again(s, "SELECT id, DATABASE() AS db FROM shop.big_rows WHERE id <= 10001; USE scratch");
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let d = dialog(s, 0);
        assert_eq!((&d["rerun"], &d["database"]["database"]), (&json!(true), &json!("shop")), "{name}: {d}");
        let folder = Folder::new();
        let path = folder.0.join("db.csv");
        run(s, "query.export", json!({ "result": 0, "path": path }));
        assert_eq!(records(&path).pop().unwrap(), "10001,shop", "{name}");
    });
}

/// MySQL and MariaDB: a statement that assigns a user variable (`@n := @n + 1`, the row-number
/// idiom) is not run again: a second run would start from the value the first left.
#[test]
fn a_statement_assigning_a_user_variable_is_not_run_again() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        query(s, "SET @n := 0");
        let r = again(s, "SELECT @n := @n + 1 AS rn, id FROM shop.big_rows WHERE id <= 10001 ORDER BY id");
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let d = dialog(s, 0);
        assert_eq!((&d["rerun"], &d["why"]["code"]), (&json!(false), &json!("changesSession")), "{name}: {d}");
        let folder = Folder::new();
        let e = s.execute("query.export", json!({ "path": folder.0.join("all.csv") })).unwrap_err();
        assert_eq!(e.code(), "disabled", "{name}: {e}");
        let done = run(s, "query.export", json!({ "path": folder.0.join("shown.csv"), "rows": "shown" }));
        assert_eq!(done["rows"], 10_000, "{name}");
        assert_eq!(records(&folder.0.join("shown.csv"))[0], "1,1", "{name}");
    });
}

/// A temporary table that hides a permanent one of the same name: a connection of its own would
/// read the permanent table. The re-run is refused (`rerunTemporaryTable`), no file is left, and
/// the rows shown can still be exported. On every engine.
#[test]
fn a_temporary_table_hiding_a_permanent_one_is_not_read_again() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let table = unique("qexport_hide");
        let _scratch = scratch_table(t, &table, "CREATE TABLE {t} (id INT PRIMARY KEY)");
        let scratch = t.schema("scratch");
        q(t, &format!("INSERT INTO {scratch}.{table} SELECT id FROM {}.big_rows WHERE id <= 20000", t.schema("shop")));
        match kind(t) {
            dbee_config::DbKind::Postgres => {
                query(s, "SET search_path = scratch, public");
                again(s, &format!("CREATE TEMPORARY TABLE {table} AS SELECT id FROM scratch.{table} WHERE id <= 10001"));
            }
            dbee_config::DbKind::Sqlite => {
                query(s, &format!("CREATE TEMPORARY TABLE {table} AS SELECT id FROM {scratch}.{table} WHERE id <= 10001"));
            }
            _ => {
                query(s, "USE scratch");
                again(s, &format!("CREATE TEMPORARY TABLE {table} AS SELECT id FROM scratch.{table} WHERE id <= 10001"));
            }
        }
        let r = again(s, &format!("SELECT id FROM {table} ORDER BY id"));
        assert_eq!((&r["results"][0]["complete"], &r["results"][0]["rows"]), (&json!(false), &json!(10_000)), "{name}: {r}");
        let folder = Folder::new();
        let path = folder.0.join("all.csv");
        let e = match s.run_blocking("query.export", json!({ "path": path }), common::T) {
            Ok(done) => panic!("{name}: run again: {done}, the file holds {} rows", records(&path).len()),
            Err(e) => e,
        };
        assert_eq!(e.code(), "rerunTemporaryTable", "{name}: {e}");
        assert_eq!((&e.data()["shown"], &e.data()["table"]), (&json!(10_000), &json!(table)), "{name}: {}", e.data());
        assert_eq!(e.data()["rerun"], true, "{name}: the failure came from the re-run: {}", e.data());
        assert_eq!(folder.names(), Vec::<String>::new(), "{name}: no file");
        let done = run(s, "query.export", json!({ "path": folder.0.join("shown.csv"), "rows": "shown" }));
        assert_eq!(done["rows"], 10_000, "{name}");
        let drop =
            if kind(t) == dbee_config::DbKind::Postgres { format!("DROP TABLE pg_temp.{table}") } else { format!("DROP TEMPORARY TABLE {table}") };
        let drop = if kind(t) == dbee_config::DbKind::Sqlite { format!("DROP TABLE temp.{table}") } else { drop };
        again(s, &drop);
    });
}

/// A SQL file loads back to the same values on a session that prints them otherwise. MySQL and
/// MariaDB: `TIMESTAMP` values read in the tab's zone `+02:00`, loaded by the family's client in
/// `+00:00`, are the same instants. Postgres: dates read in the tab's `DateStyle = 'SQL, DMY'`,
/// loaded by psql in `ISO, MDY`, are the same days.
#[test]
fn a_sql_file_loads_back_the_same_values_in_another_zone_and_date_style() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        let name = t.name();
        let (src, back) = (unique("qexport_tz"), unique("qexport_tz_back"));
        let (setting, column, fill, load) = match kind(t) {
            dbee_config::DbKind::Sqlite => return,
            dbee_config::DbKind::Postgres => (
                "SET DateStyle = 'SQL, DMY'",
                "DATE",
                format!("INSERT INTO scratch.{src} SELECT n, DATE '2000-01-13' + n FROM generate_series(1, 10001) AS n"),
                "SET DateStyle = 'ISO, MDY'; SET search_path = scratch;",
            ),
            _ => (
                "SET time_zone = '+02:00'",
                "TIMESTAMP NULL",
                format!("INSERT INTO scratch.{src} SELECT id, FROM_UNIXTIME(1700000000 + id * 3600) FROM shop.big_rows WHERE id <= 10001"),
                "SET time_zone = '+00:00'; USE scratch;",
            ),
        };
        let _src = scratch_table(t, &src, &format!("CREATE TABLE {{t}} (id INT PRIMARY KEY, v {column})"));
        let _back = scratch_table(t, &back, &format!("CREATE TABLE {{t}} (id INT PRIMARY KEY, v {column})"));
        q(t, &fill);
        query(s, setting);
        let r = again(s, &format!("SELECT id, v FROM scratch.{src} ORDER BY id"));
        assert_eq!(r["results"][0]["complete"], false, "{name}");
        let folder = Folder::new();
        let path = folder.0.join("v.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": back }));
        assert_eq!(done["rows"], 10_001, "{name}: {done}");
        let text = std::fs::read_to_string(&path).unwrap();
        if let Err(e) = load_every_insert(t, load, &text) {
            panic!("{name}: the file does not load: {e}; it starts {:?}", text.lines().take(3).collect::<Vec<_>>());
        }
        let loaded = q(t, &format!("SELECT count(*) FROM scratch.{back}"));
        assert_eq!(loaded, "10001", "{name}: every row of the file");
        let same = q(t, &format!("SELECT count(*) FROM scratch.{src} a JOIN scratch.{back} b ON b.id = a.id AND b.v = a.v"));
        assert_eq!(same, loaded, "{name}: it starts {:?}", text.lines().take(3).collect::<Vec<_>>());
    });
}

/// Runs SQL export `text` on `t` after `before` as a client runs the whole file: each `INSERT`
/// with everything the file says before its first one. A command line takes no file this long
/// (an argument holds at most 128 KiB), so each `INSERT` goes in a session of its own.
fn load_every_insert(t: &TestTarget, before: &str, text: &str) -> Result<(), String> {
    let first = text.find("INSERT").ok_or("the file has no INSERT")?;
    let head = &text[..first];
    let mut at = first;
    while let Some(start) = text[at..].find("INSERT").map(|i| at + i) {
        let end = text[start..].find(";\n").map(|e| start + e + 2).ok_or("an INSERT does not end")?;
        t.sql(&format!("{before}\n{head}{}", &text[start..end]))?;
        at = end;
    }
    Ok(())
}

/// MySQL and MariaDB: a cut result exported as SQL runs again in the tab's own time zone, as the
/// CSV does: a filter on a time literal selects the same rows and a value computed from the zone
/// is the same. The file's first line gives a loader that zone, so a session in another zone loads
/// its `TIMESTAMP` values as the same instants. The server's own zone (`SYSTEM`) cannot be named
/// in a file: the result says so.
#[test]
fn a_sql_rerun_runs_in_the_tabs_time_zone() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        let back = unique("qexport_zone_back");
        let _back = scratch_table(t, &back, "CREATE TABLE {t} (id INT PRIMARY KEY, at VARCHAR(19), ts TIMESTAMP NULL)");
        query(s, "SET time_zone = '+05:45'");
        // 1735689600 is 2025-01-01 00:00:00 UTC: 05:45 in the tab's zone, 00:00 in UTC.
        let r = again(
            s,
            &format!(
                "SELECT id, CAST(CONVERT_TZ('2025-01-01 00:00:00', '+00:00', @@session.time_zone) AS CHAR) AS at, \
                 FROM_UNIXTIME(1735689600 + id) AS ts FROM {}.big_rows \
                 WHERE id <= 10001 AND FROM_UNIXTIME(1735689600) = '2025-01-01 05:45:00' ORDER BY id",
                t.schema("shop")
            ),
        );
        assert_eq!(r["results"][0]["complete"], false, "{name}: {r}");
        let folder = Folder::new();
        let path = folder.0.join("zone.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": back }));
        assert_eq!((&done["rows"], &done["scope"]), (&json!(10_001), &json!("all")), "{name}: {done}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("-- dbee rows export (MySQL)\nSET time_zone = '+05:45';\n"), "{name}: {:?}", text.lines().next());
        assert!(text.contains("'2025-01-01 05:45:00'") && !text.contains("'2025-01-01 00:00:00'"), "{name}: computed in the tab's zone");
        assert!(text.ends_with(";\n-- dbee rows export complete\n"), "{name}: the file says it is whole");
        // Loaded on a session in UTC.
        if let Err(e) = load_every_insert(t, "SET time_zone = '+00:00'; USE scratch;", &text) {
            panic!("{name}: the file does not load: {e}");
        }
        let loaded = q(t, &format!("SELECT count(*) FROM scratch.{back}"));
        assert_eq!(loaded, "10001", "{name}: every row of the file");
        let same = q(t, &format!("SELECT count(*) FROM scratch.{back} WHERE UNIX_TIMESTAMP(ts) = 1735689600 + id AND at = '2025-01-01 05:45:00'"));
        assert_eq!(same, loaded, "{name}: the same instants and the same computed value");
        query(s, "SET time_zone = 'SYSTEM'");
        again(s, &big(t, "id", 10_001));
        let path = folder.0.join("sys.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "x" }));
        assert!(done["warnings"].as_array().unwrap().iter().any(|w| w["code"] == "zoneNotNamed"), "{name}: {done}");
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("-- dbee rows export (MySQL)\nINSERT INTO "), "{name}");
    });
}

/// MySQL and MariaDB: a result held in memory was printed in the tab's time zone, so its SQL file
/// names that zone, and a session in UTC loads its `TIMESTAMP` values as the same instants. The
/// server's own zone (`SYSTEM`) cannot be named, nor a zone the tab may have left since the
/// result was made: the result says so.
#[test]
fn a_held_sql_file_names_the_zone_its_values_are_in() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        let back = unique("qexport_heldzone_back");
        let _back = scratch_table(t, &back, "CREATE TABLE {t} (id INT PRIMARY KEY, ts TIMESTAMP NULL)");
        query(s, "SET time_zone = '+05:45'");
        let select = format!("SELECT id, FROM_UNIXTIME(1735689600 + id) AS ts FROM {}.big_rows WHERE id <= 3 ORDER BY id", t.schema("shop"));
        let r = again(s, &select);
        assert_eq!(r["results"][0]["complete"], true, "{name}: {r}");
        let folder = Folder::new();
        let path = folder.0.join("held.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": back }));
        assert_eq!((&done["rows"], &done["scope"]), (&json!(3), &json!("all")), "{name}: {done}");
        assert_eq!(done["warnings"], json!([]), "{name}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("-- dbee rows export (MySQL)\nSET time_zone = '+05:45';\nINSERT INTO "), "{name}: {text}");
        if let Err(e) = t.sql(&format!("SET time_zone = '+00:00'; USE scratch;\n{text}")) {
            panic!("{name}: the file does not load: {e}");
        }
        let same = q(t, &format!("SELECT count(*) FROM scratch.{back} WHERE UNIX_TIMESTAMP(ts) = 1735689600 + id"));
        assert_eq!(same, "3", "{name}: the same instants");
        // The zone changed after the result: the file cannot say which zone its values are in.
        again(s, &format!("{select}; SET time_zone = '+01:00'"));
        let path = folder.0.join("moved.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "x", "result": 0 }));
        assert!(done["warnings"].as_array().unwrap().iter().any(|w| w["code"] == "zoneNotNamed"), "{name}: {done}");
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("-- dbee rows export (MySQL)\nINSERT INTO "), "{name}");
        query(s, "SET time_zone = 'SYSTEM'");
        again(s, &select);
        let path = folder.0.join("sys.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "x" }));
        assert!(done["warnings"].as_array().unwrap().iter().any(|w| w["code"] == "zoneNotNamed"), "{name}: {done}");
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("-- dbee rows export (MySQL)\nINSERT INTO "), "{name}");
    });
}

/// MySQL and MariaDB: a held result's SQL file reads the zone on the tab's session. While another
/// statement runs on that session the export does not wait for it, and when the session is gone
/// the export does not fail: either way the file is written without the zone, and says so.
#[test]
fn a_held_sql_file_of_a_busy_or_dead_session_is_written_without_the_zone() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !is_mysql_family(t) {
            return;
        }
        let name = t.name();
        let folder = Folder::new();
        let said = |done: &Json| {
            let warnings = done["warnings"].as_array().cloned().unwrap_or_default();
            let w = warnings.iter().find(|w| w["code"] == "zoneNotNamed").unwrap_or_else(|| panic!("{name}: no zoneNotNamed: {done}"));
            w["message"].as_str().unwrap_or_default().to_owned()
        };
        query(s, "SET time_zone = '+05:45'");
        let r = again(s, "SELECT CONNECTION_ID() AS cid, FROM_UNIXTIME(1735689600) AS ts");
        assert_eq!(r["results"][0]["complete"], true, "{name}: {r}");
        let held = s.state().active.unwrap();
        // Another tab's statement holds the session: the export does not wait for it.
        run(s, "tab.newQuery", json!({ "text": "SELECT SLEEP(4)" }));
        let sleeping = started(s.execute("query.run", json!({})));
        run(s, "tab.activate", json!({ "tab": held.0 }));
        let began = Instant::now();
        let path = folder.0.join("busy.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "x" }));
        assert!(began.elapsed() < Duration::from_secs(3), "{name}: waited {:?} for the other statement", began.elapsed());
        assert!(said(&done).contains("running"), "{name}: {done}");
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("-- dbee rows export (MySQL)\nINSERT INTO "), "{name}");
        s.wait(sleeping, T).unwrap_or_else(|e| panic!("{name}: {e}"));
        run(s, "tab.activate", json!({ "tab": held.0 }));
        // The session's id, from the result itself.
        let ids = folder.0.join("id.csv");
        run(s, "query.export", json!({ "path": ids, "format": "csv" }));
        let id = records(&ids).first().and_then(|r| r.split(',').next().map(str::to_owned)).unwrap_or_default();
        assert!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()), "{name}: {id:?}");
        if let Err(e) = t.sql(&format!("KILL {id}")) {
            panic!("{name}: {e}");
        }
        let path = folder.0.join("dead.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "x" }));
        assert!(said(&done).contains("could not read"), "{name}: {done}");
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("-- dbee rows export (MySQL)\nINSERT INTO "), "{name}");
        // Again, once dbee knows the session is gone.
        let path = folder.0.join("gone.sql");
        let done = run(s, "query.export", json!({ "path": path, "format": "sql", "sqlTable": "x" }));
        said(&done);
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("-- dbee rows export (MySQL)\nINSERT INTO "), "{name}");
    });
}

/// Each result of a query tab carries the number of the run that made it; `query.export` given
/// that number refuses (`staleResult`) once the tab has run again, and writes no file, so a
/// request made for an old result never writes a newer run's rows.
#[test]
fn an_export_named_for_an_earlier_run_is_refused() {
    dbee_testkit::require_testdb!();
    let t = common::pg14_target();
    let mut s: TestSession = connected_to(&t);
    let first = query(&mut s, "SELECT 1 AS a");
    let second = again(&mut s, "SELECT 2 AS a");
    let (old, new) = (first["results"][0]["run"].as_u64().unwrap(), second["results"][0]["run"].as_u64().unwrap());
    assert_ne!(old, new, "{first} {second}");
    let folder = Folder::new();
    let e = s.run_blocking("query.export", json!({ "path": folder.0.join("old.csv"), "result": 0, "run": old }), common::T).unwrap_err();
    assert_eq!((e.code(), &e.data()["run"]), ("staleResult", &json!(new)), "{e}");
    let e = s.run_blocking("query.export", json!({ "path": folder.0.join("gone.csv"), "result": 1, "run": new }), common::T).unwrap_err();
    assert_eq!((e.code(), &e.data()["run"]), ("staleResult", &Json::Null), "{e}");
    assert_eq!(folder.names(), Vec::<String>::new(), "no file");
    let done = run(&mut s, "query.export", json!({ "path": folder.0.join("new.csv"), "result": 0, "run": new }));
    assert_eq!(done["rows"], 1, "{done}");
    assert_eq!(records(&folder.0.join("new.csv")), ["2"]);
}

/// The servers whose time-zone tables name `Europe/Tallinn`.
const NAMED_ZONES: [&str; 3] = ["mysql80", "mariadb1011", "mariadbnew"];

/// The `localTimeTwice` warnings of an export's result.
fn twice(done: &Json) -> Vec<Json> {
    done["warnings"].as_array().unwrap().iter().filter(|w| w["code"] == "localTimeTwice").cloned().collect()
}

/// MySQL and MariaDB print a TIMESTAMP in the session's time zone. In Europe/Tallinn the clocks go
/// back at 01:00 UTC on 2026-10-25, so 00:30 and 01:30 UTC both print as 03:30: a SQL file of a
/// held result cannot tell them apart. The result says so, naming the TIMESTAMP column; values
/// outside that hour, a DATETIME, and a zone without daylight saving say nothing.
#[test]
fn a_held_sql_file_names_a_timestamp_column_with_a_local_time_twice() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !NAMED_ZONES.contains(&t.name().as_str()) {
            return;
        }
        let name = t.name();
        let src = unique("qexport_twice");
        let _src = scratch_table(t, &src, "CREATE TABLE {t} (id INT PRIMARY KEY, ts TIMESTAMP NULL, dt DATETIME NULL)");
        q(
            t,
            &format!(
                "SET time_zone = '+00:00'; INSERT INTO scratch.{src} VALUES (1, '2026-06-01 12:00:00', '2026-10-25 03:30:00'), \
                 (2, '2026-10-25 00:30:00', NULL), (3, '2026-10-25 01:30:00', NULL); SELECT 1"
            ),
        );
        query(s, "SET time_zone = 'Europe/Tallinn'");
        let r = again(s, &format!("SELECT id, ts, dt FROM scratch.{src} ORDER BY id"));
        assert_eq!((&r["results"][0]["rows"], &r["results"][0]["complete"]), (&json!(3), &json!(true)), "{name}: {r}");
        let folder = Folder::new();
        let done = run(s, "query.export", json!({ "path": folder.0.join("twice.sql"), "format": "sql", "sqlTable": "x" }));
        let said = twice(&done);
        assert_eq!(said.len(), 1, "{name}: only ts: {done}");
        assert_eq!(said[0]["object"], "ts", "{name}: {done}");
        let message = said[0]["message"].as_str().unwrap();
        assert!(message.contains("1 value(s) of ts (the first: 2026-10-25 03:30:00)"), "{name}: {message}");
        assert!(message.contains("'+00:00'"), "{name}: what to do: {message}");
        // Only the summer's value: no local time twice.
        again(s, &format!("SELECT id, ts, dt FROM scratch.{src} WHERE id = 1"));
        let done = run(s, "query.export", json!({ "path": folder.0.join("summer.sql"), "format": "sql", "sqlTable": "x" }));
        assert_eq!(twice(&done), Vec::<Json>::new(), "{name}: {done}");
        // UTC, a fixed offset, a named zone without daylight saving: every local time once.
        for (i, zone) in ["+00:00", "+02:00", "Asia/Tokyo"].into_iter().enumerate() {
            query(s, &format!("SET time_zone = '{zone}'"));
            again(s, &format!("SELECT id, ts, dt FROM scratch.{src} ORDER BY id"));
            let done = run(s, "query.export", json!({ "path": folder.0.join(format!("fixed{i}.sql")), "format": "sql", "sqlTable": "x" }));
            assert_eq!(twice(&done), Vec::<Json>::new(), "{name} {zone}: {done}");
        }
    });
}

/// A re-run's values are not held: in a zone that turns its clocks back, its SQL file says that a
/// TIMESTAMP column may hold a local time twice; in a zone without daylight saving it says nothing.
#[test]
fn a_sql_rerun_in_a_zone_that_turns_its_clocks_back_names_its_timestamp_columns() {
    dbee_testkit::require_testdb!();
    common::for_each_engine(|t, s| {
        if !NAMED_ZONES.contains(&t.name().as_str()) {
            return;
        }
        let name = t.name();
        let src = unique("qexport_twice_rerun");
        let _src = scratch_table(t, &src, "CREATE TABLE {t} (id INT PRIMARY KEY, ts TIMESTAMP NULL)");
        q(t, &format!("SET time_zone = '+00:00'; INSERT INTO scratch.{src} VALUES (1, '2026-10-25 00:30:00'); SELECT 1"));
        let select =
            format!("SELECT b.id, s.ts FROM {}.big_rows b JOIN scratch.{src} s ON s.id = 1 WHERE b.id <= 10001 ORDER BY b.id", t.schema("shop"));
        let folder = Folder::new();
        for (i, (zone, said)) in [("Europe/Tallinn", 1), ("+00:00", 0), ("+02:00", 0), ("Asia/Tokyo", 0)].into_iter().enumerate() {
            query(s, &format!("SET time_zone = '{zone}'"));
            let r = again(s, &select);
            assert_eq!(r["results"][0]["complete"], false, "{name}: {r}");
            let done = run(s, "query.export", json!({ "path": folder.0.join(format!("rerun{i}.sql")), "format": "sql", "sqlTable": "x" }));
            assert_eq!(done["scope"], "all", "{name} {zone}: {done}");
            let w = twice(&done);
            assert_eq!(w.len(), said, "{name} {zone}: {done}");
            if said == 1 {
                assert_eq!(w[0]["object"], "ts", "{name}: {done}");
            }
        }
    });
}
