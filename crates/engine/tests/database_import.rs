//! `database.inspectFile` on files made by the real tools (`pg_dump`, `mysqldump`,
//! `mariadb-dump`, the `sqlite3` shell, dbee's own SQLite export), plain and gzipped: what each
//! file is, who made it, whether it is complete and whether it fits the connection; and
//! `database.import` into a new PostgreSQL database. The files come from exports of the seeded
//! databases into the test's own home. The only databases made are `m4_imp_<unique>`, each
//! dropped at its test's end (also after a failed assertion), with an earlier run's leftovers
//! dropped first.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{T, TestSession, connected_to, engine_targets, open, pg14, pgnew, pw, save, server_config, session};
use dbee_dump::tools::{ToolEnv, ToolFamily, found_major, search};
use dbee_engine::Json;
use dbee_testkit::{DropAtEnd, Kind, Server, TestTarget, require_testdb, require_tool};
use serde_json::json;

/// A session connected to `server` directly.
fn on(server: &Server) -> TestSession {
    let mut s = session();
    let id = save(&mut s, server_config(server), Some(pw()));
    open(&mut s, json!({ "id": id }));
    s
}

fn target(kind: Kind) -> TestTarget {
    engine_targets().into_iter().find(|t| t.kind() == kind).unwrap_or_else(|| panic!("no {kind:?} target"))
}

/// A file path in the session's own home.
fn file(s: &TestSession, name: &str) -> PathBuf {
    let dir = s.home.home.join("dumps");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// `database.export` of the connection's database into `path`, with `params` added.
fn export(s: &mut TestSession, path: &Path, params: Json) {
    export_within(s, path, params, T);
}

/// [`export`], waiting up to `wait` for it.
fn export_within(s: &mut TestSession, path: &Path, mut params: Json, wait: std::time::Duration) {
    params["path"] = json!(path);
    s.run_blocking("database.export", params, wait).unwrap_or_else(|e| panic!("export: {e} [{}] {}", e.code(), e.data()));
}

/// A gzip copy of `path` beside it, `.gz` appended.
fn gzipped(path: &Path) -> PathBuf {
    let out = Command::new("gzip").arg("-kf").arg(path).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    PathBuf::from(format!("{}.gz", path.display()))
}

fn facts(s: &mut TestSession, path: &Path) -> Json {
    s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap_or_else(|e| panic!("inspectFile: {e} [{}] {}", e.code(), e.data()))
}

/// The plain file and its gzip copy, each read: both say the same but `compressed`, and but
/// `replaces` for an archive (pg_restore reads no gzipped archive, so a gzipped one replaces
/// nothing and says so by having none).
fn both(s: &mut TestSession, path: &Path) -> Json {
    let plain = facts(s, path);
    let mut gz = facts(s, &gzipped(path));
    assert_eq!(gz["compressed"], true, "{gz}");
    gz["compressed"] = json!(false);
    // The token covers the file as it is on disk, and `file` says how it was read, so the
    // gzipped file's differ.
    let mut plain_rest = plain.clone();
    if plain["kind"] == "pgArchive"
        && let Some(m) = plain_rest.as_object_mut()
    {
        m.remove("replaces");
        assert_eq!(gz.get("replaces"), None, "a gzipped archive replaces nothing: {gz}");
    }
    for answer in [&mut plain_rest, &mut gz] {
        if let Some(replaces) = answer.get_mut("replaces").and_then(Json::as_object_mut) {
            let token = replaces.remove("token");
            assert!(token.as_ref().and_then(Json::as_str).is_some_and(|t| !t.is_empty()), "replaces without a token: {replaces:?}");
            replaces.remove("file");
        }
    }
    assert_eq!(plain_rest, gz, "a gzipped file reads as the plain one but for its token and the file as read");
    plain
}

/// The day a file was made, as NEW DATABASE puts it into a name: `2026_12_05`.
fn day_of(facts: &Json) -> String {
    facts["made"].as_str().unwrap()[..10].replace('-', "_")
}

/// Entries of type `what` that `pg_restore -l` lists in the archive at `path`.
fn listed(path: &Path, what: &str, major: u32) -> usize {
    let set = found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, major).unwrap();
    let out = Command::new(set.path_of("pg_restore")).arg("-l").arg(path).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // `<id>; <oid> <oid> <type> <schema> <name> <owner>`, the type one or more words: `TABLE` is
    // neither `TABLE DATA` nor `TABLE ATTACH` (a partition's), a materialized view not its data.
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with(';'))
        .filter_map(|l| l.split_once(';').map(|(_, rest)| rest.split_whitespace().skip(2).take(3).collect::<Vec<_>>()))
        .filter(|w| w.first() == Some(&what) && !w.iter().skip(1).any(|x| matches!(*x, "DATA" | "ATTACH")))
        .count()
}

#[test]
fn inspect_each_kind() {
    require_testdb!();
    // PostgreSQL: an archive and a plain file of the newest server.
    let server = pgnew();
    let mut s = on(server);
    let archive = file(&s, "dbee.dump");
    export(&mut s, &archive, json!({ "format": "archive" }));
    let f = both(&mut s, &archive);
    assert_eq!(f["kind"], "pgArchive", "{f}");
    assert_eq!(f["source"]["engine"], "PostgreSQL");
    assert_eq!(f["source"]["database"], "dbee");
    assert!(f["source"]["version"].as_str().unwrap().starts_with(&format!("{}.", server.major())), "{f}");
    assert_eq!(f["madeBy"]["tool"], "pg_dump");
    assert!(f["archiveFormat"].as_str().unwrap().starts_with("1."), "{f}");
    assert_eq!(f["complete"], Json::Null, "an archive has no trailer");
    assert_eq!(f["fits"], true);
    assert_eq!(f["suggestedName"], json!(format!("dbee_{}", day_of(&f))));

    let plain = file(&s, "dbee.sql");
    export(&mut s, &plain, json!({ "format": "sql" }));
    let f = both(&mut s, &plain);
    assert_eq!(f["kind"], "pgSql", "{f}");
    assert_eq!(f["madeBy"]["tool"], "pg_dump");
    assert_eq!(f["complete"], true);
    assert_eq!(f["dataOnly"], false, "{f}");
    assert_eq!(f["source"]["database"], Json::Null, "a plain file names no database");
    // The file's name, `dbee`, which the server has: the next free one.
    assert_eq!(f["suggestedName"], "dbee_2", "{f}");

    // MySQL and MariaDB through their own tools.
    for kind in [Kind::MySql, Kind::MariaDb] {
        let t = target(kind);
        let mut s = connected_to(&t);
        let path = file(&s, "my.sql");
        export(&mut s, &path, json!({ "database": "shop" }));
        let f = both(&mut s, &path);
        let (want, tool) = if kind == Kind::MySql { ("mysqlSql", "mysqldump") } else { ("mariadbSql", "mariadb-dump") };
        assert_eq!(f["kind"], want, "{}: {f}", t.name());
        assert_eq!(f["madeBy"]["tool"], tool, "{f}");
        assert_eq!(f["source"]["database"], "shop", "{f}");
        assert_eq!(f["complete"], true, "{f}");
        assert_eq!(f["made"].as_str().map(str::len), Some(19), "{f}");
        assert_eq!(f["tool"], Json::Null, "only a PostgreSQL archive needs a tool");
    }

    // SQLite: dbee's own export and the sqlite3 shell's `.dump`.
    let t = target(Kind::Sqlite);
    let mut s = connected_to(&t);
    let own = file(&s, "seed.sql");
    export(&mut s, &own, json!({}));
    let f = both(&mut s, &own);
    assert_eq!((f["kind"].clone(), f["madeBy"]["tool"].clone(), f["complete"].clone()), (json!("sqliteSql"), json!("dbee"), json!(true)), "{f}");
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let shell = file(&s, "shell.sql");
    let out = Command::new(sqlite3).arg("-readonly").arg(t.file().unwrap()).arg(".dump").output().unwrap();
    assert!(out.status.success());
    std::fs::write(&shell, &out.stdout).unwrap();
    let f = both(&mut s, &shell);
    assert_eq!((f["kind"].clone(), f["madeBy"]["tool"].clone(), f["complete"].clone()), (json!("sqliteSql"), json!("sqlite3"), json!(true)), "{f}");

    // SQL no known tool made.
    let unknown = file(&s, "hand.sql");
    std::fs::write(&unknown, "CREATE TABLE t (a int);\nINSERT INTO t VALUES (1);\n").unwrap();
    let f = both(&mut s, &unknown);
    assert_eq!((f["kind"].clone(), f["complete"].clone(), f["madeBy"].clone()), (json!("sql"), Json::Null, Json::Null), "{f}");
}

#[test]
fn tool_named_only_for_a_postgres_archive() {
    require_testdb!();
    let mut s = on(pgnew());
    let archive = file(&s, "a.dump");
    export(&mut s, &archive, json!({ "format": "archive" }));
    let plain = file(&s, "a.sql");
    export(&mut s, &plain, json!({ "format": "sql" }));
    let f = facts(&mut s, &archive);
    assert_eq!(f["tool"]["needs"]["tool"], "pg_restore", "{f}");
    assert_eq!(f["tool"]["chosen"]["tool"], "pg_restore", "{f}");
    assert!(f["tool"]["chosen"]["path"].as_str().unwrap().ends_with("/pg_restore"), "{f}");
    assert_eq!(f["tool"]["family"], "postgres", "{f}");
    assert_eq!(f["tool"]["formats"], json!([]), "{f}");
    assert_eq!(facts(&mut s, &plain)["tool"], Json::Null);
}

#[test]
fn archive_counts_from_the_toc_capped() {
    require_testdb!();
    let server = pgnew();
    require_tool!(
        found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, server.major()),
        "pg_restore"
    );
    let mut s = on(server);
    let archive = file(&s, "c.dump");
    export(&mut s, &archive, json!({ "format": "archive" }));
    let f = facts(&mut s, &archive);
    let tables = listed(&archive, "TABLE", server.major());
    assert!(tables > 5, "{tables}");
    assert_eq!(f["objects"]["tables"], json!(tables), "{f}");
    assert_eq!(f["tables"].as_array().map(Vec::len), Some(tables), "{f}");
    // Views count materialized ones too.
    let views = listed(&archive, "VIEW", server.major()) + listed(&archive, "MATERIALIZED", server.major());
    assert_eq!(f["objects"]["views"], json!(views), "{f}");
    assert!(f["tables"].as_array().unwrap().iter().any(|t| *t == json!({ "schema": "shop", "table": "orders" })), "{f}");
    assert_eq!(f["hasOwners"], true);
    assert_eq!(f["dataOnly"], false);

    let data = file(&s, "d.dump");
    export(&mut s, &data, json!({ "format": "archive", "what": "data" }));
    let f = facts(&mut s, &data);
    assert_eq!((f["dataOnly"].clone(), f["objects"]["tables"].clone()), (json!(true), json!(0)), "{f}");
}

#[test]
fn older_target_is_reported() {
    require_testdb!();
    let mut new = on(pgnew());
    let archive = file(&new, "o.dump");
    export(&mut new, &archive, json!({ "format": "archive" }));
    assert!(facts(&mut new, &archive).get("olderTarget").is_none(), "the server it came from");
    let mut old = on(pg14());
    let f = facts(&mut old, &archive);
    assert!(f["olderTarget"]["file"].as_str().unwrap().starts_with(&format!("PostgreSQL {}.", pgnew().major())), "{f}");
    assert_eq!(f["olderTarget"]["server"], "PostgreSQL 14", "{f}");
    assert_eq!(f["fits"], true, "tried, not refused");
}

/// `tables` picks tables from a PostgreSQL archive only; given where nothing can be picked, the
/// import is refused in words before it starts and changes nothing: a replace of an open SQLite
/// database (both of the file's tables would be replaced), a new SQLite file (none is made), a new
/// MySQL database (none is made).
#[test]
fn tables_where_nothing_can_be_picked_are_refused_before_anything_starts() {
    require_testdb!();
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let shell = |db: &Path, sql: &str| {
        let out = Command::new(&sqlite3).arg(db).arg(sql).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let refused = |e: &dbee_engine::EngineError, what: &str| {
        assert_eq!(e.code(), "badParams", "{what}: {e}");
        assert!(e.to_string().contains("PostgreSQL archive"), "{what}: {e}");
    };
    let tables = json!([{ "schema": "main", "table": "a" }]);
    let mut s = session();
    let dir = s.home.home.join("dbs");
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("picked.sqlite");
    shell(&db, "CREATE TABLE a (x); CREATE TABLE b (y); INSERT INTO a VALUES (1); INSERT INTO b VALUES (2);");
    let dump = dir.join("picked.sql");
    std::fs::write(&dump, shell(&db, ".dump")).unwrap();
    shell(&db, "INSERT INTO a VALUES (3); INSERT INTO b VALUES (4);");
    let before = shell(&db, ".dump");
    let id = save(
        &mut s,
        dbee_config::ConnectionConfig { name: "picked".into(), kind: dbee_config::DbKind::Sqlite, file: Some(db.clone()), ..Default::default() },
        None,
    );
    open(&mut s, json!({ "id": id }));
    let e = import_err(&mut s, json!({ "path": dump, "into": "replace", "tables": tables }));
    refused(&e, "SQLite replace");
    assert_eq!(shell(&db, ".dump"), before);
    let new = dir.join("new.sqlite");
    let e = import_err(&mut s, json!({ "path": dump, "into": "new", "file": new, "tables": tables }));
    refused(&e, "new SQLite file");
    assert!(!new.exists(), "{}", new.display());

    let t = target(Kind::MySql);
    let server = t.server().unwrap();
    let mut my = connected_to(&t);
    let path = file(&my, "picked-my.sql");
    export(&mut my, &path, json!({ "database": "shop" }));
    let name = dbee_testkit::unique("m4_pick");
    let _gone = DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{name}`")]);
    let e = import_err(&mut my, json!({ "path": path, "into": "new", "name": name, "tables": [{ "schema": "shop", "table": "customers" }] }));
    refused(&e, "new MySQL database");
    assert_eq!(dbee_testkit::mysql(server, &format!("SHOW DATABASES LIKE '{name}'")).unwrap().trim(), "", "{name}");
}

#[test]
fn mismatch_kinds_refused() {
    require_testdb!();
    let t = target(Kind::MySql);
    let mut my = connected_to(&t);
    let path = file(&my, "m.sql");
    export(&mut my, &path, json!({ "database": "shop" }));
    let mut pg = on(pg14());
    let f = facts(&mut pg, &path);
    assert_eq!(f["fits"], false, "{f}");
    assert_eq!(f["why"]["code"], "otherEngine", "{f}");
    assert_eq!(f["whatToDo"]["code"], "useOtherConnection", "{f}");
    assert!(f["why"]["message"].as_str().unwrap().contains("this connection is PostgreSQL"), "{f}");
    // Read without a connection: nothing to fit, so it fits.
    let mut none = session();
    let f = facts(&mut none, &path);
    assert_eq!((f["fits"].clone(), f["why"].clone()), (json!(true), Json::Null), "{f}");
}

#[test]
fn a_missing_file_is_a_file_error() {
    let mut s = session();
    let e = s.run_blocking("database.inspectFile", json!({ "path": "/nonexistent/dbee-dump.sql" }), T).unwrap_err();
    assert_eq!(e.code(), "file", "{e}");
}

// ---- database.import into a new PostgreSQL database ---------------------------------------------

const PG_HEAD: &str = "--\n-- PostgreSQL database dump\n--\n\n-- Dumped from database version 14.0\n-- Dumped by pg_dump version 14.0\n\n";
const PG_END: &str = "\n--\n-- PostgreSQL database dump complete\n--\n\n";
const PREFIX: &str = "m4_imp";

/// The databases on `server` that this test made: those named as [`new_database`] last named
/// one on this thread, or that name followed by more words (`<name> dbname=postgres`). Another
/// test's database is never seen, whenever it is made or dropped (a job of a test that failed may
/// still make one after that test's guard ran).
fn ours(server: &Server) -> Vec<String> {
    let Some(mine) = MINE.with(|m| m.borrow().clone()) else { return Vec::new() };
    let names = dbee_testkit::psql(server, &format!("SELECT datname FROM pg_database WHERE starts_with(datname, '{PREFIX}_') ORDER BY 1")).unwrap();
    names
        .lines()
        .filter(|n| n.strip_prefix(mine.as_str()).is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')))
        .map(str::to_owned)
        .collect()
}

thread_local! {
    /// The name [`new_database`] last gave the test running on this thread.
    static MINE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The tests that make databases take turns, so that two never wait on each other's server work.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A fresh name for a new database, this binary's turn for making databases, and a guard that
/// drops it at the end, also after a failed assertion; bound as `(name, _one, _drop)`: variables
/// drop in reverse order, so the database is dropped before the next test takes the turn. [`ours`]
/// then sees only databases of this name.
fn new_database(server: &'static Server) -> (String, std::sync::MutexGuard<'static, ()>, DropAtEnd<'static>) {
    let one = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let name = dbee_testkit::unique(PREFIX);
    MINE.with(|m| *m.borrow_mut() = Some(name.clone()));
    let guard = DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    (name, one, guard)
}

/// `params` of `database.import`, with a replace's `confirmed` set as the window sets it: the
/// token of `database.inspectFile` of the same path, schema and tables, run now. A file the
/// inspection gives no token for gets one that matches nothing, so that the replace answers its
/// own refusal or failure.
fn confirmed(s: &mut TestSession, mut params: Json) -> Json {
    if params["into"] != "replace" || params.get("confirmed").is_some() {
        return params;
    }
    let mut ask = json!({ "path": params["path"] });
    for key in ["connection", "schema", "tables"] {
        if let Some(v) = params.get(key) {
            ask[key] = v.clone();
        }
    }
    let said = s.run_blocking("database.inspectFile", ask, T).ok();
    let token = said.and_then(|f| f["replaces"]["token"].as_str().map(str::to_owned)).unwrap_or_else(|| "no inspection".to_owned());
    params["confirmed"] = json!(token);
    params
}

/// `database.import` with `params`, a replace confirmed by [`confirmed`].
fn import(s: &mut TestSession, params: Json) -> Result<Json, dbee_engine::EngineError> {
    let params = confirmed(s, params);
    s.run_blocking("database.import", params, T)
}

/// `database.import` with `params` started, a replace confirmed by [`confirmed`].
fn execute_import(s: &mut TestSession, params: Json) -> Result<dbee_engine::Outcome, dbee_engine::EngineError> {
    let params = confirmed(s, params);
    s.execute("database.import", params)
}

fn import_err(s: &mut TestSession, params: Json) -> dbee_engine::EngineError {
    match import(s, params) {
        Ok(v) => panic!("imported: {v}"),
        Err(e) => e,
    }
}

/// A file that carries its own `COMMIT` and a statement the allowlist refuses after it, through
/// the real command: the refusal names that statement and its line, and the new database is gone.
/// (Whether rows before the file's `COMMIT` stay is not shown here: the database they would stay
/// in is dropped.)
#[test]
fn a_file_with_its_own_commit_is_refused_and_leaves_no_database() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let (name, _one, _drop) = new_database(server);
        let path = file(&s, "n1.sql");
        let text = format!(
            "{PG_HEAD}CREATE TABLE public.victim (a int);\nINSERT INTO public.victim VALUES (4);\nCOMMIT;\nINSERT INTO public.victim VALUES (5);\nSET standard_conforming_strings = off;\nSELECT '\\' , ' ; COMMIT; SELECT ' ';\n{PG_END}"
        );
        std::fs::write(&path, &text).unwrap();
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
        assert_eq!(e.code(), "dumpRefused", "{}: {e} {}", server.name, e.data());
        assert_eq!(e.data()["line"], json!(text.lines().position(|l| l.starts_with("SET standard_conforming_strings")).unwrap() + 1), "{}", e.data());
        assert!(e.data()["statement"].as_str().unwrap().starts_with("SET standard_conforming_strings"), "{}", e.data());
        assert_eq!(ours(server), Vec::<String>::new(), "{}: the new database was dropped", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
        assert_eq!(s.inspect()["lastTransfer"]["code"], "dumpRefused");
    }
}

#[test]
fn a_copy_the_server_rejects_leaves_no_database_and_no_session() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let (name, _one, _drop) = new_database(server);
        let path = file(&s, "copy.sql");
        // The server rejects the COPY as it starts (no such table): the connection that ran it
        // is not used again.
        let text = format!(
            "{PG_HEAD}CREATE TABLE public.kept (a int);\nINSERT INTO public.kept VALUES (4);\nCOPY public.no_such_table (a) FROM stdin;\n1\n\\.\n{PG_END}"
        );
        std::fs::write(&path, &text).unwrap();
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
        assert_eq!(e.code(), "server", "{}: {e} {}", server.name, e.data());
        assert_eq!(e.data()["serverCode"], "42P01", "{}", e.data());
        assert_eq!(ours(server), Vec::<String>::new(), "{}: the new database was dropped", server.name);
        let sessions = format!("SELECT count(*) FROM pg_stat_activity WHERE datname = '{name}'");
        assert_eq!(psql_on(server, "dbee", &sessions), "0", "{}", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// A whole plain dump of the seeded database into a new one on the same server: every table and
/// every row.
#[test]
fn restore_into_a_new_database_pgnew() {
    require_testdb!();
    let server = pgnew();
    let mut s = on(server);
    let path = file(&s, "whole.sql");
    export(&mut s, &path, json!({ "format": "sql" }));
    let (name, _one, _drop) = new_database(server);
    let done = s
        .run_blocking("database.import", json!({ "path": path, "into": "new", "name": name, "keepOwners": true }), T)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["into"], "new");
    assert_eq!(done["database"], json!(name));
    assert_eq!(done["warnings"], json!([]), "{done}");
    let count = |db: &str| {
        let q = "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'shop' AND c.relkind IN ('r', 'p', 'v', 'm')";
        psql_on(server, db, q)
    };
    assert_eq!(count(&name), count("dbee"));
    let rows = "SELECT (SELECT count(*) FROM shop.orders) || '/' || (SELECT count(*) FROM shop.customers)";
    assert_eq!(psql_on(server, &name, rows), psql_on(server, "dbee", rows));
    assert_eq!(s.inspect()["lastTransfer"]["database"], json!(name));
}

/// A plain dump of the newest server into a new database on PostgreSQL 14: the settings 14 does
/// not know are left out, each named once as a warning.
#[test]
fn dump_from_18_into_a_new_database_on_pg14() {
    require_testdb!();
    let mut new = on(pgnew());
    let path = file(&new, "from-new.sql");
    export(&mut new, &path, json!({ "format": "sql" }));
    let server = pg14();
    let mut s = on(server);
    let (name, _one, _drop) = new_database(server);
    let done = s
        .run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    let warnings = done["warnings"].as_array().unwrap();
    assert!(warnings.iter().all(|w| w["code"] == "settingDropped"), "{done}");
    assert!(warnings.iter().any(|w| w["object"] == "transaction_timeout"), "{done}");
    let q = "SELECT count(*) FROM shop.orders";
    assert_eq!(psql_on(server, &name, q), psql_on(pgnew(), "dbee", q));
}

/// A file cut short changes nothing: refused before anything runs, and no database is made.
#[test]
fn truncated_plain_file_changes_nothing() {
    require_testdb!();
    let server = pg14();
    let mut s = on(server);
    let (name, _one, _drop) = new_database(server);
    let path = file(&s, "cut.sql");
    std::fs::write(&path, format!("{PG_HEAD}CREATE TABLE public.t (a int);\n")).unwrap();
    let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
    assert_eq!(e.code(), "dumpIncomplete", "{e} {}", e.data());
    assert_eq!(ours(server), Vec::<String>::new());
}

/// A file of another engine is refused on PostgreSQL before anything runs.
#[test]
fn a_mysql_file_is_refused_on_postgres() {
    require_testdb!();
    let server = pg14();
    let mut s = on(server);
    let (name, _one, _drop) = new_database(server);
    let path = file(&s, "my.sql");
    std::fs::write(
        &path,
        "-- MySQL dump 10.13  Distrib 8.0.40, for Linux (x86_64)\nCREATE TABLE t (a int);\n-- Dump completed on 2026-12-05 20:00:00\n",
    )
    .unwrap();
    let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
    assert_eq!(e.code(), "dumpMismatch", "{e} {}", e.data());
    assert_eq!(e.data()["fileKind"], "mysqlSql");
    assert_eq!(ours(server), Vec::<String>::new());
}

/// The first value `sql` answers on `server`'s database `db`, read on a connection of the test's own.
fn psql_on(server: &Server, db: &str, sql: &str) -> String {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let mut c = server_config(server);
        c.database = db.into();
        let password = pw();
        let target = dbee_driver::Target {
            config: &c,
            password: Some(&password),
            tunnel: None,
            purpose: dbee_driver::Purpose::Browse,
            create_file: false,
            allowed_dirs: None,
        };
        let conn = dbee_drivers::all().for_kind(dbee_config::DbKind::Postgres).unwrap().connect(target).await.unwrap_or_else(|e| panic!("{db}: {e}"));
        let r = conn.run_untyped(sql, dbee_driver::QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        r.rows.first().and_then(|row| row.first()).and_then(|c| c.clone()).unwrap_or_default()
    })
}

/// A gzipped plain dump imports as the plain one does: the file is read through gunzip by its
/// content, not its name.
#[test]
fn a_gzipped_plain_dump_imports_into_a_new_database() {
    require_testdb!();
    let server = pg14();
    let mut s = on(server);
    let path = file(&s, "zipped.sql");
    export(&mut s, &path, json!({ "format": "sql" }));
    let gz = gzipped(&path);
    let (name, _one, _drop) = new_database(server);
    let done = s
        .run_blocking("database.import", json!({ "path": gz, "into": "new", "name": name }), T)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["path"], json!(gz));
    let q = "SELECT (SELECT count(*) FROM shop.orders) || '/' || (SELECT count(*) FROM shop.customers)";
    assert_eq!(psql_on(server, &name, q), psql_on(server, "dbee", q));
}

/// Through the test sshd: the new database is made and filled through the connection's tunnel.
#[test]
fn restore_into_a_new_database_through_the_sshd() {
    let db = require_testdb!();
    let server = pg14();
    let mut s = common::session_in(dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line)));
    let c = dbee_config::ConnectionConfig {
        host: server.name.clone(),
        port: server.service_port,
        ssh: Some(common::ssh_config(dbee_config::SshAuth::Key { path: None })),
        ..server_config(server)
    };
    let id = save(&mut s, c, Some(pw()));
    open(&mut s, json!({ "id": id }));
    let path = file(&s, "tunnel.sql");
    export(&mut s, &path, json!({ "format": "sql" }));
    let (name, _one, _drop) = new_database(server);
    let done = s
        .run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["database"], json!(name));
    let q = "SELECT count(*) FROM shop.orders";
    assert_eq!(psql_on(server, &name, q), psql_on(server, "dbee", q));
}

/// A cancel while the file's rows go in: the transaction is rolled back, the new database
/// dropped, and the answer is `cancelled`.
#[test]
fn cancel_drops_the_new_database() {
    require_testdb!();
    let server = pgnew();
    let mut s = on(server);
    let (name, _one, _drop) = new_database(server);
    let path = file(&s, "big.sql");
    // Enough COPY rows that the run is still in them when the cancel comes: 6,000,000 rows.
    {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        write!(f, "{PG_HEAD}CREATE TABLE public.big (a bigint, b text);\nCOPY public.big (a, b) FROM stdin;\n").unwrap();
        for i in 0..6_000_000u64 {
            writeln!(f, "{i}\trow {i}").unwrap();
        }
        write!(f, "\\.\n{PG_END}").unwrap();
    }
    let job = match s.execute("database.import", json!({ "path": path, "into": "new", "name": name })) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ours(server).contains(&name) {
        assert!(std::time::Instant::now() < deadline, "the new database was never made");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
    assert_eq!(ours(server), Vec::<String>::new(), "the new database was dropped");
    assert_eq!(s.inspect()["transfers"], json!([]));
}

/// A cancel while the job reads a large gzip file, before anything else (4 GiB of zeros, in 64
/// gzip members), ends the job at once, into a new database and replacing the open one.
#[test]
fn a_cancel_ends_the_reading_of_a_large_gzip_in_the_job() {
    require_testdb!();
    let server = pgnew();
    let (mut s, _src, _gone) = source_database(server, &["CREATE TABLE t (k int)".to_owned()]);
    let zeros = file(&s, "zeros.bin");
    std::fs::File::create(&zeros).unwrap().set_len(64 << 20).unwrap();
    let member = std::fs::read(gzipped(&zeros)).unwrap();
    let path = file(&s, "zeros.sql.gz");
    let mut gz = Vec::with_capacity(member.len() * 64);
    for _ in 0..64 {
        gz.extend_from_slice(&member);
    }
    std::fs::write(&path, gz).unwrap();
    let (name, _one, _drop) = new_database(server);
    for params in [json!({ "path": path, "into": "new", "name": name }), json!({ "path": path, "into": "replace", "confirmed": "not read yet" })] {
        let job = match s.execute("database.import", params.clone()) {
            Ok(dbee_engine::Outcome::Started(job)) => job,
            other => panic!("not started: {other:?}"),
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        let at = std::time::Instant::now();
        s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
        let e = s.wait(job, T).unwrap_err();
        assert_eq!(e.code(), "cancelled", "{params}: {e} {}", e.data());
        assert!(at.elapsed() < std::time::Duration::from_secs(1), "{params}: ended {:?} after the cancel", at.elapsed());
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// An archive written by `pg_dump` 14 (the export's choice for a PostgreSQL 14 server) reads with
/// the same counts as its own `pg_restore -l` lists: the table of contents of format 1.14.
#[test]
fn archive_counts_from_a_pg_dump_14_archive() {
    require_testdb!();
    let server = pg14();
    require_tool!(
        found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, 14),
        "pg_dump 14"
    );
    let mut s = on(server);
    let archive = file(&s, "c14.dump");
    export(&mut s, &archive, json!({ "format": "archive" }));
    let f = facts(&mut s, &archive);
    assert!(f["madeBy"]["version"].as_str().unwrap().starts_with("14."), "{f}");
    let tables = listed(&archive, "TABLE", 14);
    assert!(tables > 5, "{tables}");
    assert_eq!(f["objects"]["tables"], json!(tables), "{f}");
    assert_eq!(f["tables"].as_array().map(Vec::len), Some(tables), "{f}");
    let views = listed(&archive, "VIEW", 14) + listed(&archive, "MATERIALIZED", 14);
    assert_eq!(f["objects"]["views"], json!(views), "{f}");
    let triggers = listed(&archive, "TRIGGER", 14);
    assert_eq!(f["objects"]["triggers"], json!(triggers), "{f}");
}

// ---- a file of rows only ------------------------------------------------------------------------

/// `schema.exportTables` in SQL of `tables`, one file each, in a folder of the session's home:
/// the files, in name order.
fn rows_export(s: &mut TestSession, schema: &str, tables: &[&str]) -> Vec<PathBuf> {
    let folder = file(s, "rows");
    s.run_blocking("schema.exportTables", json!({ "schema": schema, "tables": tables, "folder": folder, "format": "sql" }), T)
        .unwrap_or_else(|e| panic!("exportTables: {e} [{}] {}", e.code(), e.data()));
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    files
}

/// The refusal of a file of rows only into a new database: it says what the file is and where
/// it loads, and nothing is left.
fn refused_as_rows_only(e: &dbee_engine::EngineError, what: &str) {
    assert_eq!(e.code(), "dumpRefused", "{what}: {e} {}", e.data());
    assert_eq!(e.data()["why"]["code"], "rowsOnly", "{what}: {}", e.data());
    assert_eq!(e.data()["whatToDo"]["code"], "importIntoItsTables", "{what}: {}", e.data());
    assert!(e.to_string().contains("rows only"), "{what}: {e}");
}

/// dbee's own SQL export of tables holds their rows and no tables: inspected, it says so; into a
/// new database (or a new SQLite file) it is refused in words that say where it loads, before
/// anything is made.
#[test]
fn own_rows_export_into_a_new_database_is_refused_as_rows_only() {
    require_testdb!();
    let server = pg14();
    let mut s = on(server);
    let files = rows_export(&mut s, "shop", &["customers", "orders"]);
    assert_eq!(files.len(), 2, "{files:?}");
    for path in &files {
        let f = facts(&mut s, path);
        assert_eq!(f["dataOnly"], true, "{}: {f}", path.display());
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
        refused_as_rows_only(&e, &path.display().to_string());
        assert_eq!(ours(server), Vec::<String>::new(), "no database was made");
    }
    // pg_dump's own data-only file is the same: rows for tables the new database lacks.
    let data = file(&s, "data.sql");
    std::fs::write(&data, format!("{PG_HEAD}COPY public.t (a) FROM stdin;\n1\n\\.\n{PG_END}")).unwrap();
    let (name, _one, _drop) = new_database(server);
    refused_as_rows_only(&import_err(&mut s, json!({ "path": data, "into": "new", "name": name })), "pg_dump data only");
    assert_eq!(ours(server), Vec::<String>::new());

    let t = target(Kind::Sqlite);
    let mut s = connected_to(&t);
    for path in rows_export(&mut s, "main", &["customers", "orders"]) {
        let into = file(&s, "rows.db");
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "file": into }));
        refused_as_rows_only(&e, &path.display().to_string());
        assert!(!into.exists(), "no file was made");
    }
}

/// `pg_dump --data-only` of the server's own major, run against database `db` on `server`, with
/// `extra` options: the file it wrote into `path`.
fn pg_dump_data_only(server: &Server, db: &str, path: &Path, extra: &[&str]) {
    let set = found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, server.major())
        .unwrap_or_else(|| panic!("no pg_dump {} on this machine", server.major()));
    let out = Command::new(set.path_of("pg_dump"))
        .env_clear()
        .env("PGPASSWORD", pw())
        .args(["--data-only", "--no-password", "-h", "127.0.0.1", "-p", &server.port.to_string(), "-U", "postgres", "-f"])
        .arg(path)
        .args(extra)
        .arg(db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// What the real `pg_dump --data-only` writes (14 and the newest; COPY and INSERTs; a sequence's
/// `setval`) holds rows for tables a new database lacks: refused as rows only before anything is
/// made.
#[test]
fn pg_dump_data_only_files_into_a_new_database_are_refused_as_rows_only() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE TABLE parts (id serial PRIMARY KEY, name text)", "INSERT INTO parts (name) VALUES ('a'), ('b')"].map(String::from);
        let (mut s, source, _gone) = source_database(server, &setup);
        for (how, extra) in [("copy", &[][..]), ("inserts", &["--inserts"][..]), ("column-inserts", &["--column-inserts"][..])] {
            let path = file(&s, &format!("data-{}-{how}.sql", server.name));
            pg_dump_data_only(server, &source, &path, extra);
            let f = facts(&mut s, &path);
            assert_eq!((&f["dataOnly"], &f["madeBy"]["tool"]), (&json!(true), &json!("pg_dump")), "{} {how}: {f}", server.name);
            let (name, _one, _drop) = new_database(server);
            let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
            refused_as_rows_only(&e, &format!("{} {how}", server.name));
            assert_eq!(ours(server), Vec::<String>::new(), "{} {how}: no database was made", server.name);
        }
    }
}

/// A file that begins with the line dbee's INSERT writer writes is named as dbee's, with the
/// engine it came from: it fits a connection of that engine only.
#[test]
fn a_dbee_rows_file_is_named_as_dbee_s_and_fits_its_engine() {
    require_testdb!();
    let mut s = on(pg14());
    let pg = file(&s, "pg_rows.sql");
    std::fs::write(&pg, "-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"a\") VALUES\n  (CAST('1' AS integer));\n").unwrap();
    let f = facts(&mut s, &pg);
    assert_eq!(
        (&f["madeBy"]["tool"], &f["source"]["engine"], &f["dataOnly"], &f["fits"]),
        (&json!("dbee"), &json!("PostgreSQL"), &json!(true), &json!(true)),
        "{f}"
    );
    let my = file(&s, "my_rows.sql");
    std::fs::write(&my, "-- dbee rows export (MySQL)\nSET time_zone = '+00:00';\nINSERT INTO `t` (`a`) VALUES\n  (1);\n").unwrap();
    let f = facts(&mut s, &my);
    assert_eq!((&f["madeBy"]["tool"], &f["source"]["engine"], &f["fits"]), (&json!("dbee"), &json!("MySQL"), &json!(false)), "{f}");
    assert_eq!(f["why"]["code"], "otherEngine", "{f}");
    assert!(f["why"]["message"].as_str().unwrap().contains("rows dbee exported from MySQL"), "{f}");
}

// ---- an archive, through pg_restore -f - --------------------------------------------------------

/// A whole archive of the seeded database into a new one: `pg_restore` writes it as SQL, dbee's
/// executor runs it; every table and every row, and the result names the `pg_restore` that ran.
#[test]
fn an_archive_imports_into_a_new_database() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let path = file(&s, "whole.dump");
        export(&mut s, &path, json!({ "format": "archive" }));
        let (name, _one, _drop) = new_database(server);
        let done = s
            .run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["tool"]["tool"], "pg_restore", "{done}");
        assert!(done["tool"]["path"].as_str().unwrap().ends_with("pg_restore"), "{done}");
        let tables = "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'shop' AND c.relkind IN ('r', 'p', 'v', 'm')";
        assert_eq!(psql_on(server, &name, tables), psql_on(server, "dbee", tables), "{}", server.name);
        let rows = "SELECT (SELECT count(*) FROM shop.orders) || '/' || (SELECT count(*) FROM shop.customers)";
        assert_eq!(psql_on(server, &name, rows), psql_on(server, "dbee", rows), "{}", server.name);
    }
}

/// A new database whose name reads like a connection string is made and filled under that very
/// name: the import's own connection takes it as a name, and `pg_restore -f -` never connects.
#[test]
fn a_database_named_like_a_conninfo_is_a_name() {
    require_testdb!();
    let server = pg14();
    let mut s = on(server);
    let path = file(&s, "named.dump");
    export(&mut s, &path, json!({ "format": "archive" }));
    let (base, _one, _drop) = new_database(server);
    for name in [format!("{base} dbname=postgres"), format!("{base}=postgresql://127.0.0.1/postgres")] {
        let _gone = DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
        s.run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
            .unwrap_or_else(|e| panic!("{name}: {e} [{}] {}", e.code(), e.data()));
        let q = "SELECT count(*) FROM shop.orders";
        assert_eq!(psql_on(server, &name, q), psql_on(server, "dbee", q), "{name}");
        let shop = "SELECT count(*) FROM pg_namespace WHERE nspname = 'shop'";
        assert_eq!(psql_on(server, "postgres", shop), "0", "{name}: nothing went into postgres");
    }
}

/// A folder of stub `pg_dump` and `pg_restore` 18.1: each answers `--version`, and otherwise runs
/// `script`; `pg_restore`'s mode is `restore_mode`. Each run's name goes into `ran.log` there.
fn stub_set(script: &str, restore_mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique("restore"));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("ran.log");
    for tool in ["pg_dump", "pg_restore"] {
        let body = format!(
            "#!/bin/sh\necho \"$0 $1\" >> '{}'\nif [ \"$1\" = --version ]; then echo '{tool} (PostgreSQL) 18.1'; exit 0; fi\n{script}",
            log.display()
        );
        let part = dir.join(format!("{tool}.part"));
        std::fs::write(&part, body).unwrap();
        let mode = if tool == "pg_restore" { restore_mode } else { 0o755 };
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::rename(&part, dir.join(tool)).unwrap();
    }
    dir
}

/// A session that looks for tools only in `tools`, connected to `server`, and a copy of a real
/// archive of the seeded database in its home (the home is kept for the session's life).
fn with_stub_tools(server: &'static Server, tools: PathBuf) -> (TestSession, PathBuf, dbee_testkit::TempHome) {
    let mut s = on(server);
    let real = file(&s, "real.dump");
    export(&mut s, &real, json!({ "format": "archive" }));
    let home = dbee_testkit::temp_home(None, None);
    let mut s = common::session_adjusted(|o| {
        o.allowed_targets = Some(vec![("127.0.0.1".into(), server.port)]);
        o.allowed_dirs = Some(vec![home.home.clone()]);
    });
    s.set_tool_dirs(vec![tools]);
    let id = save(&mut s, server_config(server), Some(pw()));
    open(&mut s, json!({ "id": id }));
    let path = home.home.join("x.dump");
    std::fs::copy(&real, &path).unwrap();
    (s, path, home)
}

/// A `pg_restore` that writes a whole dump and then fails has nothing committed: the import
/// answers `toolFailed` with the tool's first error line, and the new database is gone.
#[test]
fn a_failing_pg_restore_commits_nothing() {
    require_testdb!();
    let server = pg14();
    let script = format!(
        "env > \"$(dirname \"$0\")/env.log\"\ncat <<'DUMP'\n{PG_HEAD}CREATE TABLE public.made (a int);\n{PG_END}DUMP\necho 'pg_restore: error: could not read from input file: end of file' >&2\nexit 1\n"
    );
    let tools = stub_set(&script, 0o755);
    let (mut s, path, _home) = with_stub_tools(server, tools.clone());
    let (name, _one, _drop) = new_database(server);
    let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
    assert_eq!(e.code(), "toolFailed", "{e} {}", e.data());
    assert_eq!((&e.data()["tool"], &e.data()["exit"]), (&json!("pg_restore"), &json!(1)), "{}", e.data());
    assert!(e.data()["firstLine"].as_str().unwrap().contains("could not read from input file"), "{}", e.data());
    assert_eq!(ours(server), Vec::<String>::new(), "the new database was dropped");
    // pg_restore runs with an environment built from nothing: no PG… variable, no HOME, no PATH
    // (the shell running the stub adds its own PWD, and perhaps SHLVL and `_`).
    let env = std::fs::read_to_string(tools.join("env.log")).unwrap();
    let mut names: Vec<&str> =
        env.lines().filter_map(|l| l.split_once('=').map(|(n, _)| n)).filter(|n| !matches!(*n, "PWD" | "OLDPWD" | "SHLVL" | "_")).collect();
    names.sort_unstable();
    assert_eq!(names, ["LANG", "LC_ALL"], "{env}");
}

/// A cancel while `pg_restore` still writes: the tool is stopped, what ran is rolled back, the new
/// database dropped, and the answer is `cancelled` (the tool's end is the cancel's doing).
#[test]
fn a_cancel_during_pg_restore_answers_cancelled() {
    require_testdb!();
    let server = pg14();
    let script = format!("cat <<'DUMP'\n{PG_HEAD}CREATE TABLE public.made (a int);\nDUMP\nexec sleep 60\n");
    let (mut s, path, _home) = with_stub_tools(server, stub_set(&script, 0o755));
    let (name, _one, _drop) = new_database(server);
    let job = match s.execute("database.import", json!({ "path": path, "into": "new", "name": name })) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ours(server).contains(&name) {
        assert!(std::time::Instant::now() < deadline, "the new database was never made");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    let asked = std::time::Instant::now();
    s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
    assert!(asked.elapsed() < std::time::Duration::from_secs(10), "the cancel waited for the tool: {:?}", asked.elapsed());
    assert_eq!(ours(server), Vec::<String>::new(), "the new database was dropped");
    assert_eq!(s.inspect()["transfers"], json!([]));
}

/// What `pg_restore` writes goes through the allowlist as a plain file does: a stub that writes a
/// dump holding an INSERT into a catalog is refused as `dumpRefused`, and no database is left.
#[test]
fn pg_restore_s_output_goes_through_the_allowlist() {
    require_testdb!();
    let server = pg14();
    let script = format!(
        "cat <<'DUMP'\n{PG_HEAD}CREATE TABLE public.made (a int);\nINSERT INTO pg_catalog.pg_authid (rolname) VALUES ('m4b_evil');\n{PG_END}DUMP\n"
    );
    let (mut s, path, _home) = with_stub_tools(server, stub_set(&script, 0o755));
    let (name, _one, _drop) = new_database(server);
    let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
    assert_eq!(e.code(), "dumpRefused", "{e} {}", e.data());
    assert!(e.data()["statement"].as_str().is_some_and(|st| st.contains("pg_authid")), "{}", e.data());
    assert_eq!(ours(server), Vec::<String>::new(), "the new database was dropped");
    assert_eq!(dbee_testkit::psql(server, "SELECT count(*) FROM pg_roles WHERE rolname = 'm4b_evil'").unwrap().trim(), "0");
}

/// An archive is handed to `pg_restore` by its absolute path only: named relatively (also by a
/// name beginning with `-`, which the tool would read as an option) it is refused before the
/// tool runs it, and no database is left.
#[test]
fn an_archive_named_by_a_relative_path_never_reaches_pg_restore() {
    require_testdb!();
    let server = pg14();
    let tools = stub_set("echo ran >> \"$(dirname \"$0\")/restore.log\"\nexit 1\n", 0o755);
    let mut s = on(server);
    let real = file(&s, "real.dump");
    export(&mut s, &real, json!({ "format": "archive" }));
    s.set_tool_dirs(vec![tools.clone()]);
    let cwd = std::env::current_dir().unwrap();
    let up = "../".repeat(cwd.components().count().saturating_sub(1));
    let relative = PathBuf::from(up).join(real.strip_prefix("/").unwrap());
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let dashed = cwd.join("-m4b-archive.dump");
    std::fs::copy(&real, &dashed).unwrap();
    let _gone = Gone(dashed);
    for path in [relative, PathBuf::from("-m4b-archive.dump")] {
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
        assert!(e.to_string().contains("absolute path"), "{}: {e} [{}] {}", path.display(), e.code(), e.data());
        assert!(!tools.join("restore.log").exists(), "{}: pg_restore ran", path.display());
        assert_eq!(ours(server), Vec::<String>::new(), "{}", path.display());
    }
}

/// A `pg_restore` another user could have replaced (writable by others) is never run, not even
/// for its version: the import answers that no usable tool was found, names why, and makes no
/// database.
#[test]
fn a_pg_restore_writable_by_others_is_not_run() {
    require_testdb!();
    let server = pg14();
    let tools = stub_set("exit 1\n", 0o757);
    let (mut s, path, _home) = with_stub_tools(server, tools.clone());
    let (name, _one, _drop) = new_database(server);
    let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
    assert_eq!(e.code(), "toolMissing", "{e} {}", e.data());
    assert!(e.to_string().ends_with("it is needed to import this file."), "{e}");
    let data = e.data().to_string();
    assert!(data.contains("notTrusted") && data.contains("writable by others"), "{data}");
    let ran = std::fs::read_to_string(tools.join("ran.log")).unwrap_or_default();
    assert_eq!(ran, "", "a tool of the untrusted set ran");
    assert_eq!(ours(server), Vec::<String>::new());
}

/// A set whose `pg_restore` is older than its `pg_dump` says (only `pg_dump` is asked for its
/// version): an archive of format 1.16 (pg_dump 17 and newer) goes to `pg_restore` 14, which
/// cannot read it. The import answers `toolFailed` with that tool's own first error line, and
/// leaves no database.
#[test]
fn an_older_pg_restore_beside_a_newer_pg_dump_fails_in_its_own_words() {
    require_testdb!();
    let server = pgnew();
    let set = found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, 14);
    let set = require_tool!(set, "pg_restore 14");
    let tools = stub_set("exit 1\n", 0o755);
    std::fs::remove_file(tools.join("pg_restore")).unwrap();
    // A copy: an isolated run takes only tools that lie in its own folders.
    std::fs::copy(set.restore_program().unwrap(), tools.join("pg_restore")).unwrap();
    let (mut s, path, _home) = with_stub_tools(server, tools);
    let (name, _one, _drop) = new_database(server);
    let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
    assert_eq!(e.code(), "toolFailed", "{e} {}", e.data());
    assert_eq!(e.data()["tool"], "pg_restore", "{}", e.data());
    assert!(e.data()["firstLine"].as_str().unwrap().contains("unsupported version"), "{}", e.data());
    assert_eq!(ours(server), Vec::<String>::new());
}

/// A routine named `begin` (written unquoted by pg_dump), one returning a type named `begin` and
/// one whose body is `RETURN begin`, and a rule of two actions (in brackets, with a `;` between
/// them) are each one statement, as the server reads them: plain and as an archive, on pg14 and
/// the newest, they import into a new database and work there.
#[test]
fn a_routine_named_begin_and_a_rule_of_two_actions_import() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE TABLE sc.t (a int)",
            "CREATE TABLE sc.u (a int)",
            "CREATE TABLE sc.v (a int)",
            "CREATE TYPE sc.begin AS (a int)",
            "CREATE FUNCTION sc.begin() RETURNS int LANGUAGE sql AS 'SELECT 7'",
            "CREATE FUNCTION sc.made() RETURNS sc.begin LANGUAGE sql AS 'SELECT ROW(8)::sc.begin'",
            "CREATE FUNCTION sc.back(begin int) RETURNS int LANGUAGE sql RETURN begin",
            "CREATE PROCEDURE sc.end(x int) LANGUAGE sql BEGIN ATOMIC INSERT INTO sc.v VALUES (x); END",
            "CREATE RULE two AS ON INSERT TO sc.t DO INSTEAD (INSERT INTO sc.u VALUES (new.a); INSERT INTO sc.v VALUES (new.a + 1))",
        ]
        .map(String::from);
        let (mut s, _source, _gone) = source_database(server, &setup);
        for format in ["sql", "archive"] {
            let path = file(&s, &format!("split.{format}"));
            export(&mut s, &path, json!({ "format": format }));
            let (name, _one, _drop) = new_database(server);
            s.run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
                .unwrap_or_else(|e| panic!("{} {format}: {e} [{}] {}", server.name, e.code(), e.data()));
            let got = psql_on(server, &name, "SELECT sc.begin() || '/' || (sc.made()).a || '/' || sc.back(9)");
            assert_eq!(got, "7/8/9", "{} {format}", server.name);
            psql_on(server, &name, "CALL sc.end(1)");
            psql_on(server, &name, "INSERT INTO sc.t VALUES (10)");
            let rows =
                "SELECT (SELECT string_agg(a::text, ',' ORDER BY a) FROM sc.u) || '/' || (SELECT string_agg(a::text, ',' ORDER BY a) FROM sc.v)";
            assert_eq!(psql_on(server, &name, rows), "10/1,11", "{} {format}", server.name);
        }
    }
}

/// An import into a new database whose name is taken changes nothing of the database that has
/// it: the server refuses the `CREATE DATABASE`, which is also the only check of the name (no
/// earlier one can go stale), and the cleanup drops only a database the import made. The
/// database keeps its table and rows. On SQLite the same for a file that exists.
#[test]
fn an_import_into_a_name_already_taken_changes_nothing() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE TABLE kept (a int)", "INSERT INTO kept VALUES (1), (2)"].map(String::from);
        let (mut s, taken, _gone) = source_database(server, &setup);
        let path = file(&s, "whole.sql");
        export(&mut s, &path, json!({ "format": "sql" }));
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": taken }));
        assert!(e.to_string().contains("already exists"), "{}: {e} [{}] {}", server.name, e.code(), e.data());
        assert_eq!(psql_on(server, &taken, "SELECT string_agg(a::text, ',' ORDER BY a) FROM kept"), "1,2", "{}", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
    let t = target(Kind::Sqlite);
    let mut s = connected_to(&t);
    let path = file(&s, "whole.sqlite.sql");
    export(&mut s, &path, json!({}));
    let into = file(&s, "taken.db");
    std::fs::write(&into, b"someone else's file").unwrap();
    let e = import_err(&mut s, json!({ "path": path, "into": "new", "file": into }));
    assert!(e.to_string().contains("taken.db"), "{e} [{}] {}", e.code(), e.data());
    assert_eq!(std::fs::read(&into).unwrap(), b"someone else's file");
}

// ---- SQL-standard bodies -----------------------------------------------------------------------

/// A database of the test's own on `server`, `m4_src_<unique>` (never a seed database, which
/// every test reads), made by running `setup` in it one statement at a time, with a guard that
/// drops it; and a session connected to it.
fn source_database(server: &'static Server, setup: &[String]) -> (TestSession, String, DropAtEnd<'static>) {
    let name = dbee_testkit::unique("m4_src");
    let guard = DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\"")).unwrap_or_else(|e| panic!("{}: {e}", server.name));
    for sql in setup {
        psql_on(server, &name, sql);
    }
    let mut s = session();
    let mut config = server_config(server);
    config.database = name.clone();
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    (s, name, guard)
}

/// Functions and procedures with an SQL-standard body (`BEGIN ATOMIC … END`, PostgreSQL 14 and
/// newer), as pg_dump writes them, import into a new database and run there: a `CASE` inside, a
/// second statement inside, a string holding `END;`; plain and as an archive.
#[test]
fn sql_standard_bodies_import_and_run() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc".to_owned(),
            "CREATE TABLE sc.t (a int, note text)".to_owned(),
            "CREATE FUNCTION sc.f(x int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT CASE WHEN x > 0 THEN x + 1 ELSE 0 END; END".to_owned(),
            "CREATE PROCEDURE sc.p(x int) LANGUAGE sql BEGIN ATOMIC INSERT INTO sc.t VALUES (x, 'END;'); INSERT INTO sc.t VALUES (CASE x WHEN 1 THEN 10 ELSE 20 END, 'two'); END".to_owned(),
        ];
        let (mut s, _source, _gone) = source_database(server, &setup);
        for format in ["sql", "archive"] {
            let path = file(&s, &format!("atomic.{format}"));
            export(&mut s, &path, json!({ "format": format }));
            let (name, _one, _drop) = new_database(server);
            s.run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
                .unwrap_or_else(|e| panic!("{} {format}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(psql_on(server, &name, "SELECT sc.f(2)"), "3", "{} {format}", server.name);
            psql_on(server, &name, "CALL sc.p(1)");
            let rows = "SELECT string_agg(a || ':' || note, ',' ORDER BY a) FROM sc.t";
            assert_eq!(psql_on(server, &name, rows), "1:END;,10:two", "{} {format}", server.name);
        }
    }
}

/// A function whose SQL-standard body holds 250,000 statements (about 2.5 MiB as pg_dump writes
/// it), after half a million comment lines before its statement: `database.inspectFile` reads the file and the import
/// makes the function, which runs.
#[test]
fn a_long_sql_standard_body_imports_after_many_comment_lines() {
    require_testdb!();
    let server = pg14();
    let setup = [format!("CREATE FUNCTION public.a2() RETURNS int LANGUAGE sql BEGIN ATOMIC {} SELECT 7; END", "SELECT 1;\n".repeat(250_000))];
    let (mut s, _source, _gone) = source_database(server, &setup);
    // A slow machine takes minutes over this file's export, inspection and import alike.
    let long = std::time::Duration::from_secs(300);
    let dumped = file(&s, "atomic_long.sql");
    export_within(&mut s, &dumped, json!({ "format": "sql" }), long);
    let text = std::fs::read_to_string(&dumped).unwrap();
    let path = file(&s, "atomic_long_commented.sql");
    // After pg_dump's own head, which says which tool made the file.
    let commented = text.replacen("CREATE FUNCTION", &format!("{}CREATE FUNCTION", "-- a licence line\n".repeat(500_000)), 1);
    assert!(commented.len() > text.len());
    std::fs::write(&path, commented).unwrap();
    s.run_blocking("database.inspectFile", json!({ "path": path }), long).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    let (name, _drop, _one) = new_database(server);
    s.run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), long)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(psql_on(server, &name, "SELECT public.a2()"), "7");
}

// ---- replacing the rows of tables from a file of rows -------------------------------------------

/// Every row of `table` on `db`, as text, in one line: what a replace is compared by.
fn rows_of(server: &Server, db: &str, table: &str) -> String {
    psql_on(server, db, &format!("SELECT coalesce(string_agg(x::text, ' | ' ORDER BY x::text), '') FROM {table} x"))
}

/// Schema `sc`'s catalog on `db`, in one line: its relations with their kinds and grants, its
/// constraints, its indexes, its sequences' values and its triggers (a foreign key's own
/// triggers are named by the key's number, which a key added again changes: the key itself is
/// compared).
fn catalog_of(server: &Server, db: &str) -> String {
    psql_on(
        server,
        db,
        "SELECT concat_ws(' / ', \
           (SELECT string_agg(c.relname::text || ':' || c.relkind::text || ':' || coalesce(c.relacl::text, '-') || ':' || c.relowner::regrole::text, ',' ORDER BY c.relname) \
              FROM pg_class c WHERE c.relnamespace = 'sc'::regnamespace), \
           (SELECT string_agg(conname::text || ':' || pg_get_constraintdef(oid), ',' ORDER BY conname) FROM pg_constraint WHERE connamespace = 'sc'::regnamespace), \
           (SELECT string_agg(indexname::text || ':' || indexdef, ',' ORDER BY indexname) FROM pg_indexes WHERE schemaname = 'sc'), \
           (SELECT string_agg(sequencename::text || ':' || coalesce(last_value::text, 'unset'), ',' ORDER BY sequencename) FROM pg_sequences WHERE schemaname = 'sc'), \
           (SELECT string_agg(tgname::text || ':' || tgenabled::text, ',' ORDER BY tgname) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid WHERE c.relnamespace = 'sc'::regnamespace AND NOT t.tgisinternal))",
    )
}

const REPLACE_SETUP: [&str; 9] = [
    "CREATE SCHEMA sc",
    "CREATE TABLE sc.t (id int PRIMARY KEY, b text, c timestamptz, d numeric(5,2), e bytea, f int[], g boolean, h jsonb, i interval, j varchar(20)[])",
    "CREATE TABLE sc.\"Odd Name\" (\"a b\" text, \"Ü\" int)",
    "CREATE TABLE sc.\"x\"\"; DROP TABLE sc.t; --\" (\"y\"\"; --\" text, n serial)",
    "INSERT INTO sc.t VALUES (1, E'it''s; DROP TABLE sc.t; --', '2026-12-06 05:00:00.123+05:45', -1.5, '\\x00ff5c27', '{1,NULL,3}', true, '{\"k\": \"v;\\\"q\"}', '1 day 02:00', '{\"a,b\",\"c\"}'), (2, E'back\\\\slash\\nline 😀', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
    "INSERT INTO sc.\"Odd Name\" VALUES ('$v$ $$ '' \"', 7), (NULL, NULL)",
    "INSERT INTO sc.\"x\"\"; DROP TABLE sc.t; --\" (\"y\"\"; --\") VALUES (E'\\\\.\\n\\\\.'), ('-- dbee rows export complete')",
    "CREATE TABLE sc.other (x int)",
    "GRANT SELECT ON sc.t TO PUBLIC",
];

/// The tables of [`REPLACE_SETUP`] that the files fill, as `rows_of` names them.
const FILLED: [&str; 3] = ["sc.t", "sc.\"Odd Name\"", "sc.\"x\"\"; DROP TABLE sc.t; --\""];

/// dbee's own rows files go back into the tables they came from: each table exported as SQL by
/// `schema.exportTables` (hostile names and values; one file gzipped), its rows changed, and each
/// file imported with `into: "replace"` into the open database: every table holds exactly the
/// exported rows again, other tables and the catalog untouched. Then the same with the real
/// `pg_dump --data-only` of the schema.
#[test]
fn own_rows_files_replace_the_rows_of_their_tables() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &REPLACE_SETUP.map(String::from));
        psql_on(server, &src, "INSERT INTO sc.other VALUES (5)");
        let all = || FILLED.map(|t| rows_of(server, &src, t));
        let before = all();
        let mut files = rows_export(&mut s, "sc", &["Odd Name", "t", "x\"; DROP TABLE sc.t; --"]);
        assert_eq!(files.len(), 3, "{files:?}");
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap();
            assert!(text.starts_with("-- dbee rows export (PostgreSQL)\n") && text.ends_with("-- dbee rows export complete\n"), "{text}");
        }
        let gz = gzipped(&files[0]);
        files[0] = gz;
        let change = |server: &Server| {
            psql_on(server, &src, "UPDATE sc.t SET b = 'changed'");
            psql_on(server, &src, "INSERT INTO sc.t (id) VALUES (99)");
            psql_on(server, &src, "DELETE FROM sc.\"Odd Name\"");
            psql_on(server, &src, "INSERT INTO sc.\"x\"\"; DROP TABLE sc.t; --\" (\"y\"\"; --\") VALUES ('new')");
            psql_on(server, &src, "INSERT INTO sc.other VALUES (6)");
        };
        change(server);
        // A file of rows sets no sequence: the catalog is compared with the one after the change.
        let (other, catalog) = (rows_of(server, &src, "sc.other"), catalog_of(server, &src));
        for f in &files {
            let done = import(&mut s, json!({ "path": f, "into": "replace", "schema": "sc" }))
                .unwrap_or_else(|e| panic!("{} {}: {e} [{}] {}", server.name, f.display(), e.code(), e.data()));
            assert_eq!((&done["into"], &done["schema"]), (&json!("replace"), &json!("sc")), "{done}");
            assert_eq!(done["tables"].as_array().map(Vec::len), Some(1), "{done}");
        }
        assert_eq!(all(), before, "{}: the files' rows", server.name);
        assert_eq!(rows_of(server, &src, "sc.other"), other, "{}: a table no file fills", server.name);
        assert_eq!(catalog_of(server, &src), catalog, "{}", server.name);

        // pg_dump's own file of the schema's rows, with its sequence's value.
        let path = file(&s, &format!("data-{}.sql", server.name));
        pg_dump_data_only(server, &src, &path, &["--schema=sc"]);
        let (before, other_before, catalog) = (all(), rows_of(server, &src, "sc.other"), catalog_of(server, &src));
        change(server);
        psql_on(server, &src, "SELECT setval('sc.\"x\"\"; DROP TABLE sc.t; --_n_seq\"', 500)");
        let done = import(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }))
            .unwrap_or_else(|e| panic!("{} pg_dump: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["tables"].as_array().map(Vec::len), Some(4), "{done}");
        assert_eq!((all(), rows_of(server, &src, "sc.other")), (before, other_before), "{}: pg_dump --data-only", server.name);
        assert_eq!(catalog_of(server, &src), catalog, "{}: the sequence is back", server.name);
    }
}

/// A replace changes the database all or nothing: a file whose last row fails (after a sequence
/// value it sets), a file refused before anything runs (another schema, a `pg_` name, a table the
/// schema lacks, a value the server would compute, a second statement, `COPY … FROM PROGRAM`, no
/// last line, a table another table's foreign key references, a file of a whole dump) each leave
/// every table and the catalog exactly as they were.
#[test]
fn a_failed_or_refused_replace_leaves_every_table_as_it_was() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        failed_or_refused_replaces_on(server);
    }
}

/// The connection's replace marker: `None` once no replace runs.
fn replacing(s: &TestSession) -> Option<String> {
    s.state().connection(dbee_engine::Which::Active).and_then(|c| c.replacing.as_ref().map(|(_, db)| db.clone()))
}

fn failed_or_refused_replaces_on(server: &'static Server) {
    let mut setup = REPLACE_SETUP.map(String::from).to_vec();
    for sql in [
        "CREATE TABLE sc.p (id int PRIMARY KEY)",
        "CREATE TABLE sc.child (id int REFERENCES sc.p (id))",
        "INSERT INTO sc.p VALUES (1)",
        "INSERT INTO sc.child VALUES (1)",
        "CREATE TABLE sc.later (id int PRIMARY KEY, p int REFERENCES sc.p (id) DEFERRABLE INITIALLY DEFERRED)",
    ] {
        setup.push(sql.to_owned());
    }
    let (mut s, src, _gone) = source_database(server, &setup);
    let all = || ["sc.t", "sc.\"Odd Name\"", "sc.other", "sc.p", "sc.child", "sc.later"].map(|t| rows_of(server, &src, t));
    let (before, catalog) = (all(), catalog_of(server, &src));
    let head = "-- dbee rows export (PostgreSQL)\n";
    let end = "-- dbee rows export complete\n";
    let seq = "SELECT pg_catalog.setval('sc.\"x\"\"; DROP TABLE sc.t; --_n_seq\"', 77, true);\n";
    let pg_end = "\n--\n-- PostgreSQL database dump complete\n--\n\n";
    let cases: Vec<(&str, String)> = vec![
        (
            "server",
            format!(
                "{head}{seq}INSERT INTO \"t\" (\"id\", \"b\") VALUES\n  (CAST('10' AS integer), CAST('a' AS text));\nINSERT INTO \"t\" (\"id\") VALUES\n  (CAST('10' AS integer));\n{end}"
            ),
        ),
        // A deferred key that the new rows break fails at the end, after the sequence's value.
        ("server", format!("{head}{seq}INSERT INTO \"later\" (\"id\", \"p\") VALUES\n  (CAST('1' AS integer), CAST('5' AS integer));\n{end}")),
        ("replaceRefused", format!("{head}INSERT INTO public.t (id) VALUES (1);\n{end}")),
        ("replaceRefused", format!("{head}INSERT INTO \"pg_authid\" (\"rolname\") VALUES ('x');\n{end}")),
        ("replaceRefused", format!("{head}INSERT INTO \"no_such\" (\"a\") VALUES (1);\n{end}")),
        (
            "dumpRefused",
            format!("{head}INSERT INTO \"t\" (\"id\", \"b\") VALUES (CAST('11' AS integer), pg_catalog.pg_read_file('/etc/hostname'));\n{end}"),
        ),
        ("dumpRefused", format!("{head}INSERT INTO \"t\" (\"id\") VALUES ((SELECT 12));\n{end}")),
        ("dumpRefused", format!("{head}INSERT INTO \"t\" (\"id\") VALUES (13);\nDELETE FROM \"other\";\n{end}")),
        ("dumpRefused", format!("{head}COPY \"t\" (\"id\") FROM PROGRAM 'echo 14';\n{end}")),
        ("replaceRefused", format!("{head}{seq}SELECT pg_catalog.setval('public.s', 1, true);\nINSERT INTO \"t\" (\"id\") VALUES (16);\n{end}")),
        ("dumpIncomplete", format!("{head}INSERT INTO \"t\" (\"id\") VALUES (15);\n")),
        ("replaceRefused", format!("{head}INSERT INTO \"p\" (\"id\") VALUES (1);\n{end}")),
        ("badParams", format!("--\n-- PostgreSQL database dump\n--\n\nCREATE TABLE sc.n (a int);\nINSERT INTO sc.n VALUES (1);\n{pg_end}")),
    ];
    for (i, (code, text)) in cases.iter().enumerate() {
        let path = file(&s, &format!("bad{i}.sql"));
        std::fs::write(&path, text).unwrap();
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
        assert_eq!(e.code(), *code, "{} case {i}: {e} {}", server.name, e.data());
        assert_eq!(all(), before, "{} case {i} changed a table", server.name);
        assert_eq!(catalog_of(server, &src), catalog, "{} case {i} changed the catalog", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]), "{} case {i}", server.name);
        assert_eq!(replacing(&s), None, "{} case {i}: the replace marker outlived its job", server.name);
    }
}

/// A plain file of `pg_dump --data-only`'s shape filling `table` (columns `a bigint, b text`)
/// with `rows` rows by COPY.
fn copy_file(path: &Path, table: &str, rows: u64) {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    writeln!(f, "{PG_HEAD}COPY {table} (a, b) FROM stdin;").unwrap();
    for i in 0..rows {
        writeln!(f, "{i}\tnew {i}").unwrap();
    }
    write!(f, "\\.\n{PG_END}").unwrap();
}

/// Waits until the import's session on `db` runs a statement starting with `head`; its pid.
fn running(server: &Server, db: &str, head: &str) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let sql = format!(
        "SELECT pid FROM pg_stat_activity WHERE datname = '{db}' AND state = 'active' AND pid <> pg_backend_pid() AND starts_with(query, '{head}')"
    );
    loop {
        let pid = psql_on(server, db, &sql);
        if !pid.is_empty() {
            return pid;
        }
        assert!(std::time::Instant::now() < deadline, "{}: no statement starting {head} ran", server.name);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A cancel, and a connection the server ends (`pg_terminate_backend` from another session),
/// while the replace deletes the old rows and while it copies the new ones: each leaves every row
/// and the catalog as they were, and the connection free for the next import.
#[test]
fn a_cancel_or_a_lost_connection_during_a_replace_changes_nothing() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc".to_owned(),
            "CREATE TABLE sc.big (a bigint PRIMARY KEY, b text)".to_owned(),
            "INSERT INTO sc.big SELECT g, 'old ' || g FROM generate_series(1, 2000000) g".to_owned(),
            "CREATE TABLE sc.n (id serial PRIMARY KEY)".to_owned(),
            "INSERT INTO sc.n DEFAULT VALUES".to_owned(),
        ];
        let (mut s, src, _gone) = source_database(server, &setup);
        let count = || psql_on(server, &src, "SELECT count(*) || ':' || sum(a) || ':' || max(b) FROM sc.big");
        let (before, catalog) = (count(), catalog_of(server, &src));
        let path = file(&s, "big.sql");
        copy_file(&path, "sc.big", 3_000_000);
        for (when, how) in [("DELETE", "cancel"), ("DELETE", "terminate"), ("COPY", "cancel"), ("COPY", "terminate")] {
            let job = match execute_import(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" })) {
                Ok(dbee_engine::Outcome::Started(job)) => job,
                other => panic!("not started: {other:?}"),
            };
            let pid = running(server, &src, when);
            if how == "cancel" {
                s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
            } else {
                assert_eq!(psql_on(server, &src, &format!("SELECT pg_terminate_backend({pid})")), "t");
            }
            let e = s.wait(job, T).unwrap_err();
            let codes: &[&str] = if how == "cancel" { &["cancelled"] } else { &["connectionLost", "server"] };
            assert!(codes.contains(&e.code()), "{} {how} during {when}: {e} [{}] {}", server.name, e.code(), e.data());
            assert_eq!(count(), before, "{} {how} during {when}: the rows", server.name);
            assert_eq!(catalog_of(server, &src), catalog, "{} {how} during {when}: the catalog", server.name);
            assert_eq!(s.inspect()["transfers"], json!([]));
            assert_eq!(replacing(&s), None, "{} {how} during {when}", server.name);
        }
    }
}

/// A table with row security that hides rows, and with a user's trigger on insert and delete:
/// the replace sets every row (the policy hides none from it: the login is a superuser, and row
/// security is off for the run, so a policy that would hide rows fails the import instead), and
/// the trigger runs for each row deleted and inserted, as it does for pg_dump's own restore.
#[test]
fn row_security_and_triggers_on_a_replaced_table() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE TABLE sc.r (id int PRIMARY KEY, b text)",
            "CREATE TABLE sc.audit (what text, id int)",
            "CREATE FUNCTION sc.log() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN IF TG_OP = 'DELETE' THEN INSERT INTO sc.audit VALUES (TG_OP, OLD.id); RETURN OLD; END IF; INSERT INTO sc.audit VALUES (TG_OP, NEW.id); RETURN NEW; END$$",
            "CREATE TRIGGER logged AFTER INSERT OR DELETE ON sc.r FOR EACH ROW EXECUTE FUNCTION sc.log()",
            "INSERT INTO sc.r VALUES (1, 'one'), (2, 'two'), (3, 'three')",
            "ALTER TABLE sc.r ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE sc.r FORCE ROW LEVEL SECURITY",
            "CREATE POLICY first_only ON sc.r USING (id = 1)",
        ]
        .map(String::from);
        let (mut s, src, _gone) = source_database(server, &setup);
        let files = rows_export(&mut s, "sc", &["r"]);
        psql_on(server, &src, "INSERT INTO sc.r VALUES (4, 'four')");
        psql_on(server, &src, "DELETE FROM sc.audit");
        let catalog = catalog_of(server, &src);
        // Said before the replace runs: what it empties, and what of the user's runs as it does.
        let f = s.run_blocking("database.inspectFile", json!({ "path": files[0], "schema": "sc" }), T).unwrap();
        let mut said = f["replaces"].clone();
        let token = said.as_object_mut().and_then(|r| r.remove("token"));
        assert!(token.as_ref().and_then(Json::as_str).is_some_and(|t| t.len() == 16), "{}: {f}", server.name);
        let stamp = said.as_object_mut().and_then(|r| r.remove("file"));
        assert!(stamp.as_ref().is_some_and(|s| s["hash"].as_str().is_some_and(|h| h.len() == 16)), "{}: {f}", server.name);
        assert_eq!(
            said,
            json!({
                "schema": "sc", "tables": ["r"], "rowsOf": ["sc.r"],
                "triggers": [{ "table": "sc.r", "name": "logged" }], "triggerCount": 1,
                "rules": [], "ruleCount": 0,
                "policies": [{ "table": "sc.r", "name": "first_only" }], "policyCount": 1,
            }),
            "{}: {f}",
            server.name
        );
        let other = s.run_blocking("database.inspectFile", json!({ "path": files[0] }), T).unwrap();
        assert_eq!(other["replaces"]["schema"], "public", "the connection's schema when none is asked: {other}");
        import(&mut s, json!({ "path": files[0], "into": "replace", "schema": "sc" }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(rows_of(server, &src, "sc.r"), "(1,one) | (2,two) | (3,three)", "{}", server.name);
        let audit = "SELECT string_agg(what || id, ',' ORDER BY what, id) FROM sc.audit";
        assert_eq!(psql_on(server, &src, audit), "DELETE1,DELETE2,DELETE3,DELETE4,INSERT1,INSERT2,INSERT3", "{}", server.name);
        assert_eq!(catalog_of(server, &src), catalog, "{}", server.name);
    }
}

/// Tables that reference each other in a circle are replaced together: their keys are set aside
/// for the run and added again, checked, before `COMMIT`; new rows that break one fail the import
/// as `foreignKeyFails`, naming it, and change nothing.
#[test]
fn a_circle_of_foreign_keys_is_replaced_together() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE TABLE sc.a (id int PRIMARY KEY, b_id int)",
            "CREATE TABLE sc.b (id int PRIMARY KEY, a_id int NOT NULL REFERENCES sc.a (id))",
            "ALTER TABLE sc.a ADD CONSTRAINT a_b FOREIGN KEY (b_id) REFERENCES sc.b (id)",
            "INSERT INTO sc.a VALUES (1, NULL), (2, NULL)",
            "INSERT INTO sc.b VALUES (10, 1), (20, 2)",
            "UPDATE sc.a SET b_id = 10 WHERE id = 1",
            "UPDATE sc.a SET b_id = 20 WHERE id = 2",
        ]
        .map(String::from);
        let (mut s, src, _gone) = source_database(server, &setup);
        let files = rows_export(&mut s, "sc", &["a", "b"]);
        let both = || (rows_of(server, &src, "sc.a"), rows_of(server, &src, "sc.b"));
        let before = both();
        psql_on(server, &src, "UPDATE sc.a SET b_id = NULL");
        psql_on(server, &src, "DELETE FROM sc.b WHERE id = 20");
        psql_on(server, &src, "DELETE FROM sc.a WHERE id = 2");
        let catalog = catalog_of(server, &src);
        // One file at a time would leave the other table's rows referencing nothing: dbee's own
        // export writes each table to its own file, so both go in one file here.
        let path = file(&s, "circle.sql");
        let a = std::fs::read_to_string(&files[0]).unwrap();
        let b = std::fs::read_to_string(&files[1]).unwrap();
        let end = "-- dbee rows export complete\n";
        std::fs::write(&path, format!("{}{}", a.strip_suffix(end).unwrap(), b.lines().skip(1).map(|l| format!("{l}\n")).collect::<String>()))
            .unwrap();
        import(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(both(), before, "{}", server.name);
        assert_eq!(catalog_of(server, &src), catalog, "{}: the keys are back as they were", server.name);

        let broken = file(&s, "broken.sql");
        std::fs::write(
            &broken,
            "-- dbee rows export (PostgreSQL)\nINSERT INTO \"a\" (\"id\", \"b_id\") VALUES\n  (CAST('1' AS integer), CAST('99' AS integer));\n\
             INSERT INTO \"b\" (\"id\", \"a_id\") VALUES\n  (CAST('10' AS integer), CAST('1' AS integer));\n-- dbee rows export complete\n",
        )
        .unwrap();
        let e = import_err(&mut s, json!({ "path": broken, "into": "replace", "schema": "sc" }));
        assert_eq!(e.code(), "foreignKeyFails", "{}: {e} {}", server.name, e.data());
        assert_eq!(e.data()["constraint"], "a_b", "{}", e.data());
        assert_eq!(e.data()["table"], "sc.a", "{}", e.data());
        assert_eq!(e.data()["references"], "sc.b", "{}", e.data());
        assert_eq!(e.data()["sample"], json!({ "b_id": "99" }), "{}", e.data());
        assert_eq!(both(), before, "{}", server.name);
        assert_eq!(catalog_of(server, &src), catalog, "{}", server.name);
        assert_eq!(replacing(&s), None);
    }
}

/// `pg_dump --data-only` of a database with a large object writes the object's bytes besides
/// the rows; a replace of rows does not replace large objects, so the file is refused before
/// anything changes, in words that say why and what to do.
#[test]
fn large_objects_in_a_file_of_rows_are_refused_in_words() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE TABLE public.t (a int)", "INSERT INTO public.t VALUES (1)", "SELECT lo_from_bytea(0, 'blob')"].map(String::from);
        let (mut s, src, _gone) = source_database(server, &setup);
        let path = file(&s, &format!("lo-{}.sql", server.name));
        pg_dump_data_only(server, &src, &path, &[]);
        assert!(std::fs::read_to_string(&path).unwrap().contains("lo_open"), "{}: the file holds a large object", server.name);
        psql_on(server, &src, "INSERT INTO public.t VALUES (2)");
        let (rows, objects) = (rows_of(server, &src, "public.t"), psql_on(server, &src, "SELECT count(*) FROM pg_largeobject_metadata"));
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "public" }));
        assert_eq!(e.code(), "dumpRefused", "{}: {e} {}", server.name, e.data());
        assert_eq!(e.data()["why"]["code"], "largeObjects", "{}", e.data());
        assert_eq!(e.data()["whatToDo"]["code"], "leaveOutLargeObjects", "{}", e.data());
        assert!(e.to_string().contains("large object"), "{e}");
        assert_eq!(rows_of(server, &src, "public.t"), rows, "{}", server.name);
        assert_eq!(psql_on(server, &src, "SELECT count(*) FROM pg_largeobject_metadata"), objects);
        assert_eq!(replacing(&s), None);
    }
}

/// A second session on `db` that runs `sqls` and keeps its transaction open until dropped.
struct Holder {
    done: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Holder {
    fn new(server: &'static Server, db: &str, sqls: &[&str]) -> Holder {
        Holder::ending(server, db, sqls, "ROLLBACK")
    }

    /// A session on `db` that runs `sqls` and holds what they took until dropped, then runs `end`.
    fn ending(server: &'static Server, db: &str, sqls: &[&str], end: &'static str) -> Holder {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let db = db.to_owned();
        let sqls: Vec<String> = sqls.iter().map(|s| (*s).to_owned()).collect();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let mut c = server_config(server);
                c.database = db;
                let password = pw();
                let target = dbee_driver::Target {
                    config: &c,
                    password: Some(&password),
                    tunnel: None,
                    purpose: dbee_driver::Purpose::Browse,
                    create_file: false,
                    allowed_dirs: None,
                };
                let conn = dbee_drivers::all().for_kind(dbee_config::DbKind::Postgres).unwrap().connect(target).await.unwrap();
                for sql in &sqls {
                    if let Err(e) = conn.run_untyped(sql, dbee_driver::QUERY_LIMITS).await {
                        let _ = ready_tx.send(Err(format!("{sql}: {e}")));
                        return;
                    }
                }
                let _ = ready_tx.send(Ok(()));
                let _ = rx.recv();
                let _ = conn.run_untyped(end, dbee_driver::QUERY_LIMITS).await;
                conn.close().await;
            });
        });
        ready_rx.recv().unwrap().unwrap();
        Holder { done: Some(tx), thread: Some(thread) }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        drop(self.done.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Every sequence of `db` with its `last_value` and `is_called`, in one line.
fn sequences_of(server: &Server, db: &str) -> String {
    let names = psql_on(
        server,
        db,
        "SELECT string_agg(format('%I.%I', schemaname, sequencename), ',' ORDER BY schemaname, sequencename) FROM pg_sequences WHERE schemaname NOT IN ('pg_catalog', 'information_schema')",
    );
    names
        .split(',')
        .filter(|n| !n.is_empty())
        .map(|n| format!("{n}={}", psql_on(server, db, &format!("SELECT last_value || ':' || is_called FROM {n}"))))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The rows of every table of `db` in every schema, but those `except` names (`schema.table`).
fn every_row_but(server: &Server, db: &str, except: &[&str]) -> Vec<String> {
    let names = psql_on(
        server,
        db,
        "SELECT string_agg(format('%I.%I', n.nspname, c.relname), ',' ORDER BY n.nspname, c.relname) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind = 'r' AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%'",
    );
    names
        .split(',')
        .filter(|n| !n.is_empty() && !except.contains(n))
        .map(|n| {
            format!("{n}: {}", psql_on(server, db, &format!("SELECT coalesce(string_agg(x::text, ' | ' ORDER BY x::text), '') FROM ONLY {n} x")))
        })
        .collect()
}

/// A replace sets the sequence values its file names with its rows or not at all: a value past a
/// sequence's maximum, a sequence the schema lacks, a sequence another session holds (the file's
/// own `lock_timeout` is not run in a replace, so the import waits) ended by the user's cancel or
/// by a lost connection: each leaves every sequence's `last_value` and `is_called`, and every row,
/// as they were. A good file sets each sequence exactly as `setval` does, also for a sequence that
/// counts down and one that steps by 5.
#[test]
fn a_replace_sets_its_sequences_with_its_rows_or_not_at_all() {
    require_testdb!();
    let head = "-- dbee rows export (PostgreSQL)\n";
    let end = "-- dbee rows export complete\n";
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE SEQUENCE sc.s1",
            "CREATE SEQUENCE sc.s2 MAXVALUE 10",
            "CREATE SEQUENCE sc.down INCREMENT BY -1",
            "CREATE SEQUENCE sc.five INCREMENT BY 5",
            "CREATE TABLE sc.t (id int)",
            "INSERT INTO sc.t VALUES (1)",
        ]
        .map(String::from);
        let (mut s, src, _gone) = source_database(server, &setup);
        let state = || (sequences_of(server, &src), rows_of(server, &src, "sc.t"), catalog_of(server, &src));
        let before = state();
        let body = |last: &str| format!("{head}INSERT INTO \"t\" (\"id\") VALUES (2);\nSELECT pg_catalog.setval('sc.s1', 500, true);\n{last}{end}");
        // A value past the maximum; a sequence the schema lacks.
        for (i, (last, code)) in
            [("SELECT pg_catalog.setval('sc.s2', 50, true);\n", "server"), ("SELECT pg_catalog.setval('sc.gone', 5, true);\n", "replaceRefused")]
                .iter()
                .enumerate()
        {
            let path = file(&s, &format!("seq{i}.sql"));
            std::fs::write(&path, body(last)).unwrap();
            let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
            assert_eq!(e.code(), *code, "{} case {i}: {e} {}", server.name, e.data());
            assert_eq!(state(), before, "{} case {i}", server.name);
        }
        // Another session holds sc.s2; the file's lock_timeout is not run, so the import waits
        // until the user's cancel, or until its connection is ended. (Nothing reads the
        // sequences while the other session holds one: the read would wait too.)
        let path = file(&s, "seq-held.sql");
        std::fs::write(
            &path,
            body("SET lock_timeout = '1s';\nSELECT pg_catalog.setval('sc.s2', 5, true);\n").replacen(
                head,
                &format!("{head}SET lock_timeout = '1s';\n"),
                1,
            ),
        )
        .unwrap();
        for how in ["cancel", "terminate"] {
            let held = Holder::new(server, &src, &["BEGIN", "ALTER SEQUENCE sc.s2 INCREMENT BY 1"]);
            let job = match execute_import(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" })) {
                Ok(dbee_engine::Outcome::Started(job)) => job,
                other => panic!("not started: {other:?}"),
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let waiting = "SELECT pid FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid() AND wait_event_type = 'Lock' AND state = 'active'";
            let pid = loop {
                let pid = psql_on(server, &src, waiting);
                if !pid.is_empty() {
                    break pid;
                }
                assert!(std::time::Instant::now() < deadline, "{} {how}: the import never waited on the held sequence", server.name);
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            if how == "cancel" {
                s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
            } else {
                psql_on(server, &src, &format!("SELECT pg_terminate_backend({pid})"));
            }
            let e = s.wait(job, T).unwrap_err();
            let codes: &[&str] = if how == "cancel" { &["cancelled"] } else { &["connectionLost", "server"] };
            drop(held);
            assert!(codes.contains(&e.code()), "{} {how}: {e} [{}] {}", server.name, e.code(), e.data());
            assert_eq!(state(), before, "{} {how}", server.name);
        }
        // A good file: each sequence as `setval` sets it, and the next value as it gives it.
        let path = file(&s, "seq-good.sql");
        std::fs::write(
            &path,
            body(
                "SELECT pg_catalog.setval('sc.s2', 7, false);\nSELECT pg_catalog.setval('sc.down', -20, true);\nSELECT pg_catalog.setval('sc.five', 40, true);\n",
            ),
        )
        .unwrap();
        import(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(sequences_of(server, &src), "sc.down=-20:true sc.five=40:true sc.s1=500:true sc.s2=7:false", "{}", server.name);
        let next = "SELECT nextval('sc.s1') || ',' || nextval('sc.s2') || ',' || nextval('sc.down') || ',' || nextval('sc.five')";
        assert_eq!(psql_on(server, &src, next), "501,7,-21,45", "{}", server.name);
        assert_eq!(rows_of(server, &src, "sc.t"), "(2)", "{}", server.name);
    }
}

/// A replace empties exactly the relations it says it empties, said before it runs and in its
/// result: a partitioned table with its partitions at every level; a plain table without its
/// inheritance children (`ONLY`), one of them in another schema. A foreign key from outside that
/// set into it, an ancestor of it or a partition of it (any schema, `ON DELETE CASCADE`) is
/// refused before anything changes. After each, every row of every table outside the set, in
/// every schema, is as it was.
#[test]
fn a_replace_empties_exactly_the_relations_it_names() {
    require_testdb!();
    let head = "-- dbee rows export (PostgreSQL)\n";
    let end = "-- dbee rows export complete\n";
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE SCHEMA other",
            "CREATE TABLE sc.parent (id int)",
            "CREATE TABLE sc.kid (x int) INHERITS (sc.parent)",
            "CREATE TABLE other.kid2 () INHERITS (sc.parent)",
            "INSERT INTO sc.parent VALUES (1)",
            "INSERT INTO sc.kid VALUES (2, 20)",
            "INSERT INTO other.kid2 VALUES (3)",
            "CREATE TABLE sc.pt (id int PRIMARY KEY) PARTITION BY RANGE (id)",
            "CREATE TABLE sc.pt1 PARTITION OF sc.pt FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (id)",
            "CREATE TABLE other.pt11 PARTITION OF sc.pt1 FOR VALUES FROM (0) TO (50)",
            "CREATE TABLE sc.pt2 PARTITION OF sc.pt FOR VALUES FROM (100) TO (200)",
            "INSERT INTO sc.pt VALUES (1), (150)",
            "CREATE TABLE sc.p (id int PRIMARY KEY) PARTITION BY RANGE (id)",
            "CREATE TABLE sc.p1 PARTITION OF sc.p FOR VALUES FROM (0) TO (100)",
            "CREATE TABLE sc.p2 PARTITION OF sc.p FOR VALUES FROM (100) TO (200)",
            "INSERT INTO sc.p VALUES (1), (150)",
            "CREATE TABLE other.o (pid int REFERENCES sc.p (id) ON DELETE CASCADE)",
            "INSERT INTO other.o VALUES (1), (150)",
            "CREATE TABLE sc.q (id int PRIMARY KEY) PARTITION BY RANGE (id)",
            "CREATE TABLE sc.q1 PARTITION OF sc.q FOR VALUES FROM (0) TO (100)",
            "INSERT INTO sc.q VALUES (1)",
            "CREATE TABLE other.oq (qid int REFERENCES sc.q1 (id) ON DELETE CASCADE)",
            "INSERT INTO other.oq VALUES (1)",
            "CREATE TABLE sc.ip (id int)",
            "CREATE TABLE sc.ic (PRIMARY KEY (id)) INHERITS (sc.ip)",
            "INSERT INTO sc.ip VALUES (5)",
            "INSERT INTO sc.ic VALUES (7)",
            "CREATE TABLE other.oic (id int REFERENCES sc.ic (id) ON DELETE CASCADE)",
            "INSERT INTO other.oic VALUES (7)",
        ]
        .map(String::from);
        let (mut s, src, _gone) = source_database(server, &setup);
        // (file body, the relations emptied, or the refusal's code)
        let cases: [(&str, &[&str], &str); 5] = [
            ("INSERT INTO \"parent\" (\"id\") VALUES (9);\n", &["sc.parent"], ""),
            ("INSERT INTO \"pt\" (\"id\") VALUES (2), (120);\n", &["other.pt11", "sc.pt", "sc.pt1", "sc.pt2"], ""),
            ("INSERT INTO \"ip\" (\"id\") VALUES (6);\n", &["sc.ip"], ""),
            ("INSERT INTO \"p1\" (\"id\") VALUES (2);\n", &[], "replaceRefused"),
            ("INSERT INTO \"q\" (\"id\") VALUES (2);\n", &[], "replaceRefused"),
        ];
        for (i, (body, emptied, code)) in cases.iter().enumerate() {
            let path = file(&s, &format!("set{i}.sql"));
            std::fs::write(&path, format!("{head}{body}{end}")).unwrap();
            let (rest, catalog) = (every_row_but(server, &src, emptied), catalog_of(server, &src));
            let said = s.run_blocking("database.inspectFile", json!({ "path": path, "schema": "sc" }), T).unwrap();
            if code.is_empty() {
                assert_eq!(said["replaces"]["rowsOf"], json!(emptied), "{} case {i}: said before: {said}", server.name);
                let done = import(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }))
                    .unwrap_or_else(|e| panic!("{} case {i}: {e} [{}] {}", server.name, e.code(), e.data()));
                assert_eq!(done["replaced"]["rowsOf"], json!(emptied), "{} case {i}: {done}", server.name);
            } else {
                let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
                assert_eq!(e.code(), *code, "{} case {i}: {e} {}", server.name, e.data());
            }
            assert_eq!(every_row_but(server, &src, emptied), rest, "{} case {i}: a row outside the set changed", server.name);
            assert_eq!(catalog_of(server, &src), catalog, "{} case {i}", server.name);
        }
        assert_eq!(rows_of(server, &src, "sc.parent"), "(2) | (3) | (9)", "{}: the children kept their rows", server.name);
    }
}

/// What may not be a replace's schema (the server's own), and a file of rows that holds none,
/// are refused in words that say so, before anything changes.
#[test]
fn a_server_schema_and_a_file_without_rows_are_refused_in_words() {
    require_testdb!();
    let server = pg14();
    let (mut s, src, _gone) = source_database(server, &["CREATE SCHEMA sc".to_owned(), "CREATE TABLE sc.t (id int)".to_owned()]);
    let head = "-- dbee rows export (PostgreSQL)\n";
    let end = "-- dbee rows export complete\n";
    let path = file(&s, "is.sql");
    std::fs::write(&path, format!("{head}INSERT INTO \"sql_features\" (\"feature_id\") VALUES ('x');\n{end}")).unwrap();
    for schema in ["information_schema", "pg_catalog", "pg_toast"] {
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": schema }));
        assert_eq!(e.code(), "replaceRefused", "{schema}: {e} {}", e.data());
        assert!(e.to_string().contains("the server's own"), "{schema}: {e}");
    }
    let empty = file(&s, "empty.sql");
    std::fs::write(&empty, format!("{head}{end}")).unwrap();
    let e = import_err(&mut s, json!({ "path": empty, "into": "replace", "schema": "sc" }));
    assert_eq!(e.code(), "dumpRefused", "{e} {}", e.data());
    assert_eq!(e.data()["why"]["code"], "noRows", "{}", e.data());
    assert!(e.to_string().contains("no rows"), "{e}");
    let _ = src;
}

/// A rule on a table whose rows go is refused before anything changes, named (it can keep the
/// old rows or write elsewhere); a trigger that keeps rows its DELETE meant to remove fails the
/// replace, naming the table, and nothing changes, the other table it wrote to included.
#[test]
fn a_rule_or_a_trigger_that_keeps_rows_fails_the_replace() {
    require_testdb!();
    let head = "-- dbee rows export (PostgreSQL)\n";
    let end = "-- dbee rows export complete\n";
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE TABLE sc.t (id int)",
            "INSERT INTO sc.t VALUES (1)",
            "CREATE TABLE sc.u (id int)",
            "INSERT INTO sc.u VALUES (1)",
            "CREATE TABLE sc.other (id int)",
            "INSERT INTO sc.other VALUES (1)",
            "CREATE TABLE sc.w (id int)",
            "INSERT INTO sc.w VALUES (1)",
            "CREATE FUNCTION sc.keep() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN DELETE FROM sc.other; RETURN NULL; END$$",
            "CREATE TRIGGER keep BEFORE DELETE ON sc.w FOR EACH ROW EXECUTE FUNCTION sc.keep()",
            "CREATE RULE nothing AS ON DELETE TO sc.t DO INSTEAD NOTHING",
            "CREATE RULE also AS ON DELETE TO sc.u DO ALSO DELETE FROM sc.other",
        ]
        .map(String::from);
        let (mut s, src, _gone) = source_database(server, &setup);
        for (table, code, named) in [("t", "replaceRefused", "nothing"), ("u", "replaceRefused", "also"), ("w", "replaceRefused", "w")] {
            let (all, catalog) = (every_row_but(server, &src, &[]), catalog_of(server, &src));
            let path = file(&s, &format!("keep-{table}.sql"));
            std::fs::write(&path, format!("{head}INSERT INTO \"{table}\" (\"id\") VALUES (2);\n{end}")).unwrap();
            let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
            assert_eq!(e.code(), code, "{} {table}: {e} {}", server.name, e.data());
            assert!(e.data()["objects"][0]["name"].as_str().unwrap().contains(named), "{} {table}: {}", server.name, e.data());
            assert_eq!(every_row_but(server, &src, &[]), all, "{} {table}", server.name);
            assert_eq!(catalog_of(server, &src), catalog, "{} {table}", server.name);
        }
    }
}

// ---- a whole dump replacing the open database -----------------------------------------------------

/// Everything a whole replace may change on `db`, in one line: in every schema but the server's
/// own, each relation with its kind and owner, each constraint, index, sequence value, trigger,
/// routine and view definition, and every table's rows (hashed).
fn whole_of(server: &Server, db: &str) -> String {
    let user = "n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'";
    let part = |x: &str, from: &str| format!("(SELECT string_agg(x, ',' ORDER BY x) FROM (SELECT {x} AS x FROM {from} WHERE {user}) q)");
    let parts = [
        part(
            "n.nspname || '.' || c.relname || ':' || c.relkind::text || ':' || c.relowner::regrole::text",
            "pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace",
        ),
        part(
            "n.nspname || '.' || o.conname || ':' || pg_get_constraintdef(o.oid) || ':' || o.convalidated::text",
            "pg_constraint o JOIN pg_namespace n ON n.oid = o.connamespace",
        ),
        part("n.nspname || '.' || i.indexname || ':' || i.indexdef", "pg_indexes i JOIN pg_namespace n ON n.nspname = i.schemaname"),
        part(
            "sq.schemaname || '.' || sq.sequencename || ':' || coalesce(sq.last_value::text, 'unset')",
            "pg_sequences sq JOIN pg_namespace n ON n.nspname = sq.schemaname",
        ),
        part(
            "n.nspname || '.' || c.relname || '.' || t.tgname || ':' || t.tgenabled::text",
            "pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace AND NOT t.tgisinternal",
        ),
        part("n.nspname || '.' || p.proname || ':' || md5(p.prosrc)", "pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace"),
        part("v.schemaname || '.' || v.viewname || ':' || md5(v.definition)", "pg_views v JOIN pg_namespace n ON n.nspname = v.schemaname"),
        part(
            "n.nspname || '.' || c.relname || '=' || md5(query_to_xml(format('SELECT x::text FROM %s x ORDER BY 1', c.oid::regclass), false, true, '')::text)",
            "pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace AND c.relkind IN ('r', 'p')",
        ),
    ];
    psql_on(server, db, &format!("SELECT concat_ws(' / ', {})", parts.join(", ")))
}

/// The source of the whole-replace tests: schema `sc` (a serial key, a foreign key, a view, a
/// function, a trigger, an index, rows), a table of `sc` that the dumps leave out, and schema
/// `keep` that no dump holds.
const WHOLE_SETUP: [&str; 15] = [
    "CREATE SCHEMA sc",
    "CREATE TABLE sc.p (id serial PRIMARY KEY, name text)",
    "CREATE TABLE sc.c (id int PRIMARY KEY, p int REFERENCES sc.p (id))",
    "CREATE VIEW sc.v AS SELECT id, name FROM sc.p",
    "CREATE FUNCTION sc.f(x int) RETURNS int LANGUAGE sql AS 'SELECT x + 1'",
    "CREATE FUNCTION sc.stamp() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN NEW.name := coalesce(NEW.name, 'none'); RETURN NEW; END$$",
    "CREATE TRIGGER stamp BEFORE INSERT ON sc.p FOR EACH ROW EXECUTE FUNCTION sc.stamp()",
    "CREATE INDEX p_name ON sc.p (name)",
    "INSERT INTO sc.p (name) VALUES ('a'), ('b;'' DROP TABLE keep.k; --')",
    "INSERT INTO sc.c VALUES (1, 1), (2, 2)",
    "CREATE TABLE sc.mine (x int)",
    "INSERT INTO sc.mine VALUES (7)",
    "CREATE SCHEMA keep",
    "CREATE TABLE keep.k (x int)",
    "INSERT INTO keep.k VALUES (1)",
];

/// `pg_dump` of `server`'s major: schema `sc` of `db` without `sc.mine`, plain, with `extra`.
fn pg_dump_sc(server: &Server, db: &str, path: &Path, extra: &[&str]) {
    let set = found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, server.major())
        .unwrap_or_else(|| panic!("no pg_dump {} on this machine", server.major()));
    let out = Command::new(set.path_of("pg_dump"))
        .env_clear()
        .env("PGPASSWORD", pw())
        .args(["--no-password", "-h", "127.0.0.1", "-p", &server.port.to_string(), "-U", "postgres", "--schema=sc", "--exclude-table=sc.mine", "-f"])
        .arg(path)
        .args(extra)
        .arg(db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// What the tests change in the source after its dump: rows, a column, an index and a view gone,
/// a sequence moved.
const WHOLE_CHANGES: [&str; 6] = [
    "UPDATE sc.p SET name = 'changed'",
    "INSERT INTO sc.c VALUES (3, 1)",
    "ALTER TABLE sc.p ADD COLUMN extra int",
    "DROP INDEX sc.p_name",
    "DROP VIEW sc.v",
    "SELECT setval('sc.p_id_seq', 500)",
];

/// A whole dump made with `--clean` (and `--clean --if-exists`) by the real pg_dump of the
/// server's own major replaces the open database: every object the file makes is as the file
/// made it, rows included; a table of the same schema that the file does not hold, and another
/// schema, are as they were.
#[test]
fn a_clean_dump_replaces_the_open_database() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        for (i, extra) in [&["--clean"][..], &["--clean", "--if-exists"]].into_iter().enumerate() {
            let path = file(&s, &format!("whole{i}-{}.sql", server.name));
            pg_dump_sc(server, &src, &path, extra);
            let dumped = whole_of(server, &src);
            for sql in WHOLE_CHANGES {
                psql_on(server, &src, sql);
            }
            assert_ne!(whole_of(server, &src), dumped);
            // Said before the user confirms: what the file makes, what of it the database has,
            // the user's triggers on the tables it replaces, nothing refused.
            let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
            let r = &said["replaces"];
            for name in ["sc.p", "sc.c", "sc.v", "sc.f", "sc.p_id_seq", "sc.p_name"] {
                assert!(r["objects"].as_array().unwrap().contains(&json!(name)), "{} {extra:?}: {name} in {said}", server.name);
            }
            assert!(r["existed"].as_array().unwrap().contains(&json!("sc.p")), "{said}");
            assert!(!r["existed"].as_array().unwrap().contains(&json!("sc.v")), "the view was dropped since: {said}");
            assert_eq!(r["rowsOf"], json!(["sc.c", "sc.p"]), "{said}");
            assert_eq!(r["triggers"], json!([{ "table": "sc.p", "name": "stamp" }]), "{said}");
            assert_eq!(r["refused"], json!([]), "{said}");
            let done = import(&mut s, json!({ "path": path, "into": "replace" }))
                .unwrap_or_else(|e| panic!("{} {extra:?}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(done["into"], "replace", "{done}");
            let made = done["replaced"]["objects"].to_string();
            for name in ["sc.p", "sc.c", "sc.v", "sc.f", "sc.p_id_seq"] {
                assert!(made.contains(&format!("\"{name}\"")), "{} {extra:?}: {name} in {made}", server.name);
            }
            assert!(!made.contains("sc.mine") && !made.contains("keep."), "{made}");
            assert_eq!(whole_of(server, &src), dumped, "{} {extra:?}", server.name);
            assert_eq!(replacing(&s), None);
        }
    }
}

/// A whole replace that fails or is refused leaves the database exactly as it was: a statement
/// the server rejects at the end of the file; the file's own `COMMIT` followed by a failure (the
/// executor never sends it, so nothing before it stays); a statement naming an object the file
/// does not make (dropping it, commenting on it, writing rows into it), refused before it runs;
/// a view outside the file reading a table the file replaces, refused before anything changes
/// and named.
#[test]
fn a_failed_or_refused_whole_replace_changes_nothing() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("whole-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        let clean = std::fs::read_to_string(&path).unwrap();
        for sql in WHOLE_CHANGES {
            psql_on(server, &src, sql);
        }
        let end = "\n--\n-- PostgreSQL database dump complete";
        let at_end = |extra: &str| clean.replacen(end, &format!("\n{extra}\n{end}"), 1);
        let after_drops = |extra: &str| {
            let first_create = clean.find("\nCREATE ").unwrap();
            format!("{}\n{extra}\n{}", &clean[..first_create], &clean[first_create..])
        };
        let cases: Vec<(&str, &[&str], String)> = vec![
            ("server", &["server", "database"], at_end("INSERT INTO sc.c VALUES (1, 1);")),
            ("own COMMIT", &["server", "database"], at_end("COMMIT;\nINSERT INTO sc.c VALUES (1, 1);")),
            ("drop outside", &["dumpRefused"], after_drops("DROP TABLE keep.k;")),
            ("drop sc.mine", &["dumpRefused"], after_drops("DROP TABLE sc.mine;")),
            ("comment outside", &["dumpRefused"], at_end("COMMENT ON TABLE keep.k IS 'x';")),
            ("rows outside", &["dumpRefused"], at_end("INSERT INTO keep.k VALUES (2);")),
        ];
        let before = whole_of(server, &src);
        for (what, codes, text) in &cases {
            let path = file(&s, &format!("bad-{}.sql", what.replace(' ', "-")));
            std::fs::write(&path, text).unwrap();
            let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
            assert!(codes.contains(&e.code()), "{} {what}: {e} [{}] {}", server.name, e.code(), e.data());
            assert_eq!(whole_of(server, &src), before, "{} {what}", server.name);
            assert_eq!(replacing(&s), None, "{} {what}", server.name);
        }
        // A view outside the file that reads a table the file replaces.
        psql_on(server, &src, "CREATE VIEW keep.kv AS SELECT name FROM sc.p");
        let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        assert_eq!(said["replaces"]["refused"][0]["name"], "kv", "said before: {said}");
        let before = whole_of(server, &src);
        let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
        assert_eq!(e.code(), "replaceRefused", "{}: {e} {}", server.name, e.data());
        let named = &e.data()["objects"][0];
        assert_eq!(
            (&named["schema"], &named["name"], &named["dependsOn"]),
            (&json!("keep"), &json!("kv"), &json!("sc.p")),
            "{}: {}",
            server.name,
            e.data()
        );
        assert_eq!(whole_of(server, &src), before, "{} outside view", server.name);
    }
}

/// A cancel, and a connection the server ends, while the whole replace waits on another
/// session's lock on a table it replaces: each leaves the database exactly as it was.
#[test]
fn a_cancel_or_a_lost_connection_during_a_whole_replace_changes_nothing() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("held-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        for sql in WHOLE_CHANGES {
            psql_on(server, &src, sql);
        }
        let before = whole_of(server, &src);
        for how in ["cancel", "terminate"] {
            let holder = Holder::new(server, &src, &["BEGIN", "SELECT count(*) FROM sc.c"]);
            let job = match execute_import(&mut s, json!({ "path": path, "into": "replace" })) {
                Ok(dbee_engine::Outcome::Started(job)) => job,
                other => panic!("not started: {other:?}"),
            };
            let pid = running(server, &src, "");
            if how == "cancel" {
                s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
            } else {
                assert_eq!(psql_on(server, &src, &format!("SELECT pg_terminate_backend({pid})")), "t");
            }
            let e = s.wait(job, T).unwrap_err();
            let codes: &[&str] = if how == "cancel" { &["cancelled"] } else { &["connectionLost", "server"] };
            assert!(codes.contains(&e.code()), "{} {how}: {e} [{}] {}", server.name, e.code(), e.data());
            drop(holder);
            assert_eq!(whole_of(server, &src), before, "{} {how}", server.name);
            assert_eq!(s.inspect()["transfers"], json!([]));
            assert_eq!(replacing(&s), None, "{} {how}", server.name);
        }
    }
}

/// `text` with `extra` before its first `CREATE`, after the drops a `--clean` dump begins with.
fn after_drops(text: &str, extra: &str) -> String {
    let first_create = text.find("\nCREATE ").unwrap();
    format!("{}\n{extra}\n{}", &text[..first_create], &text[first_create..])
}

/// `text` with `extra` before pg_dump's last line.
fn at_end(text: &str, extra: &str) -> String {
    let end = "\n--\n-- PostgreSQL database dump complete";
    text.replacen(end, &format!("\n{extra}\n{end}"), 1)
}

/// What the whole-replace refusal tests also read, past [`whole_of`]: extensions, casts,
/// collations, schema comments and every routine with its arguments.
fn more_of(server: &Server, db: &str) -> String {
    psql_on(
        server,
        db,
        "SELECT concat_ws(' / ', (SELECT string_agg(extname || ':' || extnamespace::regnamespace::text, ',' ORDER BY extname) FROM pg_extension), \
           (SELECT string_agg(castsource::regtype::text || '->' || casttarget::regtype::text, ',' ORDER BY 1) FROM pg_cast WHERE oid >= 16384), \
           (SELECT string_agg(collnamespace::regnamespace::text || '.' || collname, ',' ORDER BY 1) FROM pg_collation WHERE oid >= 16384), \
           (SELECT string_agg(nspname || ':' || coalesce(obj_description(oid, 'pg_namespace'), '-'), ',' ORDER BY 1) FROM pg_namespace WHERE nspname NOT LIKE 'pg\\_%'), \
           (SELECT string_agg(p.oid::regprocedure::text, ',' ORDER BY 1) FROM pg_proc p WHERE p.oid >= 16384))",
    )
}

/// A whole replace refuses, before anything changes, what a `DROP` of the file's objects would
/// take along or reach outside them: a partition outside the file of a partitioned table it
/// replaces, a sequence outside the file owned by one of its columns, an index outside the file
/// on one of its tables (each named, as `inspectFile` names them first); and a statement of the
/// file that reaches outside it by `CASCADE`, by naming an object of no schema the file does not
/// make (an extension, a cast), a schema the file makes nothing in, another overload of a routine
/// it makes, or an object of another kind under a name it makes. Each leaves the database exactly
/// as it was.
#[test]
fn a_whole_replace_refuses_what_a_drop_would_take_along_or_reach() {
    require_testdb!();
    let pre = [
        "CREATE TABLE sc.pt (k int, v text) PARTITION BY RANGE (k)",
        "CREATE TABLE sc.pt1 PARTITION OF sc.pt FOR VALUES FROM (0) TO (10)",
        "INSERT INTO sc.pt VALUES (1, 'one')",
        "CREATE COLLATION sc.coll FROM \"C\"",
    ];
    let same = |t: String| t;
    type Edit = Box<dyn Fn(String) -> String>;
    let cases: Vec<(&str, Vec<&str>, Edit, &str, Option<(&str, &str)>)> = vec![
        (
            "outside partition",
            vec!["CREATE TABLE keep.pt2 PARTITION OF sc.pt FOR VALUES FROM (10) TO (20)", "INSERT INTO sc.pt VALUES (15, 'kept')"],
            Box::new(same),
            "replaceRefused",
            Some(("keep", "pt2")),
        ),
        (
            "outside owned sequence",
            vec!["CREATE SEQUENCE sc.s_extra OWNED BY sc.p.id", "SELECT setval('sc.s_extra', 42)"],
            Box::new(same),
            "replaceRefused",
            Some(("sc", "s_extra")),
        ),
        ("outside index", vec!["CREATE INDEX k_idx ON sc.p (name)"], Box::new(same), "replaceRefused", Some(("sc", "k_idx"))),
        (
            "collation cascade",
            vec!["CREATE TABLE keep.kc (x text COLLATE sc.coll, y int)", "INSERT INTO keep.kc VALUES ('kept', 1)"],
            Box::new(|t: String| t.replace("DROP COLLATION sc.coll;", "DROP COLLATION sc.coll CASCADE;")),
            "replaceRefused dumpRefused",
            None,
        ),
        ("drop table cascade", vec![], Box::new(|t: String| t.replace("DROP TABLE sc.p;", "DROP TABLE sc.p CASCADE;")), "dumpRefused", None),
        (
            "drop extension",
            vec!["CREATE EXTENSION IF NOT EXISTS citext SCHEMA keep"],
            Box::new(|t: String| after_drops(&t, "DROP EXTENSION citext;")),
            "dumpRefused",
            None,
        ),
        (
            "comment outside schema and extension",
            vec!["CREATE EXTENSION IF NOT EXISTS citext SCHEMA keep"],
            Box::new(|t: String| at_end(&t, "COMMENT ON SCHEMA keep IS 'taken';\nCOMMENT ON EXTENSION citext IS 'taken';")),
            "dumpRefused",
            None,
        ),
        (
            "drop outside cast",
            vec![
                "CREATE DOMAIN keep.d AS int",
                "CREATE FUNCTION keep.cf(text) RETURNS keep.d LANGUAGE sql AS 'SELECT 1'",
                "CREATE CAST (text AS keep.d) WITH FUNCTION keep.cf(text)",
            ],
            Box::new(|t: String| after_drops(&t, "DROP CAST (text AS keep.d);")),
            "dumpRefused",
            None,
        ),
        (
            "drop outside overload",
            vec!["CREATE FUNCTION sc.f(x text) RETURNS text LANGUAGE sql AS 'SELECT x'"],
            Box::new(|t: String| after_drops(&t, "DROP FUNCTION sc.f(text);")),
            "dumpRefused",
            None,
        ),
        (
            "drop a table named as a file's function",
            vec!["CREATE TABLE sc.f (z int)", "INSERT INTO sc.f VALUES (9)"],
            Box::new(|t: String| after_drops(&t, "DROP TABLE sc.f;")),
            "dumpRefused",
            None,
        ),
    ];
    for server in [pg14(), pgnew()] {
        for (what, post, edit, codes, named) in &cases {
            let mut setup = WHOLE_SETUP.map(String::from).to_vec();
            setup.extend(pre.map(String::from));
            let (mut s, src, _gone) = source_database(server, &setup);
            let path = file(&s, &format!("take-{}-{}.sql", what.replace(' ', "-"), server.name));
            pg_dump_sc(server, &src, &path, &["--clean"]);
            for sql in post {
                psql_on(server, &src, sql);
            }
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, edit(text)).unwrap();
            let before = (whole_of(server, &src), more_of(server, &src));
            if let Some((schema, name)) = named {
                let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
                let refused = said["replaces"]["refused"].as_array().cloned().unwrap_or_default();
                assert!(
                    refused.iter().any(|o| o["schema"] == json!(schema) && o["name"] == json!(name)),
                    "{} {what}: inspectFile names {schema}.{name}: {said}",
                    server.name
                );
            }
            let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
            assert!(codes.split(' ').any(|c| c == e.code()), "{} {what}: {e} [{}] {}", server.name, e.code(), e.data());
            if let Some((schema, name)) = named {
                let objects = e.data()["objects"].as_array().cloned().unwrap_or_default();
                assert!(objects.iter().any(|o| o["schema"] == json!(schema) && o["name"] == json!(name)), "{} {what}: {}", server.name, e.data());
            }
            assert_eq!((whole_of(server, &src), more_of(server, &src)), before, "{} {what}", server.name);
            assert_eq!(replacing(&s), None, "{} {what}", server.name);
        }
    }
}

/// A real `--clean` dump replaces the database when an overload of one of its routines lives
/// outside the file: the file's routine is made again, the other overload is kept as it was.
#[test]
fn a_whole_replace_keeps_an_overload_the_file_does_not_make() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("overload-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        let dumped = whole_of(server, &src);
        psql_on(server, &src, "CREATE FUNCTION sc.f(x text) RETURNS text LANGUAGE sql AS 'SELECT x || x'");
        let other = |server: &Server| psql_on(server, &src, "SELECT sc.f('ab'::text)");
        import(&mut s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(other(server), "abab", "{}", server.name);
        psql_on(server, &src, "DROP FUNCTION sc.f(text)");
        assert_eq!(whole_of(server, &src), dumped, "{}", server.name);
    }
}

/// `pg_dump` of `server`'s major on `db` into `path`, with `args`.
fn pg_dump_args(server: &Server, db: &str, path: &Path, args: &[&str]) {
    let set = found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, server.major())
        .unwrap_or_else(|| panic!("no pg_dump {} on this machine", server.major()));
    let out = Command::new(set.path_of("pg_dump"))
        .env_clear()
        .env("PGPASSWORD", pw())
        .args(["--no-password", "-h", "127.0.0.1", "-p", &server.port.to_string(), "-U", "postgres", "-f"])
        .arg(path)
        .args(args)
        .arg(db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// Tables with identity columns (`GENERATED ALWAYS` and `GENERATED BY DEFAULT`), whose sequences
/// pg_dump makes through `ALTER TABLE … ADD GENERATED … AS IDENTITY (SEQUENCE NAME …)`, replace
/// from a real `--clean` dump and equal the dumped state, sequence values included.
#[test]
fn identity_columns_replace_from_a_real_clean_dump() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.ia (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, x int)",
        "CREATE TABLE sc.ib (id bigint GENERATED BY DEFAULT AS IDENTITY (START WITH 10 INCREMENT BY 5), x int)",
        "INSERT INTO sc.ia (x) VALUES (1), (2)",
        "INSERT INTO sc.ib (x) VALUES (1)",
    ];
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let path = file(&s, &format!("identity-{}.sql", server.name));
        pg_dump_args(server, &src, &path, &["--clean", "--schema=sc"]);
        let dumped = whole_of(server, &src);
        for sql in ["INSERT INTO sc.ia (x) VALUES (3)", "UPDATE sc.ib SET x = 7", "SELECT setval(pg_get_serial_sequence('sc.ib', 'id'), 500)"] {
            psql_on(server, &src, sql);
        }
        assert_ne!(whole_of(server, &src), dumped);
        import(&mut s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(whole_of(server, &src), dumped, "{}", server.name);
    }
}

/// A schema of many kinds: an enum, a domain, a generated column, partitions, a view chain, a
/// materialized view, row security with a policy, comments, a foreign key with ON DELETE
/// CASCADE, an expression index on a routine of the file; and schema `keep` beside it.
const RICH_SETUP: [&str; 24] = [
    "CREATE SCHEMA rich",
    "CREATE TYPE rich.mood AS ENUM ('sad', 'ok', 'happy')",
    "CREATE DOMAIN rich.pos AS int CHECK (VALUE > 0)",
    "CREATE TABLE rich.t (id serial PRIMARY KEY, m rich.mood, p rich.pos, g int GENERATED ALWAYS AS (p * 2) STORED, note text)",
    "INSERT INTO rich.t (m, p, note) VALUES ('ok', 1, E'tab\\there'), ('happy', 2, E'line\\nbreak'), (NULL, 3, NULL)",
    "CREATE TABLE rich.part (k int, v text) PARTITION BY LIST (k)",
    "CREATE TABLE rich.part_a PARTITION OF rich.part FOR VALUES IN (1, 2)",
    "CREATE TABLE rich.part_b PARTITION OF rich.part FOR VALUES IN (3)",
    "INSERT INTO rich.part VALUES (1, 'x'), (3, 'y')",
    "CREATE VIEW rich.v1 AS SELECT id, p FROM rich.t",
    "CREATE VIEW rich.v2 AS SELECT id FROM rich.v1 WHERE p > 1",
    "CREATE MATERIALIZED VIEW rich.mv AS SELECT count(*) AS n FROM rich.t",
    "CREATE TABLE rich.sec (owner text, x int)",
    "ALTER TABLE rich.sec ENABLE ROW LEVEL SECURITY",
    "CREATE POLICY own ON rich.sec USING (owner = current_user)",
    "INSERT INTO rich.sec VALUES ('postgres', 1)",
    "COMMENT ON TABLE rich.t IS 'the table'",
    "CREATE TABLE rich.child (id int REFERENCES rich.t (id) ON DELETE CASCADE, c text)",
    "INSERT INTO rich.child VALUES (1, 'c1')",
    "CREATE FUNCTION rich.twice(x int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT x * 2'",
    "CREATE INDEX t_expr ON rich.t (rich.twice(p))",
    "CREATE SCHEMA keep",
    "CREATE TABLE keep.k (x int)",
    "INSERT INTO keep.k VALUES (1)",
];

/// What the rich-schema tests change after their dump.
const RICH_CHANGES: [&str; 5] = [
    "INSERT INTO rich.t (m, p) VALUES ('sad', 9)",
    "DELETE FROM rich.child",
    "DROP VIEW rich.v2",
    "INSERT INTO rich.part VALUES (2, 'z')",
    "REFRESH MATERIALIZED VIEW rich.mv",
];

/// A schema of many kinds (an enum, a domain, a generated column, partitions, a view chain, a
/// materialized view, row security with a policy, comments, a foreign key with ON DELETE
/// CASCADE, an expression index on a routine of the file) replaces from real dumps of the server's
/// own pg_dump, plain and gzipped, with and without `--if-exists`, as INSERTs, and of the whole
/// database, and equals the dumped state.
#[test]
fn real_dumps_of_many_kinds_replace_and_equal_the_dumped_state() {
    require_testdb!();
    let variants: [&[&str]; 5] = [
        &["--clean", "-n", "rich"],
        &["--clean", "--if-exists", "-n", "rich"],
        &["--clean", "--inserts", "-n", "rich"],
        &["--clean", "-Z", "6", "-n", "rich"],
        &["--clean", "--if-exists"],
    ];
    for server in [pg14(), pgnew()] {
        for args in variants {
            let (mut s, src, _gone) = source_database(server, &RICH_SETUP.map(String::from));
            let path = file(&s, &format!("rich-{}.sql", args.join("").replace(' ', "")));
            pg_dump_args(server, &src, &path, args);
            let dumped = whole_of(server, &src);
            for sql in RICH_CHANGES {
                psql_on(server, &src, sql);
            }
            import(&mut s, json!({ "path": path, "into": "replace" }))
                .unwrap_or_else(|e| panic!("{} {args:?}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(whole_of(server, &src), dumped, "{} {args:?}", server.name);
        }
    }
}

/// A dump made without `--clean` (it drops nothing) replaces the open database: pg_dump's
/// default output of the rich schema (plain, as INSERTs, gzipped, and of the whole database) and
/// dbee's own plain-SQL export of the database, each over a database whose rows, a column, a view
/// and a materialized view changed since. `inspectFile` refuses nothing and names what the
/// replace then names; a table and an overload of one of the file's functions made after the
/// dump, which the file does not make, are kept; everything else equals the dumped state.
#[test]
fn dumps_without_drops_replace_and_equal_the_dumped_state() {
    require_testdb!();
    let variants: [Option<&[&str]>; 5] =
        [Some(&["-n", "rich"][..]), Some(&["--inserts", "-n", "rich"][..]), Some(&["-Z", "6", "-n", "rich"][..]), Some(&[][..]), None];
    let more = [
        "ALTER TABLE rich.t ADD COLUMN extra int",
        "UPDATE rich.t SET note = 'changed'",
        "CREATE TABLE keep.later (x int)",
        "CREATE FUNCTION rich.twice(x text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT x'",
    ];
    for server in [pg14(), pgnew()] {
        for args in variants {
            let what = args.map_or_else(|| "dbee's export".to_owned(), |a| format!("pg_dump {a:?}"));
            let (mut s, src, _gone) = source_database(server, &RICH_SETUP.map(String::from));
            let path = file(&s, &format!("nodrops-{}.sql", what.replace([' ', '"', '[', ']', ',', '\''], "")));
            match args {
                Some(args) => pg_dump_args(server, &src, &path, args),
                None => export(&mut s, &path, json!({ "format": "sql" })),
            }
            let dumped = whole_of(server, &src);
            for sql in RICH_CHANGES.iter().chain(&more) {
                psql_on(server, &src, sql);
            }
            let said = facts(&mut s, &path);
            assert_eq!(said["hasDrops"], json!(false), "{} {what}: {said}", server.name);
            let r = &said["replaces"];
            assert_eq!(r["refused"], json!([]), "{} {what}: {said}", server.name);
            assert!(r["existed"].as_array().unwrap().contains(&json!("rich.t")), "{} {what}: {said}", server.name);
            assert!(!r["objects"].as_array().unwrap().contains(&json!("keep.later")), "{} {what}: {said}", server.name);
            let done = s
                .run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": r["token"] }), T)
                .unwrap_or_else(|e| panic!("{} {what}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(done["replaced"]["existed"], r["existed"], "{} {what}: {done}", server.name);
            assert_eq!(done["replaced"]["objects"], r["objects"], "{} {what}: {done}", server.name);
            assert_eq!(psql_on(server, &src, "SELECT rich.twice('kept'::text)"), "kept", "{} {what}", server.name);
            psql_on(server, &src, "DROP FUNCTION rich.twice(text)");
            psql_on(server, &src, "DROP TABLE keep.later");
            assert_eq!(whole_of(server, &src), dumped, "{} {what}", server.name);
            assert_eq!(replacing(&s), None);
        }
    }
}

/// What refuses the replace of a `--clean` dump refuses the same dump made without `--clean`,
/// named before (by `inspectFile`) and by the refusal, with the database unchanged: a view
/// outside the file reading a table it replaces, a foreign key outside the file referencing one,
/// a statistics object outside the file on one, a table outside the file inheriting from one, an
/// index outside the file on one. A partition the file makes of a parent outside it is refused
/// too, the database unchanged.
#[test]
fn a_dump_without_drops_is_refused_where_a_clean_one_is() {
    require_testdb!();
    let cases: [(&str, &[&str], &[&str], Option<(&str, &str)>); 6] = [
        ("outside view", &[], &["CREATE VIEW keep.kv AS SELECT name FROM sc.p"], Some(("keep", "kv"))),
        ("outside key", &[], &["CREATE TABLE keep.r (p int REFERENCES sc.p (id))"], Some(("keep", "r"))),
        ("statistics", &[], &["CREATE STATISTICS keep.st ON id, name FROM sc.p"], Some(("keep", "st"))),
        ("inheriting child", &[], &["CREATE TABLE keep.kid (y int) INHERITS (sc.p)"], Some(("keep", "kid"))),
        ("outside index", &[], &["CREATE INDEX k_idx ON sc.p (name)"], Some(("sc", "k_idx"))),
        (
            "partition of an outside parent",
            &["CREATE TABLE keep.pp (k int) PARTITION BY RANGE (k)", "CREATE TABLE sc.pc PARTITION OF keep.pp FOR VALUES FROM (0) TO (10)"],
            &["INSERT INTO keep.pp VALUES (1)"],
            None,
        ),
    ];
    for server in [pg14(), pgnew()] {
        for (what, pre, post, named) in cases {
            let mut setup = WHOLE_SETUP.map(String::from).to_vec();
            setup.extend(pre.iter().map(|s| (*s).to_owned()));
            let (mut s, src, _gone) = source_database(server, &setup);
            let path = file(&s, &format!("nodrops-{}-{}.sql", what.replace(' ', "-"), server.name));
            pg_dump_sc(server, &src, &path, &[]);
            for sql in WHOLE_CHANGES.iter().chain(post) {
                psql_on(server, &src, sql);
            }
            let before = (whole_of(server, &src), more_of(server, &src));
            let has = |objects: &Json, (schema, name): (&str, &str)| {
                objects.as_array().is_some_and(|o| o.iter().any(|o| o["schema"] == json!(schema) && o["name"] == json!(name)))
            };
            if let Some(one) = named {
                let said = facts(&mut s, &path);
                assert!(has(&said["replaces"]["refused"], one), "{} {what}: inspectFile names {one:?}: {said}", server.name);
            }
            let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
            match named {
                Some(one) => {
                    assert_eq!(e.code(), "replaceRefused", "{} {what}: {e} {}", server.name, e.data());
                    assert!(has(&e.data()["objects"], one), "{} {what}: {}", server.name, e.data());
                }
                None => assert!(["replaceRefused", "dumpRefused"].contains(&e.code()), "{} {what}: {e} [{}] {}", server.name, e.code(), e.data()),
            }
            assert_eq!((whole_of(server, &src), more_of(server, &src)), before, "{} {what}", server.name);
            assert_eq!(replacing(&s), None, "{} {what}", server.name);
        }
    }
}

/// A replace from a dump without `--clean` that fails or is stopped after dbee's own drops have
/// run leaves the database exactly as it was: a statement the server rejects at the end of the
/// file; a cancel while dbee's drop of the file's sequence waits on another session. A file that
/// makes an object whose drop dbee does not write (an operator) is refused before anything
/// changes, naming its kind.
#[test]
fn a_dump_without_drops_that_fails_or_is_cancelled_changes_nothing() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("nodrops-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &[]);
        let plain = std::fs::read_to_string(&path).unwrap();
        for sql in WHOLE_CHANGES {
            psql_on(server, &src, sql);
        }
        let before = (whole_of(server, &src), more_of(server, &src));
        let failing = file(&s, "nodrops-failing.sql");
        std::fs::write(&failing, at_end(&plain, "INSERT INTO sc.c VALUES (1, 1);")).unwrap();
        let e = import_err(&mut s, json!({ "path": failing, "into": "replace" }));
        assert!(["server", "database"].contains(&e.code()), "{}: {e} [{}] {}", server.name, e.code(), e.data());
        assert_eq!((whole_of(server, &src), more_of(server, &src)), before, "{} failing", server.name);
        let operator = file(&s, "nodrops-operator.sql");
        std::fs::write(&operator, at_end(&plain, "CREATE OPERATOR sc.=== (LEFTARG = integer, RIGHTARG = integer, FUNCTION = int4eq);")).unwrap();
        let e = import_err(&mut s, json!({ "path": operator, "into": "replace" }));
        assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("useCleanFile")), "{}: {e} {}", server.name, e.data());
        assert!(e.to_string().contains("operator"), "{e}");
        assert_eq!((whole_of(server, &src), more_of(server, &src)), before, "{} operator", server.name);
        let holder = Holder::new(server, &src, &["BEGIN", "SELECT last_value FROM sc.p_id_seq"]);
        let job = match execute_import(&mut s, json!({ "path": path, "into": "replace" })) {
            Ok(dbee_engine::Outcome::Started(job)) => job,
            other => panic!("not started: {other:?}"),
        };
        running(server, &src, "DROP SEQUENCE");
        s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
        let e = s.wait(job, T).unwrap_err();
        assert_eq!(e.code(), "cancelled", "{}: {e} [{}] {}", server.name, e.code(), e.data());
        drop(holder);
        assert_eq!((whole_of(server, &src), more_of(server, &src)), before, "{} cancel", server.name);
        assert_eq!(replacing(&s), None, "{} cancel", server.name);
    }
}

/// A file that holds `DROP`s of its own runs as its maker wrote it: an object it makes without a
/// drop is made new, and dbee writes no drop for it.
#[test]
fn a_file_with_drops_of_its_own_gets_none_from_dbee() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("mixed-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, at_end(&text, "CREATE TABLE sc.extra (x int);")).unwrap();
        let said = facts(&mut s, &path);
        assert!(said["replaces"]["objects"].as_array().unwrap().contains(&json!("sc.extra")), "{said}");
        import(&mut s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(psql_on(server, &src, "SELECT count(*) FROM sc.extra"), "0", "{}", server.name);
        // Made again, the file's CREATE of it fails: dbee did not drop it.
        let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
        assert!(e.to_string().contains("already exists"), "{}: {e} [{}] {}", server.name, e.code(), e.data());
        assert_eq!(psql_on(server, &src, "SELECT count(*) FROM sc.extra"), "0", "{}", server.name);
    }
}

/// Waits, at most 60 s, until the running import's progress says it waits for another session;
/// the progress's object then.
fn says_it_waits(s: &TestSession) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let transfers = s.inspect()["transfers"].clone();
        if let Some(o) = transfers[0]["object"].as_str()
            && o.starts_with("waiting for another session")
        {
            return o.to_owned();
        }
        assert!(std::time::Instant::now() < deadline, "the import never said it waits: {transfers}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The job a started command answers.
fn started(s: &mut TestSession, params: Json) -> dbee_engine::JobId {
    match execute_import(s, params) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    }
}

/// A replace of rows locks the tables it replaces before it deletes a row: another session's
/// INSERT made before the replace and committed after it makes the replace wait, its progress
/// naming the table, and the committed row does not stay beside the file's rows. A sequence the
/// file sets that another session holds makes it wait the same, naming the sequence. A cancel
/// during the wait ends it and changes nothing.
#[test]
fn a_rows_replace_locks_its_tables_first_and_says_what_it_waits_for() {
    require_testdb!();
    let setup = ["CREATE SCHEMA sc", "CREATE TABLE sc.t (id int PRIMARY KEY, b text)", "INSERT INTO sc.t VALUES (1, 'old')", "CREATE SEQUENCE sc.s"];
    let text = "-- dbee rows export (PostgreSQL)\nSELECT pg_catalog.setval('sc.s', 5, true);\nINSERT INTO \"t\" (\"id\", \"b\") VALUES\n  (CAST('10' AS integer), CAST('new' AS text));\n-- dbee rows export complete\n";
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let path = file(&s, &format!("locked-{}.sql", server.name));
        std::fs::write(&path, text).unwrap();
        let params = json!({ "path": path, "into": "replace", "schema": "sc" });

        // Cancelled while it waits: nothing changed.
        let holder = Holder::new(server, &src, &["BEGIN", "INSERT INTO sc.t VALUES (76, 'other')"]);
        let before = (rows_of(server, &src, "sc.t"), sequences_of(server, &src));
        let job = started(&mut s, params.clone());
        assert_eq!(says_it_waits(&s), "waiting for another session to release sc.t", "{}", server.name);
        s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
        let e = s.wait(job, T).unwrap_err();
        assert_eq!(e.code(), "cancelled", "{}: {e} {}", server.name, e.data());
        drop(holder);
        assert_eq!((rows_of(server, &src, "sc.t"), sequences_of(server, &src)), before, "{}: a cancelled wait", server.name);
        assert_eq!(replacing(&s), None);

        // Another session's row, committed after the replace began, does not stay.
        let holder = Holder::ending(server, &src, &["BEGIN", "INSERT INTO sc.t VALUES (77, 'other')"], "COMMIT");
        let job = started(&mut s, params.clone());
        assert_eq!(says_it_waits(&s), "waiting for another session to release sc.t", "{}", server.name);
        drop(holder);
        s.wait(job, T).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(rows_of(server, &src, "sc.t"), "(10,new)", "{}", server.name);

        // A sequence another session holds.
        let holder = Holder::new(server, &src, &["BEGIN", "SELECT nextval('sc.s')"]);
        let job = started(&mut s, params.clone());
        assert_eq!(says_it_waits(&s), "waiting for another session to release sc.s", "{}", server.name);
        drop(holder);
        s.wait(job, T).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!((rows_of(server, &src, "sc.t"), sequences_of(server, &src)), ("(10,new)".to_owned(), "sc.s=5:true".to_owned()), "{}", server.name);
    }
}

/// A replace from a dump locks the tables it replaces before its first DROP: another session's
/// INSERT, made before and committed after the replace began, makes it wait, its progress naming
/// the table; the database then equals the dump. A cancel during the wait changes nothing.
#[test]
fn a_dump_replace_locks_its_tables_first_and_says_what_it_waits_for() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("locked-dump-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        let dumped = whole_of(server, &src);
        for sql in WHOLE_CHANGES {
            psql_on(server, &src, sql);
        }
        let params = json!({ "path": path, "into": "replace" });
        let before = whole_of(server, &src);
        let holder = Holder::new(server, &src, &["BEGIN", "INSERT INTO sc.c VALUES (8, 1)"]);
        let job = started(&mut s, params.clone());
        assert_eq!(says_it_waits(&s), "waiting for another session to release sc.c", "{}", server.name);
        s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
        let e = s.wait(job, T).unwrap_err();
        assert_eq!(e.code(), "cancelled", "{}: {e} {}", server.name, e.data());
        drop(holder);
        assert_eq!(whole_of(server, &src), before, "{}: a cancelled wait", server.name);

        let holder = Holder::ending(server, &src, &["BEGIN", "INSERT INTO sc.c VALUES (9, 1)"], "COMMIT");
        let job = started(&mut s, params.clone());
        assert_eq!(says_it_waits(&s), "waiting for another session to release sc.c", "{}", server.name);
        drop(holder);
        s.wait(job, T).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(whole_of(server, &src), dumped, "{}", server.name);
    }
}

/// What the user confirmed is what happens: `inspectFile`'s `replaces` carries a token, and an
/// import given it as `confirmed` refuses, naming what differs and changing nothing, when the
/// database changed in between (a partition added to a table whose rows go; a trigger added on
/// a table a dump replaces); and when the token is not one dbee gave. The token of a new
/// inspection replaces.
#[test]
fn a_replace_refuses_when_the_database_changed_since_inspected() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.pt (k int) PARTITION BY RANGE (k)",
        "CREATE TABLE sc.pt1 PARTITION OF sc.pt FOR VALUES FROM (0) TO (10)",
        "INSERT INTO sc.pt VALUES (1)",
    ];
    let text = "-- dbee rows export (PostgreSQL)\nINSERT INTO \"pt\" (\"k\") VALUES\n  (CAST('2' AS integer));\n-- dbee rows export complete\n";
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let path = file(&s, &format!("confirmed-{}.sql", server.name));
        std::fs::write(&path, text).unwrap();
        let said = s.run_blocking("database.inspectFile", json!({ "path": path, "schema": "sc" }), T).unwrap();
        assert_eq!(said["replaces"]["rowsOf"], json!(["sc.pt", "sc.pt1"]), "{said}");
        let token = said["replaces"]["token"].as_str().unwrap_or_else(|| panic!("no token: {said}")).to_owned();
        psql_on(server, &src, "CREATE TABLE sc.pt2 PARTITION OF sc.pt FOR VALUES FROM (10) TO (20)");
        psql_on(server, &src, "INSERT INTO sc.pt VALUES (15)");
        let before = rows_of(server, &src, "sc.pt");
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc", "confirmed": token }));
        assert_eq!(
            (e.code(), e.data()["whatToDo"]["code"].as_str()),
            ("replaceRefused", Some("changedSinceInspected")),
            "{}: {e} {}",
            server.name,
            e.data()
        );
        let named = &e.data()["objects"][0];
        assert_eq!(
            (&named["kind"], &named["schema"], &named["name"], &named["change"]),
            (&json!("table"), &json!("sc"), &json!("pt2"), &json!("new")),
            "{}",
            e.data()
        );
        assert_eq!(rows_of(server, &src, "sc.pt"), before, "{}", server.name);
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc", "confirmed": "not a token" }));
        assert_eq!((e.code(), e.data()["whatToDo"]["code"].as_str()), ("replaceRefused", Some("changedSinceInspected")), "{}", e.data());
        assert_eq!(rows_of(server, &src, "sc.pt"), before, "{}", server.name);
        let said = s.run_blocking("database.inspectFile", json!({ "path": path, "schema": "sc" }), T).unwrap();
        let again = said["replaces"]["token"].as_str().unwrap().to_owned();
        assert_ne!(again, token);
        s.run_blocking("database.import", json!({ "path": path, "into": "replace", "schema": "sc", "confirmed": again }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(rows_of(server, &src, "sc.pt"), "(2)", "{}", server.name);

        // A dump: a trigger added on a table it replaces.
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("confirmed-dump-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        let token = said["replaces"]["token"].as_str().unwrap().to_owned();
        psql_on(server, &src, "CREATE TRIGGER late BEFORE UPDATE ON sc.p FOR EACH ROW EXECUTE FUNCTION sc.stamp()");
        let before = whole_of(server, &src);
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "confirmed": token }));
        assert_eq!(e.data()["whatToDo"]["code"], "changedSinceInspected", "{}: {e} {}", server.name, e.data());
        let named = &e.data()["objects"][0];
        assert_eq!(
            (&named["kind"], &named["name"], &named["dependsOn"], &named["change"]),
            (&json!("trigger"), &json!("late"), &json!("sc.p"), &json!("new")),
            "{}",
            e.data()
        );
        assert_eq!(whole_of(server, &src), before, "{}", server.name);
    }
}

/// Before a whole replace, `inspectFile` names what it would lose of the objects it replaces:
/// their grants beyond the owner's and an owner other than the importing account (a replace
/// makes each object again as that account, without the grants); an object the importing
/// account owns names no owner.
#[test]
fn inspect_names_the_grants_and_owners_a_dump_replace_loses() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        // The role is dropped after the database that holds its grants.
        let role = dbee_testkit::unique("m4_lost");
        let _role = DropAtEnd::new(server, [format!("ROLE IF EXISTS \"{role}\"")]);
        dbee_testkit::psql(server, &format!("CREATE ROLE \"{role}\"")).unwrap();
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("lost-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        for sql in [
            "GRANT SELECT ON sc.p TO PUBLIC".to_owned(),
            format!("GRANT INSERT ON sc.c TO \"{role}\""),
            format!("ALTER FUNCTION sc.f(int) OWNER TO \"{role}\""),
        ] {
            psql_on(server, &src, &sql);
        }
        let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        let lost = said["replaces"]["lost"].as_array().cloned().unwrap_or_else(|| panic!("no lost: {said}"));
        let find = |object: &str| lost.iter().find(|l| l["object"] == json!(object)).cloned().unwrap_or_else(|| panic!("{object} not in {said}"));
        assert_eq!(find("sc.p")["grants"], json!(["PUBLIC SELECT"]), "{said}");
        assert_eq!(find("sc.p")["owner"], json!(""), "the importing account owns sc.p and keeps it: {said}");
        assert_eq!(find("sc.c")["grants"], json!([format!("{role} INSERT")]), "{said}");
        assert_eq!(find("sc.f(integer)")["owner"], json!(role), "{said}");
        assert!(!lost.iter().any(|l| l["object"] == json!("sc.v")), "the view has no grants and the importer owns it: {said}");
    }
}

// ---- an archive replacing the open database ------------------------------------------------------

/// dbee's own Export Database… as an archive (its default) replaces the database it was exported
/// from after that database changed: `inspectFile` says what the archive makes and what of it the
/// database has, with a token, nothing refused; the import given that token as `confirmed` names
/// the `pg_restore` that ran, and the whole database equals the exported state again.
#[test]
fn own_archive_export_replaces_the_database_it_came_from() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("own-{}.dump", server.name));
        export(&mut s, &path, json!({ "format": "archive" }));
        let dumped = whole_of(server, &src);
        for sql in WHOLE_CHANGES {
            psql_on(server, &src, sql);
        }
        assert_ne!(whole_of(server, &src), dumped);
        let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        let r = &said["replaces"];
        for name in ["sc.p", "sc.c", "sc.v", "sc.f", "sc.p_id_seq", "sc.p_name", "sc.mine", "keep.k"] {
            assert!(r["objects"].as_array().is_some_and(|o| o.contains(&json!(name))), "{}: {name} in {said}", server.name);
        }
        assert!(r["existed"].as_array().unwrap().contains(&json!("sc.p")), "{said}");
        assert_eq!(r["refused"], json!([]), "{said}");
        let token = r["token"].as_str().unwrap_or_else(|| panic!("no token: {said}")).to_owned();
        let done = s
            .run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": token }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!((&done["into"], &done["tool"]["tool"]), (&json!("replace"), &json!("pg_restore")), "{done}");
        assert!(done["replaced"]["objects"].as_array().unwrap().contains(&json!("keep.k")), "{done}");
        assert_eq!(whole_of(server, &src), dumped, "{}", server.name);
        assert_eq!(replacing(&s), None);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// An archive of the newest server, written by the newest `pg_dump` (a format pg_restore 14
/// cannot read), replaces a database on PostgreSQL 14 that holds the same objects: the newest
/// `pg_restore` writes it as SQL, and the database equals its state before it changed.
#[test]
fn the_newest_archive_replaces_a_database_on_14() {
    require_testdb!();
    let (old, new) = (pg14(), pgnew());
    let (mut s_new, _src_new, _gone_new) = source_database(new, &WHOLE_SETUP.map(String::from));
    let path = file(&s_new, "newest.dump");
    export(&mut s_new, &path, json!({ "format": "archive" }));
    let (mut s, src, _gone) = source_database(old, &WHOLE_SETUP.map(String::from));
    let dumped = whole_of(old, &src);
    for sql in WHOLE_CHANGES {
        psql_on(old, &src, sql);
    }
    import(&mut s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(whole_of(old, &src), dumped);
}

/// What a plain `--clean` file is refused for, an archive is refused for too, named by
/// `inspectFile` first and by the import, with the whole database as it was: a partition in
/// another schema of a partitioned table the archive replaces, a sequence outside it owned by one
/// of its columns, a view outside it that reads one of its tables.
#[test]
fn an_archive_replace_refuses_what_hangs_on_its_objects_outside_it() {
    require_testdb!();
    let pre = [
        "CREATE TABLE sc.pt (k int, v text) PARTITION BY RANGE (k)",
        "CREATE TABLE sc.pt1 PARTITION OF sc.pt FOR VALUES FROM (0) TO (10)",
        "INSERT INTO sc.pt VALUES (1, 'one')",
    ];
    let cases: [(&str, &[&str], (&str, &str)); 3] = [
        (
            "outside partition",
            &["CREATE TABLE keep.pt2 PARTITION OF sc.pt FOR VALUES FROM (10) TO (20)", "INSERT INTO sc.pt VALUES (15, 'kept')"],
            ("keep", "pt2"),
        ),
        ("outside owned sequence", &["CREATE SEQUENCE sc.s_extra OWNED BY sc.p.id", "SELECT setval('sc.s_extra', 42)"], ("sc", "s_extra")),
        ("outside view", &["CREATE VIEW keep.kv AS SELECT name FROM sc.p"], ("keep", "kv")),
    ];
    for server in [pg14(), pgnew()] {
        for (what, post, (schema, name)) in cases {
            let mut setup = WHOLE_SETUP.map(String::from).to_vec();
            setup.extend(pre.map(String::from));
            let (mut s, src, _gone) = source_database(server, &setup);
            let path = file(&s, &format!("archive-{}-{}.dump", what.replace(' ', "-"), server.name));
            pg_dump_sc(server, &src, &path, &["-Fc"]);
            for sql in post {
                psql_on(server, &src, sql);
            }
            let before = (whole_of(server, &src), more_of(server, &src));
            let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
            let refused = said["replaces"]["refused"].as_array().cloned().unwrap_or_default();
            assert!(
                refused.iter().any(|o| o["schema"] == json!(schema) && o["name"] == json!(name)),
                "{} {what}: inspectFile names {schema}.{name}: {said}",
                server.name
            );
            let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
            assert_eq!(e.code(), "replaceRefused", "{} {what}: {e} {}", server.name, e.data());
            let objects = e.data()["objects"].as_array().cloned().unwrap_or_default();
            assert!(objects.iter().any(|o| o["schema"] == json!(schema) && o["name"] == json!(name)), "{} {what}: {}", server.name, e.data());
            assert_eq!((whole_of(server, &src), more_of(server, &src)), before, "{} {what}", server.name);
            assert_eq!(replacing(&s), None, "{} {what}", server.name);
        }
    }
}

/// A session that looks for tools only in `tools`, connected to `db` on `server`, with `home` as
/// its one allowed folder.
fn stub_session(server: &'static Server, db: &str, tools: PathBuf, home: &dbee_testkit::TempHome) -> TestSession {
    let mut s = common::session_adjusted(|o| {
        o.allowed_targets = Some(vec![("127.0.0.1".into(), server.port)]);
        o.allowed_dirs = Some(vec![home.home.clone()]);
    });
    s.set_tool_dirs(vec![tools]);
    let mut config = server_config(server);
    config.database = db.to_owned();
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    s
}

/// A stand-in `pg_restore` that counts its runs in `count` beside it and runs `script` with the
/// run's number in `$n`; `first.sql` beside it is what the real `pg_restore --clean --if-exists`
/// of the server's major writes for `archive`.
fn counting_restore(server: &Server, archive: &Path, script: &str) -> PathBuf {
    let counted = format!("d=\"$(dirname \"$0\")\"\nn=$(cat \"$d/count\" 2>/dev/null || echo 0)\nn=$((n+1))\necho $n > \"$d/count\"\n{script}");
    let tools = stub_set(&counted, 0o755);
    let set = found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, server.major())
        .unwrap_or_else(|| panic!("no pg_restore {} on this machine", server.major()));
    let out =
        Command::new(set.path_of("pg_restore")).args(["--clean", "--if-exists", "-f"]).arg(tools.join("first.sql")).arg(archive).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    tools
}

/// The runs a [`counting_restore`] made, at most `at_least` waited for 20 s.
fn runs_reach(tools: &Path, at_least: u32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let n: u32 = std::fs::read_to_string(tools.join("count")).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        if n >= at_least {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "pg_restore ran {n} times, not {at_least}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// An archive replace runs `pg_restore` twice: once to learn what the archive makes, once for the
/// run inside the transaction. Whatever goes wrong with either run leaves the whole database as it
/// was: a second output that names an object the first did not (refused before it runs), a
/// `pg_restore` that fails or is killed partway through its first or second output (`toolFailed`),
/// and a cancel while either run writes (`cancelled`, without waiting for the tool). A stand-in
/// that writes the real output both times replaces.
#[test]
fn whatever_befalls_either_pg_restore_run_the_database_stays_as_it_was() {
    require_testdb!();
    // `half`: the first half of the real output, through the drops and into the first CREATEs.
    let half = "head -c $(( $(wc -c < \"$d/first.sql\") / 2 )) \"$d/first.sql\"";
    let cases: Vec<(&str, String, &str, u32)> = vec![
        (
            "second names more",
            "if [ $n = 1 ]; then cat \"$d/first.sql\"; else sed 's/^CREATE TABLE sc.c /DROP TABLE IF EXISTS keep.k;\\nCREATE TABLE sc.c /' \"$d/first.sql\"; fi\n".to_owned(),
            "dumpRefused",
            0,
        ),
        (
            "second names more, then sleeps",
            "if [ $n = 1 ]; then cat \"$d/first.sql\"; exit 0; fi\necho $$ > \"$d/pid\"\nsed 's/^CREATE TABLE sc.c /DROP TABLE IF EXISTS keep.k;\\nCREATE TABLE sc.c /' \"$d/first.sql\"\nexec sleep 60\n".to_owned(),
            "dumpRefused",
            0,
        ),
        ("first fails", format!("{half}\necho 'pg_restore: error: bad block' >&2\nexit 1\n"), "toolFailed", 0),
        ("first killed", format!("{half}\nkill -9 $$\n"), "toolFailed", 0),
        ("first cancelled", format!("{half}\nexec sleep 60\n"), "cancelled", 1),
        (
            "second fails",
            format!("if [ $n = 1 ]; then cat \"$d/first.sql\"; exit 0; fi\n{half}\necho 'pg_restore: error: bad block' >&2\nexit 1\n"),
            "toolFailed",
            0,
        ),
        ("second killed", format!("if [ $n = 1 ]; then cat \"$d/first.sql\"; exit 0; fi\n{half}\nkill -9 $$\n"), "toolFailed", 0),
        ("second cancelled", format!("if [ $n = 1 ]; then cat \"$d/first.sql\"; exit 0; fi\n{half}\nexec sleep 60\n"), "cancelled", 2),
    ];
    for server in [pg14(), pgnew()] {
        let (_s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let home = dbee_testkit::temp_home(None, None);
        let archive = home.home.join("sc.dump");
        pg_dump_sc(server, &src, &archive, &["-Fc"]);
        let dumped = whole_of(server, &src);
        for sql in WHOLE_CHANGES {
            psql_on(server, &src, sql);
        }
        let before = whole_of(server, &src);
        // The token comes from a `pg_restore` that works: each case's own runs are the job's.
        let good = counting_restore(server, &archive, "cat \"$d/first.sql\"\n");
        let mut s = stub_session(server, &src, good, &home);
        let said = s.run_blocking("database.inspectFile", json!({ "path": archive }), T).unwrap();
        let token = said["replaces"]["token"].as_str().unwrap_or_else(|| panic!("no token: {said}")).to_owned();
        for (what, script, code, cancel_at) in &cases {
            let tools = counting_restore(server, &archive, script);
            let mut s = stub_session(server, &src, tools.clone(), &home);
            let began = std::time::Instant::now();
            let job = started(&mut s, json!({ "path": archive, "into": "replace", "confirmed": token }));
            if *cancel_at > 0 {
                runs_reach(&tools, *cancel_at);
                std::thread::sleep(std::time::Duration::from_millis(500));
                let asked = std::time::Instant::now();
                s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
                let e = s.wait(job, T).unwrap_err();
                assert_eq!(e.code(), *code, "{} {what}: {e} {}", server.name, e.data());
                assert!(asked.elapsed() < std::time::Duration::from_secs(10), "{} {what}: the cancel waited for the tool", server.name);
            } else {
                let e = s.wait(job, T).unwrap_err();
                assert_eq!(e.code(), *code, "{} {what}: {e} {}", server.name, e.data());
            }
            // A stand-in that keeps its output open after the statement dbee refuses: the refusal
            // answers at once, and the tool does not outlive it.
            if let Ok(pid) = std::fs::read_to_string(tools.join("pid")) {
                assert!(began.elapsed() < std::time::Duration::from_secs(10), "{} {what}: the refusal waited for the tool", server.name);
                let proc = PathBuf::from(format!("/proc/{}", pid.trim()));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while proc.exists() {
                    assert!(std::time::Instant::now() < deadline, "{} {what}: the tool still runs", server.name);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            assert_eq!(whole_of(server, &src), before, "{} {what}", server.name);
            assert_eq!(replacing(&s), None, "{} {what}", server.name);
            assert_eq!(s.inspect()["transfers"], json!([]), "{} {what}", server.name);
        }
        let tools = counting_restore(server, &archive, "cat \"$d/first.sql\"\n");
        let mut s = stub_session(server, &src, tools.clone(), &home);
        import(&mut s, json!({ "path": archive, "into": "replace", "confirmed": token }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(std::fs::read_to_string(tools.join("count")).unwrap().trim(), "2", "{}", server.name);
        assert_eq!(whole_of(server, &src), dumped, "{}", server.name);
    }
}

/// The server's error on a statement of an archive answers the import, though `pg_restore`, still
/// writing the rows after it when dbee stops the run and ends it, has died by then: the user reads
/// what the server said, not that the tool failed.
#[test]
fn the_servers_error_answers_though_pg_restore_was_ended_after_it() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let ghost = dbee_testkit::unique("m4_ghost");
        let _role = DropAtEnd::new(server, [format!("ROLE IF EXISTS \"{ghost}\"")]);
        dbee_testkit::psql(server, &format!("CREATE ROLE \"{ghost}\"")).unwrap_or_else(|e| panic!("{}: {e}", server.name));
        let setup = [
            "CREATE SCHEMA sc".to_owned(),
            "CREATE TABLE sc.big (a int, t text)".to_owned(),
            format!("ALTER TABLE sc.big OWNER TO \"{ghost}\""),
            "INSERT INTO sc.big SELECT g, repeat('x', 100) FROM generate_series(1, 300000) g".to_owned(),
        ];
        let (mut s, src, _gone) = source_database(server, &setup);
        let path = file(&s, &format!("ghost-{}.dump", server.name));
        pg_dump_sc(server, &src, &path, &["-Fc"]);
        psql_on(server, &src, "ALTER TABLE sc.big OWNER TO postgres");
        dbee_testkit::psql(server, &format!("DROP ROLE \"{ghost}\"")).unwrap_or_else(|e| panic!("{}: {e}", server.name));
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name, "keepOwners": true }));
        assert_eq!(e.code(), "server", "{}: {e} {}", server.name, e.data());
        assert_eq!(e.data()["serverCode"], "42704", "{}: {}", server.name, e.data());
        assert!(e.to_string().contains(&ghost), "{}: {e}", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]), "{}", server.name);
    }
}

// ---- picking tables from an archive --------------------------------------------------------------

/// The source of the picking tests: in schema `sc`, `p` (a serial key, a check, an index, a
/// trigger on a function, a comment, rows), `c` referencing it, a partitioned `pt` with two
/// levels of partitions and an index, and `other` beside them.
const PICK_P: [&str; 10] = [
    "CREATE SCHEMA sc",
    "CREATE TABLE sc.p (id serial PRIMARY KEY, name text CHECK (name <> ''))",
    "CREATE INDEX p_name ON sc.p (name)",
    "CREATE FUNCTION sc.stamp() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN NEW.name := coalesce(NEW.name, 'none'); RETURN NEW; END$$",
    "CREATE TRIGGER stamp BEFORE INSERT ON sc.p FOR EACH ROW EXECUTE FUNCTION sc.stamp()",
    "COMMENT ON TABLE sc.p IS 'picked'",
    "INSERT INTO sc.p (name) VALUES ('a'), ('b;'' DROP TABLE sc.other; --')",
    "SELECT setval('sc.p_id_seq', 40)",
    "CREATE TABLE sc.c (id int PRIMARY KEY, p int)",
    "INSERT INTO sc.c VALUES (1, 1), (2, 2)",
];
const PICK_FK: &str = "ALTER TABLE sc.c ADD CONSTRAINT c_p FOREIGN KEY (p) REFERENCES sc.p (id)";
const PICK_PT: [&str; 6] = [
    "CREATE TABLE sc.pt (k int, v text) PARTITION BY RANGE (k)",
    "CREATE TABLE sc.pt1 PARTITION OF sc.pt FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k)",
    "CREATE TABLE sc.pt1a PARTITION OF sc.pt1 FOR VALUES FROM (0) TO (5)",
    "CREATE TABLE sc.pt2 PARTITION OF sc.pt FOR VALUES FROM (10) TO (20)",
    "CREATE INDEX pt_k ON sc.pt (k)",
    "INSERT INTO sc.pt VALUES (1, 'one'), (15, 'fifteen')",
];
const PICK_OTHER: [&str; 2] = ["CREATE TABLE sc.other (x int)", "INSERT INTO sc.other VALUES (7)"];

/// Everything of the picking tests' source, in order.
fn pick_source() -> Vec<String> {
    let mut all: Vec<String> = PICK_P.iter().map(|s| (*s).to_owned()).collect();
    all.push(PICK_FK.to_owned());
    all.extend(PICK_PT.map(String::from));
    all.extend(PICK_OTHER.map(String::from));
    all
}

/// An import of `tables` picked from `archive` into a new database, which then equals, by
/// [`whole_of`], a database made by `expected` alone.
fn picked_equals(s: &mut TestSession, server: &'static Server, archive: &Path, tables: Json, expected: &[String], what: &str) {
    let (name, _one, _drop) = new_database(server);
    let done = s
        .run_blocking("database.import", json!({ "path": archive, "into": "new", "name": name, "tables": tables }), T)
        .unwrap_or_else(|e| panic!("{} {what}: {e} [{}] {}", server.name, e.code(), e.data()));
    let (_e, expect, _gone) = source_database(server, expected);
    assert_eq!(whole_of(server, &name), whole_of(server, &expect), "{} {what}: {done}", server.name);
}

/// A table picked from dbee's own archive goes into a new database with its key, check, index,
/// trigger and the function it calls, its comment, its owned sequence at its value, and its
/// rows; nothing of the tables not picked, no foreign key to one. Picked with the table it
/// references, the foreign key comes too. The answer names the tables restored.
#[test]
fn picked_table_keeps_key_index_constraints_sequence() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, _src, _gone) = source_database(server, &pick_source());
        let archive = file(&s, &format!("pick-{}.dump", server.name));
        export(&mut s, &archive, json!({ "format": "archive" }));
        let said = facts(&mut s, &archive);
        assert!(said["tables"].as_array().unwrap().contains(&json!({ "schema": "sc", "table": "p" })), "{said}");
        let p: Vec<String> = PICK_P[..8].iter().map(|s| (*s).to_owned()).collect();
        picked_equals(&mut s, server, &archive, json!([{ "schema": "sc", "table": "p" }]), &p, "p alone");
        let mut c: Vec<String> = vec![PICK_P[0].to_owned()];
        c.extend(PICK_P[8..].iter().map(|s| (*s).to_owned()));
        picked_equals(&mut s, server, &archive, json!([{ "schema": "sc", "table": "c" }]), &c, "c alone: no key to p");
        let mut both: Vec<String> = PICK_P.iter().map(|s| (*s).to_owned()).collect();
        both.push(PICK_FK.to_owned());
        picked_equals(&mut s, server, &archive, json!([{ "schema": "sc", "table": "c" }, { "schema": "sc", "table": "p" }]), &both, "c and p");
    }
}

/// A table picked from an archive into a new database without the tables its policy, rule and
/// foreign key also reach: the answer's `pickLeftOut` names each, with what it needs, and the view
/// on it; picked with those tables, only the view is left out. A whole import has no
/// `pickLeftOut`.
#[test]
fn a_pick_into_a_new_database_names_what_it_leaves_out() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.tenants (id int PRIMARY KEY)",
        "CREATE TABLE sc.audit (note text)",
        "CREATE TABLE sc.docs (id int PRIMARY KEY, tenant int REFERENCES sc.tenants (id))",
        "ALTER TABLE sc.docs ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY mine ON sc.docs AS RESTRICTIVE USING (tenant IN (SELECT id FROM sc.tenants))",
        "CREATE RULE noted AS ON INSERT TO sc.docs DO ALSO INSERT INTO sc.audit VALUES ('doc')",
        "CREATE VIEW sc.docs_v AS SELECT id FROM sc.docs",
    ];
    for server in [pg14(), pgnew()] {
        let (mut s, _src, _gone) = source_database(server, &setup.map(String::from));
        let archive = file(&s, &format!("leftout-{}.dump", server.name));
        export(&mut s, &archive, json!({ "format": "archive" }));
        let (name, _one, _drop) = new_database(server);
        let done = s
            .run_blocking(
                "database.import",
                json!({ "path": archive, "into": "new", "name": name, "tables": [{ "schema": "sc", "table": "docs" }] }),
                T,
            )
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        let left = &done["pickLeftOut"];
        let kinds: Vec<(&str, &str)> =
            left["listed"].as_array().unwrap().iter().map(|l| (l["kind"].as_str().unwrap(), l["why"].as_str().unwrap())).collect();
        for (kind, needs) in [("policy", "sc.tenants"), ("rule", "sc.audit"), ("foreign key", "sc.tenants"), ("view", "only the picked tables")] {
            assert!(kinds.iter().any(|(k, why)| *k == kind && why.contains(needs)), "{} {kind}: {done}", server.name);
        }
        assert_eq!(left["count"], json!(4), "{}: {done}", server.name);
        drop((_one, _drop));
        let (name, _one, _drop) = new_database(server);
        let all = json!([{ "schema": "sc", "table": "docs" }, { "schema": "sc", "table": "tenants" }, { "schema": "sc", "table": "audit" }]);
        let done = s
            .run_blocking("database.import", json!({ "path": archive, "into": "new", "name": name, "tables": all }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["pickLeftOut"]["count"], json!(1), "{}: the view: {done}", server.name);
        assert_eq!(done["pickLeftOut"]["listed"][0]["name"], json!("docs_v"), "{}: {done}", server.name);
        drop((_one, _drop));
        let (name, _one, _drop) = new_database(server);
        let done = s
            .run_blocking("database.import", json!({ "path": archive, "into": "new", "name": name }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["pickLeftOut"], Json::Null, "{}: {done}", server.name);
    }
}

/// A partitioned table picked brings its partitions at every level, attached, with their rows
/// and the index; a partition picked without its partitioned table is refused by name before
/// anything is made.
#[test]
fn partition_attach_kept() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, _src, _gone) = source_database(server, &pick_source());
        let archive = file(&s, &format!("pick-pt-{}.dump", server.name));
        export(&mut s, &archive, json!({ "format": "archive" }));
        let mut pt = vec![PICK_P[0].to_owned()];
        pt.extend(PICK_PT.map(String::from));
        picked_equals(&mut s, server, &archive, json!([{ "schema": "sc", "table": "pt" }]), &pt, "pt");
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": archive, "into": "new", "name": name, "tables": [{ "schema": "sc", "table": "pt1a" }] }));
        assert_eq!((e.code(), e.data()["why"]["code"].as_str()), ("dumpRefused", Some("cannotPlace")), "{}: {e} {}", server.name, e.data());
        assert_eq!(e.data()["object"], "sc.pt1a", "{}", e.data());
        assert!(e.to_string().contains("sc.pt1"), "{e}");
        assert_eq!(ours(server), Vec::<String>::new(), "{}", server.name);
    }
}

/// A foreign key comes only when both of its tables are picked (`fk_kept_only_when_both_ends_exist`
/// is shown inside [`picked_table_keeps_key_index_constraints_sequence`]); a table the archive
/// does not hold and a plain file are refused, and an archive whose table of contents cannot be
/// read whole refuses picking: each before anything is made.
#[test]
fn unparsable_toc_refuses_picking() {
    require_testdb!();
    let server = pg14();
    let (mut s, _src, _gone) = source_database(server, &pick_source());
    let archive = file(&s, "pick-cut.dump");
    export(&mut s, &archive, json!({ "format": "archive" }));
    let bytes = std::fs::read(&archive).unwrap();
    let cut = file(&s, "cut.dump");
    std::fs::write(&cut, &bytes[..400.min(bytes.len())]).unwrap();
    let plain = file(&s, "pick.sql");
    export(&mut s, &plain, json!({ "format": "sql" }));
    let picked = json!([{ "schema": "sc", "table": "p" }]);
    let cases = [
        (cut, picked.clone(), "dumpRefused", Some("listingUnread")),
        (archive.clone(), json!([{ "schema": "sc", "table": "nope" }]), "dumpRefused", Some("cannotPlace")),
        (plain, picked, "badParams", None),
    ];
    for (path, tables, code, why) in cases {
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name, "tables": tables }));
        assert_eq!((e.code(), e.data()["why"]["code"].as_str()), (code, why), "{}: {e} {}", path.display(), e.data());
        assert_eq!(ours(server), Vec::<String>::new(), "{}", path.display());
    }
}

/// Tables picked from dbee's own archive replace those tables in the open database, and only
/// them: `inspectFile` with the same `tables` names the tables restored (`picked`), lists in
/// `objects` what they bring and nothing else of the archive, and refuses nothing; the import
/// confirmed with its token leaves the database equal to its exported state for those tables
/// and as it was for the rest. A table picked that another table's foreign key references,
/// without that table, is refused naming that table, with the database as it was.
#[test]
fn picked_tables_replace_only_themselves_in_the_open_database() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &pick_source());
        let archive = file(&s, &format!("pick-replace-{}.dump", server.name));
        export(&mut s, &archive, json!({ "format": "archive" }));
        let kept = "UPDATE sc.other SET x = 8";
        for sql in [
            "UPDATE sc.p SET name = 'changed'",
            "ALTER TABLE sc.p ADD COLUMN extra int",
            "DROP INDEX sc.p_name",
            "DELETE FROM sc.c",
            "DELETE FROM sc.pt",
            kept,
        ] {
            psql_on(server, &src, sql);
        }
        // sc.p alone: sc.c's key references it.
        let before = whole_of(server, &src);
        let p_alone = json!([{ "schema": "sc", "table": "p" }]);
        let said = s.run_blocking("database.inspectFile", json!({ "path": archive, "tables": p_alone }), T).unwrap();
        let named_c = |objects: &Json| objects.as_array().is_some_and(|o| o.iter().any(|x| x["schema"] == "sc" && x["name"] == "c"));
        assert!(named_c(&said["replaces"]["refused"]), "{}: {said}", server.name);
        let e = import_err(&mut s, json!({ "path": archive, "into": "replace", "tables": p_alone }));
        assert_eq!(e.code(), "replaceRefused", "{}: {e} {}", server.name, e.data());
        assert!(named_c(&e.data()["objects"]), "{}", e.data());
        assert_eq!(whole_of(server, &src), before, "{}", server.name);

        let picked = json!([{ "schema": "sc", "table": "p" }, { "schema": "sc", "table": "c" }, { "schema": "sc", "table": "pt" }]);
        let said = s.run_blocking("database.inspectFile", json!({ "path": archive, "tables": picked }), T).unwrap();
        let r = &said["replaces"];
        let names: Vec<&str> =
            r["picked"].as_array().unwrap_or_else(|| panic!("no picked: {said}")).iter().map(|t| t["table"].as_str().unwrap()).collect();
        for t in ["p", "c", "pt", "pt1", "pt1a", "pt2"] {
            assert!(names.contains(&t), "{}: {t} in {said}", server.name);
        }
        let objects = r["objects"].as_array().unwrap();
        for name in ["sc.p", "sc.c", "sc.p_id_seq", "sc.p_name", "sc.pt1a"] {
            assert!(objects.contains(&json!(name)), "{}: {name} in {said}", server.name);
        }
        assert!(!objects.contains(&json!("sc.other")), "{}: {said}", server.name);
        assert_eq!(r["refused"], json!([]), "{said}");
        let token = r["token"].as_str().unwrap().to_owned();
        let done = s
            .run_blocking("database.import", json!({ "path": archive, "into": "replace", "tables": picked, "confirmed": token }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["replaced"]["picked"].as_array().map(Vec::len), Some(6), "{done}");
        let mut expected = pick_source();
        expected.push(kept.to_owned());
        let (_e, expect, _gone2) = source_database(server, &expected);
        assert_eq!(whole_of(server, &src), whole_of(server, &expect), "{}", server.name);
    }
}

/// The rows an import and a replace answer are the rows stored: a dump's `SELECT
/// pg_catalog.setval(…)` and `set_config(…)` answer a row each, which is no row of a table.
#[test]
fn the_rows_counted_are_the_rows_stored_not_a_dumps_selects() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE SCHEMA sc", "CREATE TABLE sc.a (id serial PRIMARY KEY, name text)", "INSERT INTO sc.a (name) VALUES ('x'), ('y')"];
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let rows = file(&s, &format!("rows-{}.sql", server.name));
        pg_dump_sc(server, &src, &rows, &["--data-only"]);
        let done = import(&mut s, json!({ "path": rows, "into": "replace", "schema": "sc" }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["rows"], json!(2), "{} rows replace: {done}", server.name);
        let archive = file(&s, &format!("rows-{}.dump", server.name));
        pg_dump_sc(server, &src, &archive, &["-Fc"]);
        let (name, _one, _drop) = new_database(server);
        let done = import(&mut s, json!({ "path": archive, "into": "new", "name": name }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["rows"], json!(2), "{} archive into new: {done}", server.name);
    }
}

/// The inspection of a file of rows answers what its replace will do with the foreign keys onto
/// its tables: every key of a table outside the file, in any schema, is named in
/// `replaces.refused`, and the replace refuses naming each; a key between two tables the same file
/// fills refuses nothing, and that replace runs.
#[test]
fn a_rows_inspection_names_every_key_that_refuses_its_replace() {
    require_testdb!();
    let server = pg14();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.p (id int PRIMARY KEY)",
        "CREATE TABLE sc.c (id int, p int REFERENCES sc.p (id))",
        "CREATE SCHEMA other",
        "CREATE TABLE other.child (id int REFERENCES sc.p (id))",
        "CREATE TABLE sc.q (id int PRIMARY KEY)",
        "CREATE TABLE sc.r (id int, q int REFERENCES sc.q (id))",
        "INSERT INTO sc.q VALUES (1)",
        "INSERT INTO sc.r VALUES (1, 1)",
    ];
    let (mut s, _src, _gone) = source_database(server, &setup.map(String::from));
    let rows = |inserts: &str| format!("-- dbee rows export (PostgreSQL)\n{inserts}-- dbee rows export complete\n");
    let path = file(&s, "keys.sql");
    std::fs::write(&path, rows("INSERT INTO \"p\" (\"id\") VALUES (1);\n")).unwrap();
    let said = s.run_blocking("database.inspectFile", json!({ "path": path, "schema": "sc" }), T).unwrap();
    let mut named: Vec<String> = said["replaces"]["refused"]
        .as_array()
        .unwrap_or_else(|| panic!("no refusal: {said}"))
        .iter()
        .map(|o| {
            format!(
                "{} {}.{} {}",
                o["kind"].as_str().unwrap(),
                o["schema"].as_str().unwrap(),
                o["name"].as_str().unwrap(),
                o["dependsOn"].as_str().unwrap()
            )
        })
        .collect();
    named.sort();
    assert_eq!(named, ["foreignKey other.child.child_id_fkey sc.p", "foreignKey sc.c.c_p_fkey sc.p"], "{said}");
    let token = said["replaces"]["token"].as_str().unwrap().to_owned();
    let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc", "confirmed": token }));
    assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("fillReferencingTables")), "{e} {}", e.data());
    for key in ["other.child.child_id_fkey", "sc.c.c_p_fkey"] {
        assert!(e.to_string().contains(key), "{key}: {e}");
    }
    let both = file(&s, "both.sql");
    std::fs::write(&both, rows("INSERT INTO \"q\" (\"id\") VALUES (2);\nINSERT INTO \"r\" (\"id\", \"q\") VALUES (2, 2);\n")).unwrap();
    let said = s.run_blocking("database.inspectFile", json!({ "path": both, "schema": "sc" }), T).unwrap();
    assert!(said["replaces"]["refused"].as_array().is_none_or(Vec::is_empty), "{said}");
    let token = said["replaces"]["token"].as_str().unwrap().to_owned();
    import(&mut s, json!({ "path": both, "into": "replace", "schema": "sc", "confirmed": token }))
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
}

/// A refused replace says what to do in words of their own, not the refusal's again, and names a
/// foreign key with its schema and table: a file of rows filling a table that another table's
/// key references; a whole dump without DROPs that makes an operator.
#[test]
fn a_refused_replace_says_what_to_do_and_names_the_key_with_its_schema() {
    require_testdb!();
    let server = pg14();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.p (id int PRIMARY KEY)",
        "CREATE SCHEMA other",
        "CREATE TABLE other.child (id int REFERENCES sc.p (id))",
    ];
    let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
    let path = file(&s, "refs.sql");
    std::fs::write(&path, "-- dbee rows export (PostgreSQL)\nINSERT INTO \"p\" (\"id\") VALUES (1);\n-- dbee rows export complete\n").unwrap();
    let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
    let what = e.data()["whatToDo"].clone();
    assert_eq!((e.code(), &what["code"]), ("replaceRefused", &json!("fillReferencingTables")), "{e} {}", e.data());
    assert!(e.to_string().contains("other.child.child_id_fkey"), "{e}");
    assert!(what["message"].as_str().unwrap().starts_with("Export the referencing tables"), "{what}");
    let plain = file(&s, "plain.sql");
    pg_dump_args(server, &src, &plain, &["--schema=sc"]);
    let text = std::fs::read_to_string(&plain).unwrap();
    std::fs::write(&plain, at_end(&text, "CREATE OPERATOR sc.=== (LEFTARG = integer, RIGHTARG = integer, FUNCTION = int4eq);")).unwrap();
    let e = import_err(&mut s, json!({ "path": plain, "into": "replace" }));
    let what = e.data()["whatToDo"].clone();
    assert_eq!(what["code"], "useCleanFile", "{e} {}", e.data());
    assert!(what["message"].as_str().unwrap().contains("archive"), "{what}");
    assert!(!e.to_string().starts_with(what["message"].as_str().unwrap()), "{e}");
}

/// A new database that a failed import could not drop afterwards is named in the answer:
/// `leftDatabase` in its data and a sentence in its message. The session dbee would drop it from
/// is ended by the server while `pg_restore` still writes; then `pg_restore` fails.
#[test]
fn a_new_database_a_failed_import_could_not_drop_is_named() {
    require_testdb!();
    let server = pg14();
    let (_s0, src, _gone) = source_database(server, &["CREATE TABLE t (a int)".to_owned()]);
    let home = dbee_testkit::temp_home(None, None);
    let archive = home.home.join("left.dump");
    pg_dump_args(server, &src, &archive, &["-Fc"]);
    let script = format!(
        "d=\"$(dirname \"$0\")\"\ncat <<'DUMP'\n{PG_HEAD}CREATE TABLE public.made (a int);\nDUMP\ni=0\nwhile [ ! -e \"$d/go\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\necho 'pg_restore: error: bad block' >&2\nexit 1\n"
    );
    let tools = stub_set(&script, 0o755);
    let mut s = stub_session(server, &src, tools.clone(), &home);
    let (name, _one, _drop) = new_database(server);
    let job = started(&mut s, json!({ "path": archive, "into": "new", "name": name }));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ours(server).contains(&name) {
        assert!(std::time::Instant::now() < deadline, "the new database was never made");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    psql_on(server, "postgres", &format!("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = '{src}'"));
    std::fs::write(tools.join("go"), "").unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.data()["leftDatabase"], json!(name), "{e} {}", e.data());
    assert!(e.to_string().contains(&format!("The new database {name} could not be dropped")), "{e}");
}

/// An open table tab of a table whose rows a replace deleted and filled again shows the file's
/// rows once the replace has ended, without a refresh by hand.
#[test]
fn an_open_tab_of_a_replaced_table_shows_the_files_rows() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE SCHEMA sc", "CREATE TABLE sc.notes (id int PRIMARY KEY, b text)", "INSERT INTO sc.notes VALUES (1, 'old')"];
        let (mut s, _src, _gone) = source_database(server, &setup.map(String::from));
        common::open_table(&mut s, "sc", "notes");
        let cells = |s: &mut TestSession| common::run(s, "table.read", json!({}))["rows"].clone();
        assert_eq!(cells(&mut s), json!([["1", "old"]]), "{}", server.name);
        let path = file(&s, "notes.sql");
        std::fs::write(&path, "-- dbee rows export (PostgreSQL)\nINSERT INTO \"notes\" (\"id\", \"b\") VALUES\n  (CAST('20' AS integer), CAST('new' AS text));\n-- dbee rows export complete\n").unwrap();
        import(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while cells(&mut s) != json!([["20", "new"]]) {
            assert!(std::time::Instant::now() < deadline, "{}: the tab still shows {}", server.name, cells(&mut s));
            let _ = s.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// A whole replace refuses, before anything changes and naming it, whatever a `DROP` of the
/// file's objects would take along outside the file, whatever its class: a statistics object on
/// a table the file replaces (in another schema, and in the file's own schema), a publication's
/// hold on such a table, an event trigger running a function the file replaces, an extension
/// holding a function the file replaces. A publication of all tables, and (PostgreSQL 15 and
/// newer) of the tables of the file's schema, hold no table by name: the replace goes through and
/// the table is in them again afterwards. Each on pg14 and the newest, the whole database
/// compared.
#[test]
fn a_whole_replace_refuses_whatever_a_drop_takes_along_of_any_class() {
    require_testdb!();
    let pre = ["CREATE FUNCTION sc.evf() RETURNS event_trigger LANGUAGE plpgsql AS $$BEGIN END$$"];
    let pubs = |server: &Server, db: &str| {
        psql_on(
            server,
            db,
            "SELECT coalesce(string_agg(pubname || ':' || schemaname || '.' || tablename, ',' ORDER BY pubname, schemaname, tablename), '') FROM pg_publication_tables",
        )
    };
    for server in [pg14(), pgnew()] {
        let evt = dbee_testkit::unique("m4_evt");
        let publication = dbee_testkit::unique("m4_pub");
        let mut cases: Vec<(&str, Vec<String>, Option<(&str, &str)>)> = vec![
            ("statistics outside", vec!["CREATE STATISTICS keep.st ON id, name FROM sc.p".into()], Some(("statistics object", "st"))),
            ("statistics in the file's schema", vec!["CREATE STATISTICS sc.st2 ON id, name FROM sc.p".into()], Some(("statistics object", "st2"))),
            ("publication of the table", vec![format!("CREATE PUBLICATION {publication} FOR TABLE sc.p")], Some(("publication relation", ""))),
            (
                "event trigger",
                vec![format!("CREATE EVENT TRIGGER {evt} ON ddl_command_start EXECUTE FUNCTION sc.evf()")],
                Some(("event trigger", "")),
            ),
            (
                "extension holding a file's function",
                vec!["CREATE EXTENSION IF NOT EXISTS citext SCHEMA keep".into(), "ALTER EXTENSION citext ADD FUNCTION sc.f(int)".into()],
                Some(("extension", "citext")),
            ),
            ("publication of all tables", vec![format!("CREATE PUBLICATION {publication} FOR ALL TABLES")], None),
        ];
        if server.major() >= 15 {
            cases.push(("publication of the schema", vec![format!("CREATE PUBLICATION {publication} FOR TABLES IN SCHEMA sc")], None));
        }
        for (what, post, refused) in cases {
            let mut setup = WHOLE_SETUP.map(String::from).to_vec();
            setup.extend(pre.map(String::from));
            let (mut s, src, _gone) = source_database(server, &setup);
            let path = file(&s, &format!("any-{}-{}.sql", what.replace(' ', "-"), server.name));
            pg_dump_sc(server, &src, &path, &["--clean"]);
            let dumped = whole_of(server, &src);
            for sql in &post {
                psql_on(server, &src, sql);
            }
            let before = (whole_of(server, &src), more_of(server, &src), pubs(server, &src));
            let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
            let listed = said["replaces"]["refused"].as_array().cloned().unwrap_or_default();
            let named =
                |objects: &[Json], (kind, name): (&str, &str)| objects.iter().any(|o| o["kind"] == kind && (name.is_empty() || o["name"] == name));
            match refused {
                Some(one) => {
                    assert!(named(&listed, one), "{} {what}: inspectFile names {one:?}: {said}", server.name);
                    let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
                    assert_eq!(e.code(), "replaceRefused", "{} {what}: {e} {}", server.name, e.data());
                    let objects = e.data()["objects"].as_array().cloned().unwrap_or_default();
                    assert!(named(&objects, one), "{} {what}: {}", server.name, e.data());
                    assert_eq!((whole_of(server, &src), more_of(server, &src), pubs(server, &src)), before, "{} {what}", server.name);
                }
                None => {
                    assert_eq!(listed, Vec::<Json>::new(), "{} {what}: {said}", server.name);
                    import(&mut s, json!({ "path": path, "into": "replace" }))
                        .unwrap_or_else(|e| panic!("{} {what}: {e} [{}] {}", server.name, e.code(), e.data()));
                    assert_eq!(whole_of(server, &src), dumped, "{} {what}", server.name);
                    assert_eq!(pubs(server, &src), before.2, "{} {what}: the publication holds the same tables", server.name);
                }
            }
            assert_eq!(replacing(&s), None, "{} {what}", server.name);
            if what.starts_with("event") {
                psql_on(server, &src, &format!("DROP EVENT TRIGGER {evt}"));
            }
        }
    }
}

/// A view the file makes, owned by a role that may only read its base table, does not fail the
/// replace: views are not locked before the first DROP (a `LOCK TABLE` on a view checks its
/// owner's rights on the base tables), their DROP locks them. The database then equals the dump.
#[test]
fn a_view_owned_by_another_role_does_not_fail_the_replace() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let role = dbee_testkit::unique("m4_viewer");
        let _role = DropAtEnd::new(server, [format!("ROLE IF EXISTS \"{role}\"")]);
        dbee_testkit::psql(server, &format!("CREATE ROLE \"{role}\"")).unwrap();
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("viewer-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean", "--no-owner"]);
        let dumped = whole_of(server, &src);
        for sql in [
            format!("GRANT USAGE ON SCHEMA sc TO \"{role}\""),
            format!("GRANT SELECT ON sc.p TO \"{role}\""),
            format!("ALTER VIEW sc.v OWNER TO \"{role}\""),
            "UPDATE sc.p SET name = 'changed'".to_owned(),
        ] {
            psql_on(server, &src, &sql);
        }
        import(&mut s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(whole_of(server, &src), dumped, "{}", server.name);
    }
}

/// A partitioned table with a primary key and a unique index, partitioned two levels deep and
/// with a partition in another schema, replaces from a real `pg_dump --clean` of both schemas
/// (with and without `--if-exists`), and the database equals the dumped state. The dump drops each
/// partition's copy of the key on its own, which the server refuses (42P16: an inherited
/// constraint); the table's own DROP takes that copy along, so the replace leaves that statement
/// out and names it in `leftOut`. Dumped without the other schema, that partition is refused by
/// name and nothing changes.
#[test]
fn a_partitioned_table_with_a_key_replaces_from_a_real_clean_dump() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE SCHEMA sc2",
        "CREATE TABLE sc.pt (k int, v text, PRIMARY KEY (k)) PARTITION BY RANGE (k)",
        "CREATE UNIQUE INDEX pt_kv ON sc.pt (k, v)",
        "CREATE TABLE sc.pt1 PARTITION OF sc.pt FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k)",
        "CREATE TABLE sc.pt1a PARTITION OF sc.pt1 FOR VALUES FROM (0) TO (5)",
        "CREATE TABLE sc.pt2 PARTITION OF sc.pt FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE sc2.pt3 PARTITION OF sc.pt FOR VALUES FROM (20) TO (30)",
        "INSERT INTO sc.pt VALUES (1, 'a'), (15, 'b'), (25, 'c')",
    ];
    for server in [pg14(), pgnew()] {
        for extra in [&["--clean"][..], &["--clean", "--if-exists"]] {
            let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
            let path = file(&s, &format!("pk-parts-{}-{}.sql", server.name, extra.len()));
            pg_dump_args(server, &src, &path, &[extra, &["--schema=sc", "--schema=sc2"][..]].concat());
            let only_sc = file(&s, &format!("pk-parts-sc-{}-{}.sql", server.name, extra.len()));
            pg_dump_args(server, &src, &only_sc, &[extra, &["--schema=sc"][..]].concat());
            let dumped = whole_of(server, &src);
            psql_on(server, &src, "UPDATE sc.pt SET v = 'changed'");
            psql_on(server, &src, "INSERT INTO sc.pt VALUES (2, 'new')");
            let before = whole_of(server, &src);
            let e = import_err(&mut s, json!({ "path": only_sc, "into": "replace" }));
            assert_eq!(e.code(), "replaceRefused", "{} {extra:?}: {e} {}", server.name, e.data());
            let objects = e.data()["objects"].as_array().cloned().unwrap_or_default();
            assert!(objects.iter().any(|o| o["schema"] == "sc2" && o["name"] == "pt3"), "{} {extra:?}: {}", server.name, e.data());
            assert_eq!(whole_of(server, &src), before, "{} {extra:?}: a refused replace changes nothing", server.name);
            let done = import(&mut s, json!({ "path": path, "into": "replace" }))
                .unwrap_or_else(|e| panic!("{} {extra:?}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(whole_of(server, &src), dumped, "{} {extra:?}", server.name);
            let left = done["replaced"]["leftOut"].as_array().cloned().unwrap_or_else(|| panic!("no leftOut: {done}"));
            for (object, with) in
                [("sc.pt1.pt1_pkey", "sc.pt"), ("sc.pt1a.pt1a_pkey", "sc.pt1"), ("sc.pt2.pt2_pkey", "sc.pt"), ("sc2.pt3.pt3_pkey", "sc.pt")]
            {
                assert!(
                    left.contains(&json!({ "kind": "constraint", "object": object, "takenWith": with })),
                    "{} {extra:?}: {object} left out: {done}",
                    server.name
                );
            }
            assert!(left.iter().all(|l| l["kind"] == "constraint" || l["kind"] == "index"), "{done}");
            assert!(!left.iter().any(|l| l["object"] == "sc.pt.pt_pkey"), "the parent's own key is dropped as the file says: {done}");
        }
    }
}

/// A new database is made from `template0`, as the PostgreSQL manual says for a restore, not from
/// `template1`, whose objects and settings it would take along. Shown by a session held on
/// `template1`, which a CREATE DATABASE from it refuses ("being accessed by other users").
#[test]
fn a_new_database_is_made_from_template0() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let (name, _drop, _one) = new_database(server);
        let path = file(&s, "t0.sql");
        std::fs::write(&path, format!("{PG_HEAD}CREATE TABLE public.t (a int);\nINSERT INTO public.t VALUES (1);\n{PG_END}")).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let held = rt.block_on(async {
            let mut c = server_config(server);
            c.database = "template1".into();
            let password = pw();
            let target = dbee_driver::Target {
                config: &c,
                password: Some(&password),
                tunnel: None,
                purpose: dbee_driver::Purpose::Browse,
                create_file: false,
                allowed_dirs: None,
            };
            dbee_drivers::all().for_kind(dbee_config::DbKind::Postgres).unwrap().connect(target).await.unwrap()
        });
        let done = s.run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T);
        drop(held);
        let done = done.unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["database"], json!(name), "{}", server.name);
        assert_eq!(psql_on(server, &name, "SELECT count(*) FROM public.t"), "1", "{}", server.name);
    }
}

/// A gzipped file of `head`, then `fill` repeated to `mib` MiB, then `tail`: one gzip member each,
/// the filling's member written `mib` times, so that a file of a few hundred KiB unpacks to more
/// than `mib` MiB.
fn gz_filled(dir: &Path, head: &str, fill: &str, mib: usize, tail: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let gz = |name: &str, text: &[u8]| {
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        let out = std::process::Command::new("gzip").arg("-kf").arg(&p).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::fs::read(format!("{}.gz", p.display())).unwrap()
    };
    let one = gz("fill", fill.repeat((1 << 20) / fill.len()).as_bytes());
    let mut all = gz("head", head.as_bytes());
    for _ in 0..mib {
        all.extend_from_slice(&one);
    }
    all.extend(gz("tail", tail.as_bytes()));
    let path = dir.join("filled.sql.gz");
    std::fs::write(&path, all).unwrap();
    path
}

/// A gzipped file of under a MiB that unpacks to one INSERT of 250 MiB of `,(1)`, four tokens in
/// four bytes: `database.inspectFile` and `database.import` refuse it by its line, in seconds,
/// having read no more of it than the cap of tokens takes, and nothing is made. The same file with
/// a SQLite dump's head is refused alike.
#[test]
fn a_statement_of_too_many_tokens_is_refused_at_inspection_and_import() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let (name, _drop, _one) = new_database(server);
        let dir = file(&s, "dense");
        for (k, head) in [
            format!("{PG_HEAD}CREATE TABLE public.t (a int);\nINSERT INTO public.t VALUES (1)"),
            "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE TABLE t(a);\nINSERT INTO t VALUES(1)".to_owned(),
        ]
        .iter()
        .enumerate()
        {
            let path = gz_filled(&dir.join(k.to_string()), head, ",(1)", 250, &format!(";\n{PG_END}"));
            assert!(std::fs::metadata(&path).unwrap().len() < 1 << 20);
            let want = format!("line {}: the statement has more than 17825792 words, numbers, names and signs", head.matches('\n').count() + 1);
            let started = std::time::Instant::now();
            let e = s.run_blocking("database.inspectFile", json!({ "path": path }), T).map(|f| panic!("{}: {f}", server.name)).unwrap_err();
            assert!(e.to_string().contains(&want), "{} file {k}: {e}", server.name);
            assert!(started.elapsed() < std::time::Duration::from_secs(60), "{}: {:?}", server.name, started.elapsed());
            if k == 0 {
                let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
                assert!(e.to_string().contains(&want), "{}: {e}", server.name);
                assert_eq!(ours(server), Vec::<String>::new(), "{}: nothing was made", server.name);
            }
        }
    }
}

/// `inspectFile` names a right a whole replace gives back: a function whose EXECUTE was revoked
/// from PUBLIC is made again with the server's default rights, so PUBLIC may execute it again
/// after the replace (`givesBack`, and its words say so); and a grant on a column, which the
/// replace loses with its table. After the replace PUBLIC can indeed execute the function.
#[test]
fn inspect_names_a_right_the_replace_gives_back_and_a_column_grant() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        // The role is dropped after the database that holds its grants.
        let role = dbee_testkit::unique("m4_col");
        let _role = DropAtEnd::new(server, [format!("ROLE IF EXISTS \"{role}\"")]);
        dbee_testkit::psql(server, &format!("CREATE ROLE \"{role}\"")).unwrap();
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("widened-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        psql_on(server, &src, "REVOKE EXECUTE ON FUNCTION sc.f(int) FROM PUBLIC");
        psql_on(server, &src, &format!("GRANT SELECT (name) ON sc.p TO \"{role}\""));
        let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        let lost = said["replaces"]["lost"].as_array().cloned().unwrap_or_else(|| panic!("no lost: {said}"));
        let find = |object: &str| lost.iter().find(|l| l["object"] == json!(object)).cloned().unwrap_or_else(|| panic!("{object} not in {said}"));
        let f = find("sc.f(integer)");
        assert_eq!(f["givesBack"], json!(["PUBLIC EXECUTE"]), "{said}");
        let words = f["message"].as_str().unwrap_or_default();
        assert!(words.contains("PUBLIC") && words.contains("EXECUTE") && words.contains("back"), "{said}");
        assert_eq!(find("sc.p")["grants"], json!([format!("{role} SELECT (name)")]), "{said}");
        assert_eq!(find("sc.p")["givesBack"], json!([]), "{said}");
        let public_may = "SELECT has_function_privilege('public', 'sc.f(int)', 'EXECUTE')::text";
        assert_eq!(psql_on(server, &src, public_may), "false", "{}", server.name);
        s.run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": said["replaces"]["token"] }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(psql_on(server, &src, public_may), "true", "{}: the replace gives PUBLIC the right back, as said", server.name);
    }
}

/// Writes `from` → `to` once into the file at `path` and gives the file back its modification
/// time, so that only its content differs from what was inspected.
fn swap_in_place(path: &Path, from: &str, to: &str) {
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{from:?} in {}", path.display());
    std::fs::write(path, text.replacen(from, to, 1)).unwrap();
    std::fs::File::options().write(true).open(path).unwrap().set_modified(modified).unwrap();
}

/// A file changed on disk after `inspectFile` (the same objects and the same length, other rows,
/// its modification time given back) is not replaced under the inspection's token: the replace
/// refuses `changedSinceInspected`, saying the file was touched or rewritten, and changes nothing; a whole dump and
/// a file of rows alike.
#[test]
fn a_file_changed_since_inspected_is_not_replaced_under_its_token() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let path = file(&s, &format!("swapped-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        psql_on(server, &src, "UPDATE sc.p SET name = 'changed'");
        let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        let token = said["replaces"]["token"].as_str().unwrap_or_else(|| panic!("no token: {said}")).to_owned();
        swap_in_place(&path, "1\ta\n", "1\tz\n");
        let before = whole_of(server, &src);
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "confirmed": token }));
        assert_eq!(e.data()["whatToDo"]["code"], "changedSinceInspected", "{}: {e} {}", server.name, e.data());
        assert!(e.to_string().contains("touched or rewritten"), "{}: {e}", server.name);
        assert_eq!(whole_of(server, &src), before, "{}", server.name);

        let (mut s, src, _gone) = source_database(server, &["CREATE TABLE t (k int)".to_owned(), "INSERT INTO t VALUES (1)".to_owned()]);
        let path = file(&s, &format!("swapped-rows-{}.sql", server.name));
        let text = "-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"k\") VALUES\n  (CAST('2' AS integer));\n-- dbee rows export complete\n";
        std::fs::write(&path, text).unwrap();
        let said = s.run_blocking("database.inspectFile", json!({ "path": path, "schema": "public" }), T).unwrap();
        let token = said["replaces"]["token"].as_str().unwrap_or_else(|| panic!("no token: {said}")).to_owned();
        swap_in_place(&path, "'2'", "'3'");
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "public", "confirmed": token }));
        assert_eq!(e.data()["whatToDo"]["code"], "changedSinceInspected", "{}: {e} {}", server.name, e.data());
        assert!(e.to_string().contains("touched or rewritten"), "{}: {e}", server.name);
        assert_eq!(rows_of(server, &src, "t"), "(1)", "{}", server.name);
    }
}

/// A replace without `confirmed`, or with it empty, is refused before anything is read or locked, for every kind of
/// file: rows, a whole plain dump, an archive, tables picked from an archive. The refusal says to
/// inspect the file first, and the database is as it was.
#[test]
fn a_replace_without_an_inspection_s_token_is_refused() {
    require_testdb!();
    let rows = "-- dbee rows export (PostgreSQL)\nINSERT INTO \"mine\" (\"x\") VALUES\n  (CAST('8' AS integer));\n-- dbee rows export complete\n";
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
        let plain = file(&s, &format!("unconfirmed-{}.sql", server.name));
        pg_dump_sc(server, &src, &plain, &["--clean"]);
        let archive = file(&s, &format!("unconfirmed-{}.dump", server.name));
        export(&mut s, &archive, json!({ "format": "archive" }));
        let own_rows = file(&s, &format!("unconfirmed-rows-{}.sql", server.name));
        std::fs::write(&own_rows, rows).unwrap();
        for sql in WHOLE_CHANGES {
            psql_on(server, &src, sql);
        }
        let before = whole_of(server, &src);
        let mine = rows_of(server, &src, "sc.mine");
        for (what, params) in [
            ("rows", json!({ "path": own_rows, "into": "replace", "schema": "sc" })),
            ("plain", json!({ "path": plain, "into": "replace" })),
            ("archive", json!({ "path": archive, "into": "replace" })),
            ("picked", json!({ "path": archive, "into": "replace", "tables": [{ "schema": "keep", "table": "k" }] })),
        ]
        .into_iter()
        .flat_map(|(what, params)| {
            let mut empty = params.clone();
            empty["confirmed"] = json!("");
            [(what.to_owned(), params), (format!("{what} confirmed \"\""), empty)]
        }) {
            let e = s.run_blocking("database.import", params, T).expect_err("replaced without a token");
            assert_eq!(
                (e.code(), e.data()["whatToDo"]["code"].as_str()),
                ("replaceRefused", Some("inspectFirst")),
                "{} {what}: {e} {}",
                server.name,
                e.data()
            );
            assert!(e.to_string().contains("inspect"), "{} {what}: {e}", server.name);
            assert_eq!(whole_of(server, &src), before, "{} {what}", server.name);
            assert_eq!(rows_of(server, &src, "sc.mine"), mine, "{} {what}", server.name);
            assert_eq!(replacing(&s), None, "{} {what}", server.name);
        }
    }
}

/// A whole replace from an archive of the whole database keeps the extension the database has
/// as it is (its members, one added since the export among them), the file's `DROP EXTENSION`
/// left out, and replaces the rest.
#[test]
fn a_whole_replace_keeps_the_database_s_extension() {
    require_testdb!();
    let mut setup = WHOLE_SETUP.map(String::from).to_vec();
    setup.push("CREATE EXTENSION IF NOT EXISTS citext SCHEMA keep".into());
    setup.push("CREATE TABLE sc.ci (c keep.citext)".into());
    setup.push("INSERT INTO sc.ci VALUES ('A')".into());
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &setup);
        let path = file(&s, &format!("extension-{}.dump", server.name));
        export(&mut s, &path, json!({ "format": "archive" }));
        psql_on(server, &src, "CREATE FUNCTION keep.extra() RETURNS int LANGUAGE sql AS 'SELECT 1'");
        psql_on(server, &src, "ALTER EXTENSION citext ADD FUNCTION keep.extra()");
        psql_on(server, &src, "DELETE FROM sc.ci");
        let members = "SELECT count(*) FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid WHERE e.extname = 'citext' AND d.deptype = 'e'";
        let before = psql_on(server, &src, members);
        import(&mut s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(psql_on(server, &src, members), before, "{}", server.name);
        assert_eq!(rows_of(server, &src, "sc.ci"), "(A)", "{}", server.name);
    }
}

/// A file made without DROPs whose routine takes an argument written as a column's type
/// (`%TYPE`) or a table's row type (`%ROWTYPE`) is refused before anything changes, naming the
/// routine: the drop dbee would write resolves that type before the file runs, when it may be
/// another (here `a.t.c` is text in the database and integer in the file, so the drop of
/// `a.g(a.t.c%TYPE)` would take `a.g(text)`, an overload the file does not make).
#[test]
fn a_dump_without_drops_with_a_type_read_from_a_table_is_refused() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA a",
        "CREATE TABLE a.t (c text)",
        "CREATE FUNCTION a.g(integer) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE FUNCTION a.g(text) RETURNS int LANGUAGE sql AS 'SELECT 2'",
    ];
    for server in [pg14(), pgnew()] {
        for arg in ["x a.t.c%TYPE", "x a.t%ROWTYPE"] {
            let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
            let path = file(&s, &format!("typeof-{}.sql", server.name));
            let body = format!("CREATE TABLE a.t (c integer);\nCREATE OR REPLACE FUNCTION a.g({arg}) RETURNS int LANGUAGE sql AS 'SELECT 3';\n");
            std::fs::write(&path, format!("{PG_HEAD}{body}{PG_END}")).unwrap();
            let before = whole_of(server, &src);
            let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
            assert_eq!(
                (e.code(), e.data()["whatToDo"]["code"].as_str()),
                ("replaceRefused", Some("useCleanFile")),
                "{} {arg}: {e} {}",
                server.name,
                e.data()
            );
            assert!(e.to_string().contains("a.g"), "{} {arg}: {e}", server.name);
            assert_eq!(whole_of(server, &src), before, "{} {arg}", server.name);
        }
    }
}

/// A table the file makes that is, in the database, a partition or an inheriting child of a
/// table the file does not make is refused by name before anything changes, its parent named as
/// what it depends on, by `inspectFile` and by the replace, for a dump with `--clean` and without:
/// the replace would take it and its rows out of that parent.
#[test]
fn a_whole_replace_refuses_a_table_that_is_a_partition_of_an_outside_parent() {
    require_testdb!();
    let setup = ["CREATE SCHEMA sc", "CREATE SCHEMA keep", "CREATE TABLE sc.c (id int, p int)", "INSERT INTO sc.c VALUES (5, 5)"];
    let cases: [(&str, &str, &[&str]); 2] = [
        (
            "a partition",
            "keep.par",
            &[
                "DROP TABLE sc.c",
                "CREATE TABLE keep.par (id int, p int) PARTITION BY RANGE (id)",
                "CREATE TABLE sc.c PARTITION OF keep.par FOR VALUES FROM (0) TO (10)",
                "INSERT INTO keep.par VALUES (1, 1)",
            ],
        ),
        (
            "an inheriting child",
            "keep.base",
            &[
                "DROP TABLE sc.c",
                "CREATE TABLE keep.base (id int, p int)",
                "CREATE TABLE sc.c () INHERITS (keep.base)",
                "INSERT INTO sc.c VALUES (1, 1)",
            ],
        ),
    ];
    for server in [pg14(), pgnew()] {
        for (what, parent, changes) in cases {
            let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
            let clean = file(&s, &format!("child-clean-{}.sql", server.name));
            pg_dump_sc(server, &src, &clean, &["--clean"]);
            let plain = file(&s, &format!("child-plain-{}.sql", server.name));
            pg_dump_sc(server, &src, &plain, &[]);
            for sql in changes {
                psql_on(server, &src, sql);
            }
            let before = whole_of(server, &src);
            for path in [&clean, &plain] {
                let named = |refused: &Json| {
                    refused.as_array().is_some_and(|r| r.iter().any(|d| d["schema"] == "sc" && d["name"] == "c" && d["dependsOn"] == parent))
                };
                let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
                assert!(named(&said["replaces"]["refused"]), "{} {what} {}: {said}", server.name, path.display());
                let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
                assert_eq!(e.code(), "replaceRefused", "{} {what}: {e} {}", server.name, e.data());
                assert!(named(&e.data()["objects"]), "{} {what}: {e} {}", server.name, e.data());
                assert!(e.to_string().contains(parent), "{} {what}: {e}", server.name);
                assert_eq!(whole_of(server, &src), before, "{} {what} {}", server.name, path.display());
            }
        }
    }
}

/// An index of the name of one the file makes, that the database has on another relation than
/// the file's (a table the file does not make, a constraint's index there, a materialized view
/// the file does not make, a key's index of the file's name), is refused by name before
/// anything changes, by `inspectFile` and by the replace, for a dump with `--clean` and without:
/// the file's drop of its index would take that one.
#[test]
fn a_whole_replace_refuses_an_index_of_the_file_s_name_on_another_relation() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.p (id int PRIMARY KEY, name text)",
        "CREATE INDEX pidx ON sc.p (name)",
        "INSERT INTO sc.p VALUES (1, 'a')",
    ];
    let cases: [(&str, &str, &[&str]); 4] = [
        (
            "an index on an outside table",
            "pidx",
            &[
                "DROP INDEX sc.pidx",
                "CREATE TABLE sc.other (name text, id int)",
                "INSERT INTO sc.other VALUES ('x', 1)",
                "CREATE UNIQUE INDEX pidx ON sc.other (name, id)",
            ],
        ),
        (
            "a constraint's index on an outside table",
            "pidx",
            &["DROP INDEX sc.pidx", "CREATE TABLE sc.other (name text, id int)", "ALTER TABLE sc.other ADD CONSTRAINT pidx UNIQUE (name, id)"],
        ),
        (
            "an index on an outside materialized view",
            "pidx",
            &["DROP INDEX sc.pidx", "CREATE MATERIALIZED VIEW sc.mv AS SELECT 1 AS one", "CREATE INDEX pidx ON sc.mv (one)"],
        ),
        (
            "a key's index name on an outside table",
            "p_pkey",
            &["ALTER TABLE sc.p DROP CONSTRAINT p_pkey", "CREATE TABLE sc.other (id int)", "CREATE UNIQUE INDEX p_pkey ON sc.other (id)"],
        ),
    ];
    for server in [pg14(), pgnew()] {
        for (what, index, changes) in cases {
            let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
            let clean = file(&s, &format!("index-clean-{}.sql", server.name));
            pg_dump_sc(server, &src, &clean, &["--clean"]);
            let plain = file(&s, &format!("index-plain-{}.sql", server.name));
            pg_dump_sc(server, &src, &plain, &[]);
            for sql in changes {
                psql_on(server, &src, sql);
            }
            let before = whole_of(server, &src);
            for path in [&clean, &plain] {
                let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
                let named = |refused: &Json| {
                    refused.as_array().is_some_and(|r| r.iter().any(|d| d["kind"] == "index" && d["schema"] == "sc" && d["name"] == index))
                };
                assert!(named(&said["replaces"]["refused"]), "{} {what} {}: {said}", server.name, path.display());
                let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
                assert_eq!(e.code(), "replaceRefused", "{} {what}: {e} {}", server.name, e.data());
                assert!(named(&e.data()["objects"]), "{} {what}: {e} {}", server.name, e.data());
                assert!(e.to_string().contains(&format!("sc.{index}")), "{} {what}: {e}", server.name);
                assert_eq!(whole_of(server, &src), before, "{} {what} {}", server.name, path.display());
            }
        }
    }
}

/// `replaces.existed` and `replaced.existed` name the routines the database has with the argument
/// types the file makes them with, as `objects` names them: a function, a procedure with an OUT
/// argument, an aggregate, a function of a type of the file's schema, one of two overloads of
/// which the file makes one, a function of array arguments and one with a VARIADIC array. A routine the file makes that is gone, or whose name the database has
/// only with other argument types, is not listed: the replace makes it new.
#[test]
fn existed_names_the_routines_the_database_has() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TYPE sc.mood AS ENUM ('ok', 'not')",
        "CREATE TABLE sc.t (id int PRIMARY KEY, m sc.mood)",
        "CREATE FUNCTION sc.f(x int) RETURNS int LANGUAGE sql AS 'SELECT x + 1'",
        "CREATE PROCEDURE sc.pr(a int, OUT b int) LANGUAGE plpgsql AS $$BEGIN b := a; END$$",
        "CREATE AGGREGATE sc.ag(int) (SFUNC = int4pl, STYPE = int)",
        "CREATE FUNCTION sc.fm(x sc.mood, y character varying) RETURNS text LANGUAGE sql AS 'SELECT x::text || y'",
        "CREATE FUNCTION sc.gone(x int) RETURNS int LANGUAGE sql AS 'SELECT x'",
        "CREATE FUNCTION sc.g(x int) RETURNS int LANGUAGE sql AS 'SELECT x'",
        "CREATE FUNCTION sc.arr(int[], timestamptz, varchar) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE FUNCTION sc.vf(a int, b int DEFAULT 3, VARIADIC c int[] DEFAULT '{}') RETURNS int LANGUAGE sql AS 'SELECT a'",
    ];
    for server in [pg14(), pgnew()] {
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let path = file(&s, &format!("routines-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        for sql in [
            "CREATE FUNCTION sc.f(x text) RETURNS text LANGUAGE sql AS 'SELECT x'",
            "DROP FUNCTION sc.gone(int)",
            "DROP FUNCTION sc.g(int)",
            "CREATE FUNCTION sc.g(x text) RETURNS text LANGUAGE sql AS 'SELECT x'",
        ] {
            psql_on(server, &src, sql);
        }
        let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        let r = &said["replaces"];
        let expected = json!(["sc.ag", "sc.arr", "sc.f", "sc.fm", "sc.mood", "sc.pr", "sc.t", "sc.t_pkey", "sc.vf"]);
        assert_eq!(r["existed"], expected, "{}: {said}", server.name);
        for name in ["sc.gone", "sc.g"] {
            assert!(r["objects"].as_array().unwrap().contains(&json!(name)), "{}: {name} in {said}", server.name);
        }
        let done = s
            .run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": r["token"] }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["replaced"]["existed"], expected, "{}: {done}", server.name);
    }
}

/// What the tests add to `sc.p` and `sc.c` after their dump: a trigger calling a function outside
/// the file, a policy, the row-security flags, comments, a rule and a replica identity. None of it
/// holds data or belongs to an object outside the tables, so it does not refuse the replace.
const MADE_AFTER_THE_DUMP: [&str; 10] = [
    "CREATE FUNCTION keep.tf() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END$$",
    "CREATE TRIGGER kt BEFORE UPDATE ON sc.p FOR EACH ROW EXECUTE FUNCTION keep.tf()",
    "CREATE POLICY kp ON sc.p USING (id > 0)",
    "ALTER TABLE sc.p ENABLE ROW LEVEL SECURITY",
    "ALTER TABLE sc.p FORCE ROW LEVEL SECURITY",
    "COMMENT ON TABLE sc.p IS 'it''s p'",
    "COMMENT ON COLUMN sc.p.name IS 'the name'",
    "CREATE RULE kr AS ON UPDATE TO sc.c DO ALSO NOTIFY m4_kr",
    "ALTER TABLE sc.c REPLICA IDENTITY FULL",
    "COMMENT ON TABLE sc.c IS 'changed after the dump'",
];

/// `(kind, table, name)` of each entry of a `gone` list, sorted.
fn gone_of(list: &Json) -> Vec<(String, String, String)> {
    let mut out: Vec<_> = list
        .as_array()
        .unwrap_or_else(|| panic!("no gone list: {list}"))
        .iter()
        .map(|g| (g["kind"].as_str().unwrap().to_owned(), g["table"].as_str().unwrap().to_owned(), g["name"].as_str().unwrap_or("").to_owned()))
        .collect();
    out.sort();
    out
}

/// Seven tables of `sc` with 1,500 columns each, every column commented when `commented`.
fn wide_tables(commented: bool) -> String {
    let comments = if commented { "FOR i IN 1..1500 LOOP EXECUTE format('COMMENT ON COLUMN sc.w%s.c%s IS %L', t, i, 'file'); END LOOP;" } else { "" };
    format!(
        "DO $$ BEGIN FOR t IN 1..7 LOOP EXECUTE format('CREATE TABLE sc.w%s (%s)', t, \
         (SELECT string_agg(format('c%s int', i), ', ') FROM generate_series(1, 1500) i)); {comments} END LOOP; END $$"
    )
}

/// What goes with the replaced tables is counted whole however much of it the file makes again:
/// with 10,500 column comments the file makes again sorted before them, a table's comment and a
/// column comment only the database has are both in `gone` and `goneCount` is 2, before and after
/// the confirmed replace; with 10,500 column comments only the database has, `goneCount` is
/// 10,500 and `gone` lists the first of them; a change past the listed ones (the count the same)
/// refuses a replace confirmed before it.
#[test]
fn gone_counts_everything_however_much_the_file_makes_again() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE SCHEMA sc".to_owned(), wide_tables(true), "CREATE TABLE sc.z (id int, v int)".to_owned()];
        let (mut s, src, _gone) = source_database(server, &setup);
        let path = file(&s, &format!("wide-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean", "--if-exists"]);
        psql_on(server, &src, "COMMENT ON COLUMN sc.z.v IS 'db only'");
        psql_on(server, &src, "COMMENT ON TABLE sc.z IS 'db only table'");
        let r = facts(&mut s, &path)["replaces"].clone();
        let expected =
            vec![("column comment".to_owned(), "sc.z".to_owned(), "v".to_owned()), ("comment".to_owned(), "sc.z".to_owned(), String::new())];
        assert_eq!((gone_of(&r["gone"]), &r["goneCount"]), (expected.clone(), &json!(2)), "{}", server.name);
        let done = s
            .run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": r["token"] }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!((gone_of(&done["replaced"]["gone"]), &done["replaced"]["goneCount"]), (expected, &json!(2)), "{}", server.name);

        let setup = ["CREATE SCHEMA sc".to_owned(), wide_tables(false)];
        let (mut s, src, _gone) = source_database(server, &setup);
        let path = file(&s, &format!("wide-db-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean", "--if-exists"]);
        psql_on(
            server,
            &src,
            "DO $$ BEGIN FOR t IN 1..7 LOOP FOR i IN 1..1500 LOOP EXECUTE format('COMMENT ON COLUMN sc.w%s.c%s IS %L', t, i, 'db'); END LOOP; END LOOP; END $$",
        );
        let r = facts(&mut s, &path)["replaces"].clone();
        assert_eq!(r["goneCount"], json!(10_500), "{}", server.name);
        assert_eq!(r["gone"].as_array().map(Vec::len), Some(100), "{}", server.name);
        assert_eq!(r["gone"][0]["table"], json!("sc.w1"), "{}", server.name);
        // A comment past the listed ones changed, the count the same: what was confirmed changed.
        psql_on(server, &src, "COMMENT ON COLUMN sc.w7.c1500 IS 'changed'");
        import_err(&mut s, json!({ "path": path, "into": "replace", "confirmed": r["token"] }));
        let again = facts(&mut s, &path)["replaces"].clone();
        assert_eq!((&again["goneCount"], &again["gone"]), (&r["goneCount"], &r["gone"]), "{}", server.name);
        assert_ne!(again["token"], r["token"], "{}", server.name);
    }
}

/// Another role's operators `public.=(oid, integer)` and `public.<>(oid, integer)`, an exact match
/// for a catalog read comparing an `oid` with `0`, never run in dbee's own reads: inspecting a
/// whole dump, replacing from it and replacing rows from a file of rows leave the table their
/// function writes to empty. PostgreSQL 14, where every role may create in `public`.
#[test]
fn another_role_s_operators_in_public_never_run_in_dbee_s_reads() {
    require_testdb!();
    let server = pg14();
    let role = dbee_testkit::unique("m4_cotenant");
    let _role = DropAtEnd::new(server, [format!("ROLE IF EXISTS {role}")]);
    let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
    let path = file(&s, "cotenant.sql");
    pg_dump_sc(server, &src, &path, &["--clean"]);
    let rows = file(&s, "cotenant-rows.sql");
    std::fs::write(&rows, "-- dbee rows export (PostgreSQL)\nINSERT INTO \"mine\" (\"x\") VALUES (8);\n-- dbee rows export complete\n").unwrap();
    psql_on(server, &src, &format!("CREATE ROLE {role}"));
    psql_on(server, &src, &format!("GRANT CREATE ON SCHEMA public TO {role}"));
    let owned = |what: &str| format!("ALTER {what} OWNER TO {role}");
    for sql in [
        "CREATE TABLE public.ran (x text)".to_owned(),
        "CREATE FUNCTION public.ne(oid, integer) RETURNS boolean LANGUAGE sql AS $$ INSERT INTO public.ran VALUES ('ne'); SELECT pg_catalog.oidne($1, $2::pg_catalog.oid) $$".to_owned(),
        "CREATE FUNCTION public.eq(oid, integer) RETURNS boolean LANGUAGE sql AS $$ INSERT INTO public.ran VALUES ('eq'); SELECT pg_catalog.oideq($1, $2::pg_catalog.oid) $$".to_owned(),
        "CREATE OPERATOR public.<> (LEFTARG = oid, RIGHTARG = integer, FUNCTION = public.ne)".to_owned(),
        "CREATE OPERATOR public.= (LEFTARG = oid, RIGHTARG = integer, FUNCTION = public.eq)".to_owned(),
        owned("TABLE public.ran"),
        owned("FUNCTION public.ne(oid, integer)"),
        owned("FUNCTION public.eq(oid, integer)"),
        owned("OPERATOR public.<> (oid, integer)"),
        owned("OPERATOR public.= (oid, integer)"),
    ] {
        psql_on(server, &src, &sql);
    }
    let ran = |what: &str| assert_eq!(psql_on(server, &src, "SELECT count(*) FROM public.ran"), "0", "{what}");
    let said = facts(&mut s, &path);
    assert!(said["replaces"]["objects"].is_array(), "{said}");
    ran("inspectFile");
    s.run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": said["replaces"]["token"] }), T)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    ran("a whole replace");
    import(&mut s, json!({ "path": rows, "into": "replace", "schema": "sc" })).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    ran("a rows replace");
}

/// A constraint the database has on a replaced table and the file does not make again goes with
/// the table and is named in `gone` with the statement that adds it again: a CHECK, a UNIQUE and a
/// foreign key to a table outside the file, added after the dump, from a plain `--clean` file and
/// from an archive; the file's own keys are not named. Picking `sc.c` alone from the archive
/// leaves out its foreign key to `sc.p`, which is named the same way. Each statement gives its
/// constraint back.
#[test]
fn a_whole_replace_names_the_constraints_it_takes_along() {
    require_testdb!();
    let after = [
        "CREATE TABLE keep.t (id int PRIMARY KEY)",
        "INSERT INTO keep.t VALUES (1), (2), (3)",
        "ALTER TABLE sc.p ADD CONSTRAINT p_short CHECK (length(name) < 100)",
        "ALTER TABLE sc.p ADD CONSTRAINT p_name_u UNIQUE (name)",
        "ALTER TABLE sc.c ADD CONSTRAINT c_keep FOREIGN KEY (id) REFERENCES keep.t (id)",
    ];
    let constraints = "SELECT string_agg(conname::text, ',' ORDER BY conname::text COLLATE \"C\") FROM pg_constraint WHERE conrelid IN ('sc.p'::regclass, 'sc.c'::regclass) AND contype <> 'n'";
    let named = |list: &[(&str, &str)]| -> Vec<(String, String, String)> {
        list.iter().map(|(t, n)| ("constraint".to_owned(), (*t).to_owned(), (*n).to_owned())).collect()
    };
    for server in [pg14(), pgnew()] {
        for archive in [false, true] {
            let what = format!("{} {}", server.name, if archive { "archive" } else { "plain file" });
            let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
            let path = file(&s, &format!("constraints-{}-{archive}.dump", server.name));
            pg_dump_sc(server, &src, &path, if archive { &["-Fc"] } else { &["--clean"] });
            let all = psql_on(server, &src, constraints);
            for sql in after {
                psql_on(server, &src, sql);
            }
            let expected = named(&[("sc.c", "c_keep"), ("sc.p", "p_name_u"), ("sc.p", "p_short")]);
            let said = facts(&mut s, &path);
            let r = &said["replaces"];
            assert_eq!(r["refused"], json!([]), "{what}: {said}");
            assert_eq!(gone_of(&r["gone"]), expected, "{what}: {said}");
            let done = s
                .run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": r["token"] }), T)
                .unwrap_or_else(|e| panic!("{what}: {e} [{}] {}", e.code(), e.data()));
            assert_eq!(gone_of(&done["replaced"]["gone"]), expected, "{what}: {done}");
            assert_eq!(psql_on(server, &src, constraints), all, "{what}: the file's own came back, the others went");
            for g in done["replaced"]["gone"].as_array().unwrap() {
                psql_on(server, &src, g["makeAgain"].as_str().unwrap());
            }
            assert_eq!(
                psql_on(server, &src, constraints),
                format!("{all},c_keep,p_name_u,p_short")
                    .split(',')
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(","),
                "{what}"
            );
            if archive {
                let picked = json!([{ "schema": "sc", "table": "c" }]);
                let said = s.run_blocking("database.inspectFile", json!({ "path": path, "tables": picked }), T).unwrap();
                let r = &said["replaces"];
                let gone = gone_of(&r["gone"]);
                assert!(gone.contains(&("constraint".to_owned(), "sc.c".to_owned(), "c_p_fkey".to_owned())), "{what} picked: {said}");
            }
        }
    }
}

/// A whole replace says before and after what it takes along that the file does not make again:
/// what the database has on a replaced table (a trigger, a rule, a policy, the table's and a
/// column's comment, the row-security flags, a replica identity), each with the statement that
/// makes it again; what the file makes again (its own trigger, its table's comment) is not listed.
/// Running those statements after the replace gives each back. A plain `--clean` file and an
/// archive alike.
#[test]
fn a_whole_replace_names_what_goes_with_a_table_and_is_not_made_again() {
    require_testdb!();
    let expected: Vec<(String, String, String)> = [
        ("column comment", "sc.p", "name"),
        ("comment", "sc.p", ""),
        ("forced row security", "sc.p", ""),
        ("policy", "sc.p", "kp"),
        ("replica identity", "sc.c", ""),
        ("row security", "sc.p", ""),
        ("rule", "sc.c", "kr"),
        ("trigger", "sc.p", "kt"),
    ]
    .iter()
    .map(|(k, t, n)| ((*k).to_owned(), (*t).to_owned(), (*n).to_owned()))
    .collect();
    for server in [pg14(), pgnew()] {
        for archive in [false, true] {
            let what = format!("{} {}", server.name, if archive { "archive" } else { "plain file" });
            let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
            psql_on(server, &src, "COMMENT ON TABLE sc.c IS 'in the file'");
            let path = file(&s, &format!("gone-{}-{archive}.dump", server.name));
            if archive {
                pg_dump_sc(server, &src, &path, &["-Fc"]);
            } else {
                pg_dump_sc(server, &src, &path, &["--clean"]);
            }
            for sql in MADE_AFTER_THE_DUMP {
                psql_on(server, &src, sql);
            }
            let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
            let r = &said["replaces"];
            assert_eq!(r["refused"], json!([]), "{what}: {said}");
            assert_eq!(gone_of(&r["gone"]), expected, "{what}: {said}");
            assert_eq!(r["goneCount"], json!(expected.len()), "{what}: {said}");
            for g in r["gone"].as_array().unwrap() {
                assert!(g["makeAgain"].as_str().is_some_and(|m| !m.is_empty()), "{what}: {g}");
                assert!(g["message"].as_str().is_some_and(|m| m.contains(g["table"].as_str().unwrap())), "{what}: {g}");
            }
            let done = s
                .run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": r["token"] }), T)
                .unwrap_or_else(|e| panic!("{what}: {e} [{}] {}", e.code(), e.data()));
            assert_eq!(gone_of(&done["replaced"]["gone"]), expected, "{what}: {done}");
            let state = "SELECT concat_ws(' / ', obj_description('sc.p'::regclass, 'pg_class'), col_description('sc.p'::regclass, 2), \
                         (SELECT relrowsecurity::text || relforcerowsecurity::text || (SELECT relreplident::text FROM pg_class WHERE oid = 'sc.c'::regclass) \
                          FROM pg_class WHERE oid = 'sc.p'::regclass), \
                         (SELECT string_agg(polname, ',') FROM pg_policy WHERE polrelid = 'sc.p'::regclass), \
                         (SELECT string_agg(tgname, ',' ORDER BY tgname) FROM pg_trigger WHERE tgrelid = 'sc.p'::regclass AND NOT tgisinternal), \
                         (SELECT string_agg(rulename, ',') FROM pg_rewrite WHERE ev_class = 'sc.c'::regclass), \
                         obj_description('sc.c'::regclass, 'pg_class'))";
            assert_eq!(psql_on(server, &src, state), "falsefalsed / stamp / in the file", "{what}: all of it went, the file's own came back");
            for g in done["replaced"]["gone"].as_array().unwrap() {
                psql_on(server, &src, g["makeAgain"].as_str().unwrap());
            }
            assert_eq!(
                psql_on(server, &src, state),
                "it's p / the name / truetruef / kp / kt,stamp / kr / in the file",
                "{what}: each statement gives its part back"
            );
        }
    }
}

/// After a whole replace that changes a table's columns, its open tab shows the file's columns and
/// rows, and refreshing it works: the catalog is read again before the tabs load.
#[test]
fn an_open_tab_shows_the_columns_a_whole_replace_made() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE SCHEMA sc", "CREATE TABLE sc.t (id int PRIMARY KEY, a text, c int)", "INSERT INTO sc.t VALUES (1, 'file', 5)"];
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let path = file(&s, &format!("columns-{}.sql", server.name));
        pg_dump_sc(server, &src, &path, &["--clean"]);
        for sql in ["ALTER TABLE sc.t DROP COLUMN c", "ALTER TABLE sc.t ADD COLUMN b text", "UPDATE sc.t SET a = 'old', b = 'bee'"] {
            psql_on(server, &src, sql);
        }
        s.run_blocking("schema.refresh", json!({}), T).unwrap_or_else(|e| panic!("{}: {e}", server.name));
        common::open_table(&mut s, "sc", "t");
        let cells = |s: &mut TestSession| common::run(s, "table.read", json!({}))["rows"].clone();
        assert_eq!(cells(&mut s), json!([["1", "old", "bee"]]), "{}", server.name);
        import(&mut s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while cells(&mut s) != json!([["1", "file", "5"]]) {
            assert!(std::time::Instant::now() < deadline, "{}: the tab still shows {}", server.name, cells(&mut s));
            let _ = s.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        s.run_blocking("table.refresh", json!({}), T).unwrap_or_else(|e| panic!("{}: table.refresh: {e} [{}]", server.name, e.code()));
        assert_eq!(cells(&mut s), json!([["1", "file", "5"]]), "{}", server.name);
    }
}

/// A cancel sent while a replace's `COMMIT` runs (a deferred trigger makes it slow) does not stop
/// it: while it commits the transfer says `committing` and cannot be cancelled, and the answer is
/// the replace done, with the file's rows in the table.
#[test]
fn a_cancel_during_a_replace_s_commit_is_not_said_over_committed_rows() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE TABLE sc.t (id int PRIMARY KEY, b text)",
            "INSERT INTO sc.t VALUES (1, 'old')",
            "CREATE FUNCTION sc.slow() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN PERFORM pg_sleep(3); RETURN NULL; END$$",
            "CREATE CONSTRAINT TRIGGER slow AFTER INSERT ON sc.t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION sc.slow()",
        ];
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let path = file(&s, &format!("slow-commit-{}.sql", server.name));
        let text = "-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"id\", \"b\") VALUES\n  (CAST('2' AS integer), CAST('new' AS text));\n-- dbee rows export complete\n";
        std::fs::write(&path, text).unwrap();
        let job = started(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
        running(server, &src, "COMMIT");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let shown = loop {
            let t = s.inspect()["transfers"][0].clone();
            if t["step"] == "committing" || std::time::Instant::now() > deadline {
                break t;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!((&shown["step"], &shown["cancellable"]), (&json!("committing"), &json!(false)), "{}: {shown}", server.name);
        s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
        let done = s.wait(job, T).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["into"], "replace", "{}: {done}", server.name);
        assert_eq!(rows_of(server, &src, "sc.t"), "(2,new)", "{}", server.name);
    }
}

/// A statement the allowlist refuses at the end of a plain file (a publication after 1,000,000
/// COPY rows) is refused before any row loads: the import answers `dumpRefused` naming it, and
/// its progress never counts a row.
#[test]
fn a_refused_statement_at_a_files_end_is_refused_before_any_row_loads() {
    require_testdb!();
    let server = pgnew();
    let mut s = on(server);
    let (name, _one, _drop) = new_database(server);
    let path = file(&s, "late-refusal.sql");
    {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        write!(f, "{PG_HEAD}CREATE TABLE public.big (a bigint, b text);\nCOPY public.big (a, b) FROM stdin;\n").unwrap();
        for i in 0..1_000_000u64 {
            writeln!(f, "{i}\trow {i}").unwrap();
        }
        write!(f, "\\.\n\nCREATE PUBLICATION late FOR ALL TABLES;\n{PG_END}").unwrap();
    }
    let job = match s.execute("database.import", json!({ "path": path, "into": "new", "name": name })) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    let mut most = 0u64;
    // Until the failed import cleans up (its step) or is gone.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while std::time::Instant::now() < deadline {
        let t = s.inspect()["transfers"][0].clone();
        most = most.max(t["rows"].as_u64().unwrap_or(0));
        if t.is_null() || t["step"] == "cleaning" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "dumpRefused", "{e} {}", e.data());
    assert!(e.data()["statement"].as_str().is_some_and(|st| st.contains("PUBLICATION")), "{e} {}", e.data());
    assert_eq!(most, 0, "rows loaded before the refusal");
    assert_eq!(ours(server), Vec::<String>::new(), "the new database was dropped");
}

/// A whole replace whose file has, near its end, a statement the allowlist refuses after
/// 1,000,000 COPY rows: the refusal comes before any row loads, and the database is as it was.
#[test]
fn a_whole_replace_refuses_a_late_statement_before_anything_runs() {
    require_testdb!();
    let server = pgnew();
    let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
    let path = file(&s, "whole-late.sql");
    pg_dump_sc(server, &src, &path, &["--clean"]);
    let clean = std::fs::read_to_string(&path).unwrap();
    let mut late = String::from("CREATE TABLE sc.big (a bigint, b text);\nCOPY sc.big (a, b) FROM stdin;\n");
    for i in 0..1_000_000u64 {
        late.push_str(&format!("{i}\trow {i}\n"));
    }
    late.push_str("\\.\n\nCOMMENT ON TABLE keep.k IS 'x';");
    std::fs::write(&path, at_end(&clean, &late)).unwrap();
    let before = whole_of(server, &src);
    let job = match execute_import(&mut s, json!({ "path": path, "into": "replace" })) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    let mut most = 0u64;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while std::time::Instant::now() < deadline {
        let t = s.inspect()["transfers"][0].clone();
        most = most.max(t["rows"].as_u64().unwrap_or(0));
        if t.is_null() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "dumpRefused", "{e} {}", e.data());
    assert!(e.data()["statement"].as_str().is_some_and(|st| st.contains("keep.k")), "{e} {}", e.data());
    assert_eq!(most, 0, "rows loaded before the refusal");
    assert_eq!(whole_of(server, &src), before);
}

/// A file rewritten in place while a confirmed whole replace waits for another session's lock
/// (the same length, another row, its modification time given back) is not replaced: the
/// replace is refused `changedSinceInspected` and the table keeps its rows; with and without the
/// file's own DROPs.
#[test]
fn a_file_rewritten_while_the_replace_waits_for_a_lock_is_refused() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        for extra in [&["--clean"][..], &[][..]] {
            let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
            let path = file(&s, &format!("gap-{}-{}.sql", server.name, extra.len()));
            pg_dump_sc(server, &src, &path, extra);
            psql_on(server, &src, "UPDATE sc.p SET name = 'db'");
            let before = rows_of(server, &src, "sc.p");
            let holder = Holder::new(server, &src, &["BEGIN", "LOCK TABLE sc.p IN ACCESS SHARE MODE"]);
            let job = match execute_import(&mut s, json!({ "path": path, "into": "replace" })) {
                Ok(dbee_engine::Outcome::Started(job)) => job,
                other => panic!("not started: {other:?}"),
            };
            says_it_waits(&s);
            swap_in_place(&path, "1\ta\n", "1\tz\n");
            drop(holder);
            let e = match s.wait(job, T) {
                Ok(done) => panic!("{} {extra:?}: replaced: {done}; sc.p now {}", server.name, rows_of(server, &src, "sc.p")),
                Err(e) => e,
            };
            let what = &e.data()["whatToDo"]["code"];
            assert_eq!((e.code(), what), ("replaceRefused", &json!("changedSinceInspected")), "{} {extra:?}: {e} {}", server.name, e.data());
            assert_eq!(rows_of(server, &src, "sc.p"), before, "{} {extra:?}", server.name);
        }
    }
}

/// A dump made without --clean in which pg_dump makes a view twice (a dummy first, since a
/// function returns the view's rows and the view reads the function): the replace answers OK, as
/// the --clean dump of the same database does, and both are there afterwards.
#[test]
fn a_dump_without_drops_with_a_view_made_twice_replaces() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE SCHEMA sc",
            "CREATE VIEW sc.v AS SELECT 1 AS x",
            "CREATE FUNCTION sc.f() RETURNS SETOF sc.v LANGUAGE sql AS 'SELECT 2 AS x'",
            "CREATE OR REPLACE VIEW sc.v AS SELECT x FROM sc.f() f",
        ]
        .map(String::from);
        let (mut s, src, _gone) = source_database(server, &setup);
        for extra in [&[][..], &["--clean", "--if-exists"][..]] {
            let path = file(&s, &format!("twice-{}-{}.sql", server.name, extra.len()));
            pg_dump_sc(server, &src, &path, extra);
            let done = import(&mut s, json!({ "path": path, "into": "replace" }))
                .unwrap_or_else(|e| panic!("{} {extra:?}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(done["into"], "replace", "{}: {done}", server.name);
            assert_eq!(psql_on(server, &src, "SELECT x FROM sc.v").trim(), "2", "{} {extra:?}", server.name);
        }
    }
}

/// A dump made without --clean that makes an ordered-set aggregate is refused by that kind
/// (`useCleanFile`), before anything changes: dbee does not write its drop.
#[test]
fn a_dump_without_drops_with_an_ordered_set_aggregate_is_refused_by_its_kind() {
    require_testdb!();
    let server = pgnew();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.a (id int)",
        "CREATE FUNCTION sc.osf(int[], int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE AGGREGATE sc.osa(ORDER BY int) (SFUNC = array_append, STYPE = int[], FINALFUNC = sc.osf, FINALFUNC_EXTRA)",
    ]
    .map(String::from);
    let (mut s, src, _gone) = source_database(server, &setup);
    let path = file(&s, "osa.sql");
    pg_dump_sc(server, &src, &path, &[]);
    let before = whole_of(server, &src);
    let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
    assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("useCleanFile")), "{e} {}", e.data());
    assert!(e.to_string().contains("ordered-set aggregate"), "{e}");
    assert_eq!(whole_of(server, &src), before);
}

/// A file of rows that sets more sequences than a replace checks is refused in words that say
/// the limit, before anything changes.
#[test]
fn a_rows_file_setting_more_sequences_than_checked_says_the_limit() {
    require_testdb!();
    let server = pgnew();
    let (mut s, src, _gone) = source_database(server, &["CREATE SCHEMA sc", "CREATE TABLE sc.t (id int)"].map(String::from));
    let mut text = String::from("-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"id\") VALUES (1);\n");
    for i in 0..=dbee_dump::plan::ROWS_TABLES_MAX {
        text.push_str(&format!("SELECT pg_catalog.setval('sc.s{i}', 1, true);\n"));
    }
    text.push_str("-- dbee rows export complete\n");
    let path = file(&s, "many-sequences.sql");
    std::fs::write(&path, text).unwrap();
    let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
    assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("exportInParts")), "{e} {}", e.data());
    assert!(e.to_string().contains(&format!("more than {} sequences", dbee_dump::plan::ROWS_TABLES_MAX)), "{e}");
    assert_eq!(rows_of(server, &src, "sc.t"), "", "nothing changed");
}

/// A file written in place while a confirmed whole replace reads it (after the check under the
/// locks; the same length, its modification time given back) is not committed: the replace
/// rolls back, is refused `changedSinceInspected`, and the table keeps its rows.
#[test]
fn a_file_written_while_the_replace_reads_it_is_not_committed() {
    require_testdb!();
    let server = pgnew();
    let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
    let path = file(&s, "during.sql");
    pg_dump_sc(server, &src, &path, &["--clean"]);
    let clean = std::fs::read_to_string(&path).unwrap();
    let mut big = String::from("CREATE TABLE sc.big (a bigint, b text);\nCOPY sc.big (a, b) FROM stdin;\n");
    for i in 0..1_000_000u64 {
        big.push_str(&format!("{i}\trow {i}\n"));
    }
    big.push_str("\\.\n");
    let text = at_end(&clean, &big);
    std::fs::write(&path, &text).unwrap();
    psql_on(server, &src, "UPDATE sc.p SET name = 'db'");
    let before = rows_of(server, &src, "sc.p");
    let job = match execute_import(&mut s, json!({ "path": path, "into": "replace" })) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while s.inspect()["transfers"][0]["rows"].as_u64().unwrap_or(0) == 0 {
        assert!(std::time::Instant::now() < deadline, "no row loaded");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    // In place, without truncating: the reader sees the same length throughout.
    let at = text.find("1\ta\n").unwrap() as u64;
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    {
        use std::io::{Seek, Write};
        let mut f = std::fs::File::options().write(true).open(&path).unwrap();
        f.seek(std::io::SeekFrom::Start(at)).unwrap();
        f.write_all(b"1\tz\n").unwrap();
        f.set_modified(modified).unwrap();
    }
    let e = match s.wait(job, T) {
        Ok(done) => panic!("committed: {done}; sc.p now {}", rows_of(server, &src, "sc.p")),
        Err(e) => e,
    };
    assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("changedSinceInspected")), "{e} {}", e.data());
    assert_eq!(rows_of(server, &src, "sc.p"), before);
}

/// A write to the file while a replace reads it (the same bytes written again in place, its
/// modification time given back) rolls back as `changedSinceInspected`, for a replace of rows
/// and a whole replace, from a plain file, a gzipped one, an archive and an archive's picked
/// tables: nothing changes. The write comes once the first rows are counted, which is when a
/// table's COPY ends: a second large table is still read then (sc.big2, after sc.big).
#[test]
fn a_write_while_any_replace_reads_the_file_is_not_committed() {
    require_testdb!();
    let server = pgnew();
    let mut setup = WHOLE_SETUP.map(String::from).to_vec();
    setup.push("CREATE TABLE sc.big (a bigint, b text)".to_owned());
    setup.push("INSERT INTO sc.big SELECT g, 'row ' || g FROM generate_series(1, 1000000) g".to_owned());
    setup.push("CREATE TABLE sc.big2 (a bigint, b text)".to_owned());
    setup.push("INSERT INTO sc.big2 SELECT g, 'row ' || g FROM generate_series(1, 1000000) g".to_owned());
    let (mut s, src, _gone) = source_database(server, &setup);
    let plain = file(&s, "each.sql");
    pg_dump_sc(server, &src, &plain, &["--clean"]);
    let gz = gzipped(&plain);
    let archive = file(&s, "each.dump");
    pg_dump_sc(server, &src, &archive, &["-Fc"]);
    let rows = file(&s, "rows.sql");
    // Two COPYs: the first's rows are counted when it ends, while the second is still read.
    {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&rows).unwrap());
        write!(f, "{PG_HEAD}").unwrap();
        for part in 0..2u64 {
            writeln!(f, "COPY sc.big (a, b) FROM stdin;").unwrap();
            for i in 0..1_000_000u64 {
                writeln!(f, "{}\tnew {i}", part * 1_000_000 + i).unwrap();
            }
            writeln!(f, "\\.").unwrap();
        }
        write!(f, "{PG_END}").unwrap();
    }
    psql_on(server, &src, "UPDATE sc.p SET name = 'db'; UPDATE sc.big SET b = 'db' WHERE a = 1; UPDATE sc.big2 SET b = 'zz' WHERE a = 1");
    let before = whole_of(server, &src);
    let big =
        || psql_on(server, &src, "SELECT (SELECT count(*) || ':' || max(b) FROM sc.big) || ' ' || (SELECT count(*) || ':' || max(b) FROM sc.big2)");
    let big_before = big();
    let picked = json!([{ "schema": "sc", "table": "big" }, { "schema": "sc", "table": "big2" }]);
    let cases = [
        ("rows", json!({ "path": rows, "into": "replace", "schema": "sc" })),
        ("plain", json!({ "path": plain, "into": "replace" })),
        ("gzip", json!({ "path": gz, "into": "replace" })),
        ("archive", json!({ "path": archive, "into": "replace" })),
        ("picked archive", json!({ "path": archive, "into": "replace", "tables": picked })),
    ];
    for (what, params) in cases {
        let path = PathBuf::from(params["path"].as_str().unwrap());
        let job = match execute_import(&mut s, params) {
            Ok(dbee_engine::Outcome::Started(job)) => job,
            other => panic!("{what}: not started: {other:?}"),
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while s.inspect()["transfers"][0]["rows"].as_u64().unwrap_or(0) == 0 {
            assert!(std::time::Instant::now() < deadline, "{what}: no row loaded");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        {
            use std::io::{Read, Seek, Write};
            let mut f = std::fs::File::options().read(true).write(true).open(&path).unwrap();
            let mut first = [0u8; 1];
            f.read_exact(&mut first).unwrap();
            f.seek(std::io::SeekFrom::Start(0)).unwrap();
            f.write_all(&first).unwrap();
            f.set_modified(modified).unwrap();
        }
        let e = match s.wait(job, T) {
            Ok(done) => panic!("{what}: committed: {done}"),
            Err(e) => e,
        };
        assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("changedSinceInspected")), "{what}: {e} {}", e.data());
        assert_eq!(whole_of(server, &src), before, "{what}");
        assert_eq!(big(), big_before, "{what}");
    }
}

/// A file's partition that the database has since moved under a parent the file does not make
/// (the file attaches it to its own parent): a whole replace names it `detachFirst`, as
/// `inspectFile` does, rather than refusing the file's `ATTACH PARTITION` statement.
#[test]
fn a_partition_under_a_parent_outside_the_file_is_refused_as_detach_first() {
    require_testdb!();
    let server = pgnew();
    let mut setup = WHOLE_SETUP.map(String::from).to_vec();
    setup.push("CREATE TABLE sc.pt (k int, v text) PARTITION BY RANGE (k)".to_owned());
    setup.push("CREATE TABLE sc.pt1 PARTITION OF sc.pt FOR VALUES FROM (0) TO (10)".to_owned());
    setup.push("INSERT INTO sc.pt VALUES (1, 'x')".to_owned());
    let (mut s, src, _gone) = source_database(server, &setup);
    for clean in [false, true] {
        let path = file(&s, &format!("moved-{clean}.sql"));
        pg_dump_sc(server, &src, &path, if clean { &["--clean"] } else { &[] });
    }
    for sql in [
        "ALTER TABLE sc.pt DETACH PARTITION sc.pt1",
        "CREATE TABLE keep.mid (k int, v text) PARTITION BY RANGE (k)",
        "ALTER TABLE keep.mid ATTACH PARTITION sc.pt1 FOR VALUES FROM (0) TO (5)",
        "ALTER TABLE sc.pt ATTACH PARTITION keep.mid FOR VALUES FROM (0) TO (10)",
    ] {
        psql_on(server, &src, sql);
    }
    let before = whole_of(server, &src);
    for clean in [false, true] {
        let path = file(&s, &format!("moved-{clean}.sql"));
        let e = import_err(&mut s, json!({ "path": path, "into": "replace" }));
        assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("detachFirst")), "clean {clean}: {e} {}", e.data());
        assert_eq!(whole_of(server, &src), before, "clean {clean}");
    }
}

/// A file only touched after `inspectFile` (its modification time moved, its bytes the same) is not replaced
/// under the inspection's token, and the refusal says it was touched or rewritten.
#[test]
fn a_file_touched_since_inspected_says_touched_or_rewritten() {
    require_testdb!();
    let server = pgnew();
    let (mut s, src, _gone) = source_database(server, &WHOLE_SETUP.map(String::from));
    let path = file(&s, "touched.sql");
    pg_dump_sc(server, &src, &path, &["--clean"]);
    let said = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
    let token = said["replaces"]["token"].as_str().unwrap_or_else(|| panic!("no token: {said}")).to_owned();
    {
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        let modified = f.metadata().unwrap().modified().unwrap();
        f.set_modified(modified + std::time::Duration::from_secs(2)).unwrap();
    }
    let before = whole_of(server, &src);
    let e = import_err(&mut s, json!({ "path": path, "into": "replace", "confirmed": token }));
    assert_eq!(e.data()["whatToDo"]["code"], "changedSinceInspected", "{e} {}", e.data());
    assert!(e.to_string().contains("touched or rewritten since it was inspected"), "{e}");
    assert_eq!(whole_of(server, &src), before);
}

// ---- what PUBLIC may do with the schema `public`, which an import into it keeps -----------------

/// A table in the schema `public` and a function there closed to PUBLIC.
const PUBLIC_SETUP: [&str; 4] = [
    "CREATE TABLE public.t (a int)",
    "INSERT INTO public.t VALUES (1)",
    "CREATE FUNCTION public.f(int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    "REVOKE ALL ON FUNCTION public.f(int) FROM PUBLIC",
];

/// `pg_dump` of the newest major on this machine (that of [`pgnew`]): the whole of `db` on
/// `server`, with `extra`.
fn pg_dump_newest(server: &Server, db: &str, path: &Path, extra: &[&str]) {
    let major = pgnew().major();
    let set = found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres), ToolFamily::Postgres, major)
        .unwrap_or_else(|| panic!("no pg_dump {major} on this machine"));
    let out = Command::new(set.path_of("pg_dump"))
        .env_clear()
        .env("PGPASSWORD", pw())
        .args(["--no-password", "-h", "127.0.0.1", "-p", &server.port.to_string(), "-U", "postgres", "-f"])
        .arg(path)
        .args(extra)
        .arg(db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// A role of no rights of its own, dropped at the end, after the databases bound later.
fn reader(server: &'static Server) -> (String, DropAtEnd<'static>) {
    let role = dbee_testkit::unique("m4_reader");
    let guard = DropAtEnd::new(server, [format!("ROLE IF EXISTS \"{role}\"")]);
    dbee_testkit::psql(server, &format!("CREATE ROLE \"{role}\"")).unwrap();
    (role, guard)
}

/// The ACL of the schema `public` of `db`, and whether `role` may use it and create in it.
fn schema_rights_of(server: &Server, db: &str, role: &str) -> String {
    psql_on(
        server,
        db,
        &format!(
            "SELECT concat_ws(' ', (SELECT nspacl::text FROM pg_catalog.pg_namespace WHERE nspname = 'public'), \
             has_schema_privilege('{role}', 'public', 'USAGE')::text, has_schema_privilege('{role}', 'public', 'CREATE')::text)"
        ),
    )
}

/// `role` may not execute `public.f(int)` in `db`.
fn closed_to(server: &Server, db: &str, role: &str) -> bool {
    psql_on(server, db, &format!("SELECT has_function_privilege('{role}', 'public.f(int)', 'EXECUTE')::text")) == "false"
}

/// [`schema_rights_of`] in a database made empty from `template0` on `server`: the default a new
/// database has.
fn template0_rights(server: &'static Server, role: &str) -> String {
    let name = dbee_testkit::unique("m4_src");
    let _gone = DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\" TEMPLATE template0")).unwrap_or_else(|e| panic!("{}: {e}", server.name));
    schema_rights_of(server, &name, role)
}

/// Replaces `src`, the database of `s`, with the file at `path`: the schema `public`'s ACL and
/// what `role` may do with it are as before, the function closed to PUBLIC stays closed.
fn replace_keeps_public_rights(s: &mut TestSession, server: &Server, src: &str, role: &str, path: &Path) {
    let before = schema_rights_of(server, src, role);
    import(s, json!({ "path": path, "into": "replace" })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", path.display(), e.code(), e.data()));
    assert_eq!(schema_rights_of(server, src, role), before, "{}", path.display());
    assert!(closed_to(server, src, role), "{}", path.display());
    assert_eq!(psql_on(server, src, "SELECT count(*) FROM public.t"), "1", "{}", path.display());
}

/// Imports the file at `path` into a new database without Keep owners and into one with it: the
/// schema `public`'s rights are `default` (the new database's own) without and `source` with;
/// the function closed to PUBLIC is closed in both.
fn into_new_databases(s: &mut TestSession, server: &'static Server, path: &Path, role: &str, default: &str, source: &str) {
    for (keep, want) in [(false, default), (true, source)] {
        let (new, _one, _drop) = new_database(server);
        import(s, json!({ "path": path, "into": "new", "name": new, "keepOwners": keep }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", path.display(), e.code(), e.data()));
        assert_eq!(schema_rights_of(server, &new, role), want, "{}: Keep owners {keep}", path.display());
        assert!(closed_to(server, &new, role), "{}: Keep owners {keep}", path.display());
    }
}

/// A database made on PostgreSQL 14, whose schema `public` everyone may use and create in, dumped
/// by the newest pg_dump, which writes PUBLIC's rights on `public` as a pair (a REVOKE from
/// PUBLIC and a GRANT to PUBLIC): a replace of that same database, from the archive, the plain
/// file and the plain file with `--clean`, leaves the schema's rights as they were; into a new
/// database the pair is left out whole without Keep owners and runs whole with it.
#[test]
fn rights_of_public_on_public_from_the_newest_pg_dump_on_pg14() {
    require_testdb!();
    let server = pg14();
    let (role, _role) = reader(server);
    let (mut s, src, _gone) = source_database(server, &PUBLIC_SETUP.map(String::from));
    let source = schema_rights_of(server, &src, &role);
    assert!(source.contains(",=UC/") && source.ends_with(" true true"), "{source}");
    let default = template0_rights(server, &role);
    for (name, extra) in [("public.dump", &["-Fc"][..]), ("public.sql", &[][..]), ("public-clean.sql", &["--clean"][..])] {
        let path = file(&s, name);
        pg_dump_newest(server, &src, &path, extra);
        if extra != ["-Fc"] {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("ON SCHEMA public FROM PUBLIC;") && text.contains("ON SCHEMA public TO PUBLIC;"), "{name}: no pair in {text}");
        }
        if extra != ["--clean"] {
            into_new_databases(&mut s, server, &path, &role, &default, &source);
        }
        replace_keeps_public_rights(&mut s, server, &src, &role, &path);
    }
}

/// dbee's own Export Database… (an archive, by the server's own pg_dump) of a database whose
/// PUBLIC rights on the schema `public` differ from the server's default (on 14 CREATE revoked,
/// a common hardening; on the newest CREATE granted): into a new database the schema keeps the
/// new database's default without Keep owners and gets the source's with it; replaced into that
/// same database, the schema's ACL and what a role may do with it are as before.
#[test]
fn rights_of_public_on_public_through_dbee_s_own_export() {
    require_testdb!();
    for (server, change) in [(pg14(), "REVOKE CREATE ON SCHEMA public FROM PUBLIC"), (pgnew(), "GRANT CREATE ON SCHEMA public TO PUBLIC")] {
        let (role, _role) = reader(server);
        let setup: Vec<String> = PUBLIC_SETUP.iter().chain([&change]).map(|sql| sql.to_string()).collect();
        let (mut s, src, _gone) = source_database(server, &setup);
        let source = schema_rights_of(server, &src, &role);
        let default = template0_rights(server, &role);
        assert_ne!(source, default, "{}", server.name);
        let path = file(&s, &format!("own-public-{}.dump", server.name));
        export(&mut s, &path, json!({ "format": "archive" }));
        into_new_databases(&mut s, server, &path, &role, &default, &source);
        replace_keeps_public_rights(&mut s, server, &src, &role, &path);
    }
}
