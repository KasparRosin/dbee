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

/// The plain file and its gzip copy, each read: both say the same but `compressed`.
fn both(s: &mut TestSession, path: &Path) -> Json {
    let plain = facts(s, path);
    let mut gz = facts(s, &gzipped(path));
    assert_eq!(gz["compressed"], true, "{gz}");
    gz["compressed"] = json!(false);
    assert_eq!(plain, gz, "a gzipped file reads as the plain one");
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
/// import is refused in words before it starts and changes nothing: a new SQLite file (none is
/// made), a new MySQL database (none is made).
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
    let id = save(
        &mut s,
        dbee_config::ConnectionConfig { name: "picked".into(), kind: dbee_config::DbKind::Sqlite, file: Some(db.clone()), ..Default::default() },
        None,
    );
    open(&mut s, json!({ "id": id }));
    let new = dir.join("new.sqlite");
    let e = import_err(&mut s, json!({ "path": dump, "file": new, "tables": tables }));
    refused(&e, "new SQLite file");
    assert!(!new.exists(), "{}", new.display());

    let t = target(Kind::MySql);
    let server = t.server().unwrap();
    let mut my = connected_to(&t);
    let path = file(&my, "picked-my.sql");
    export(&mut my, &path, json!({ "database": "shop" }));
    let name = dbee_testkit::unique("m4_pick");
    let _gone = DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{name}`")]);
    let e = import_err(&mut my, json!({ "path": path, "name": name, "tables": [{ "schema": "shop", "table": "customers" }] }));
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

/// `database.import` with `params`.
fn import(s: &mut TestSession, params: Json) -> Result<Json, dbee_engine::EngineError> {
    s.run_blocking("database.import", params, T)
}

/// `database.import` with `params` started.
fn execute_import(s: &mut TestSession, params: Json) -> Result<dbee_engine::Outcome, dbee_engine::EngineError> {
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
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
        .run_blocking("database.import", json!({ "path": path, "name": name, "keepOwners": true }), T)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done.get("into"), None, "an import always makes a new database: {done}");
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
        .run_blocking("database.import", json!({ "path": path, "name": name }), T)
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
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
        .run_blocking("database.import", json!({ "path": gz, "name": name }), T)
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
        .run_blocking("database.import", json!({ "path": path, "name": name }), T)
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
    let job = match s.execute("database.import", json!({ "path": path, "name": name })) {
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
/// gzip members), ends the job at once.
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
    let job = match s.execute("database.import", json!({ "path": path, "name": name })) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    let at = std::time::Instant::now();
    s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
    assert!(at.elapsed() < std::time::Duration::from_secs(1), "ended {:?} after the cancel", at.elapsed());
    assert_eq!(s.inspect()["transfers"], json!([]));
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
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
        refused_as_rows_only(&e, &path.display().to_string());
        assert_eq!(ours(server), Vec::<String>::new(), "no database was made");
    }
    // pg_dump's own data-only file is the same: rows for tables the new database lacks.
    let data = file(&s, "data.sql");
    std::fs::write(&data, format!("{PG_HEAD}COPY public.t (a) FROM stdin;\n1\n\\.\n{PG_END}")).unwrap();
    let (name, _one, _drop) = new_database(server);
    refused_as_rows_only(&import_err(&mut s, json!({ "path": data, "name": name })), "pg_dump data only");
    assert_eq!(ours(server), Vec::<String>::new());

    let t = target(Kind::Sqlite);
    let mut s = connected_to(&t);
    for path in rows_export(&mut s, "main", &["customers", "orders"]) {
        let into = file(&s, "rows.db");
        let e = import_err(&mut s, json!({ "path": path, "file": into }));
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
            let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
            .run_blocking("database.import", json!({ "path": path, "name": name }), T)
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
        s.run_blocking("database.import", json!({ "path": path, "name": name }), T)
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
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
    let job = match s.execute("database.import", json!({ "path": path, "name": name })) {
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
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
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
            s.run_blocking("database.import", json!({ "path": path, "name": name }), T)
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
        let e = import_err(&mut s, json!({ "path": path, "name": taken }));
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
    let e = import_err(&mut s, json!({ "path": path, "file": into }));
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
            s.run_blocking("database.import", json!({ "path": path, "name": name }), T)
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
    s.run_blocking("database.import", json!({ "path": path, "name": name }), long)
        .unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(psql_on(server, &name, "SELECT public.a2()"), "7");
}

// ---- what a database holds, pg_dump, a started import ------------------------------------------

/// Everything an import may make on `db`, in one line: in every schema but the server's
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

/// The job a started command answers.
fn started(s: &mut TestSession, params: Json) -> dbee_engine::JobId {
    match execute_import(s, params) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    }
}

// ---- an archive whose pg_restore ends after the server refused ---------------------------------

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
        let e = import_err(&mut s, json!({ "path": path, "name": name, "keepOwners": true }));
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
        .run_blocking("database.import", json!({ "path": archive, "name": name, "tables": tables }), T)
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
                json!({ "path": archive, "name": name, "tables": [{ "schema": "sc", "table": "docs" }] }),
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
            .run_blocking("database.import", json!({ "path": archive, "name": name, "tables": all }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["pickLeftOut"]["count"], json!(1), "{}: the view: {done}", server.name);
        assert_eq!(done["pickLeftOut"]["listed"][0]["name"], json!("docs_v"), "{}: {done}", server.name);
        drop((_one, _drop));
        let (name, _one, _drop) = new_database(server);
        let done = s
            .run_blocking("database.import", json!({ "path": archive, "name": name }), T)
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
        let e = import_err(&mut s, json!({ "path": archive, "name": name, "tables": [{ "schema": "sc", "table": "pt1a" }] }));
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
        let e = import_err(&mut s, json!({ "path": path, "name": name, "tables": tables }));
        assert_eq!((e.code(), e.data()["why"]["code"].as_str()), (code, why), "{}: {e} {}", path.display(), e.data());
        assert_eq!(ours(server), Vec::<String>::new(), "{}", path.display());
    }
}

/// The rows an import answers are the rows stored: a dump's `SELECT
/// pg_catalog.setval(…)` and `set_config(…)` answer a row each, which is no row of a table.
#[test]
fn the_rows_counted_are_the_rows_stored_not_a_dumps_selects() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE SCHEMA sc", "CREATE TABLE sc.a (id serial PRIMARY KEY, name text)", "INSERT INTO sc.a (name) VALUES ('x'), ('y')"];
        let (mut s, src, _gone) = source_database(server, &setup.map(String::from));
        let archive = file(&s, &format!("rows-{}.dump", server.name));
        pg_dump_sc(server, &src, &archive, &["-Fc"]);
        let (name, _one, _drop) = new_database(server);
        let done = import(&mut s, json!({ "path": archive, "name": name }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["rows"], json!(2), "{} archive into new: {done}", server.name);
    }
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
    let job = started(&mut s, json!({ "path": archive, "name": name }));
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
        let done = s.run_blocking("database.import", json!({ "path": path, "name": name }), T);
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
                let e = import_err(&mut s, json!({ "path": path, "name": name }));
                assert!(e.to_string().contains(&want), "{}: {e}", server.name);
                assert_eq!(ours(server), Vec::<String>::new(), "{}: nothing was made", server.name);
            }
        }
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
    let job = match s.execute("database.import", json!({ "path": path, "name": name })) {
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

/// Imports the file at `path` into a new database without Keep owners and into one with it: the
/// schema `public`'s rights are `default` (the new database's own) without and `source` with;
/// the function closed to PUBLIC is closed in both.
fn into_new_databases(s: &mut TestSession, server: &'static Server, path: &Path, role: &str, default: &str, source: &str) {
    for (keep, want) in [(false, default), (true, source)] {
        let (new, _one, _drop) = new_database(server);
        import(s, json!({ "path": path, "name": new, "keepOwners": keep }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", path.display(), e.code(), e.data()));
        assert_eq!(schema_rights_of(server, &new, role), want, "{}: Keep owners {keep}", path.display());
        assert!(closed_to(server, &new, role), "{}: Keep owners {keep}", path.display());
    }
}

/// A database made on PostgreSQL 14, whose schema `public` everyone may use and create in, dumped
/// by the newest pg_dump, which writes PUBLIC's rights on `public` as a pair (a REVOKE from
/// PUBLIC and a GRANT to PUBLIC): from the archive and from the plain file, into a new database
/// the pair is left out whole without Keep owners and runs whole with it.
#[test]
fn rights_of_public_on_public_from_the_newest_pg_dump_on_pg14() {
    require_testdb!();
    let server = pg14();
    let (role, _role) = reader(server);
    let (mut s, src, _gone) = source_database(server, &PUBLIC_SETUP.map(String::from));
    let source = schema_rights_of(server, &src, &role);
    assert!(source.contains(",=UC/") && source.ends_with(" true true"), "{source}");
    let default = template0_rights(server, &role);
    for (name, extra) in [("public.dump", &["-Fc"][..]), ("public.sql", &[][..])] {
        let path = file(&s, name);
        pg_dump_newest(server, &src, &path, extra);
        if extra != ["-Fc"] {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("ON SCHEMA public FROM PUBLIC;") && text.contains("ON SCHEMA public TO PUBLIC;"), "{name}: no pair in {text}");
        }
        into_new_databases(&mut s, server, &path, &role, &default, &source);
    }
}

/// dbee's own Export Database… (an archive, by the server's own pg_dump) of a database whose
/// PUBLIC rights on the schema `public` differ from the server's default (on 14 CREATE revoked,
/// a common hardening; on the newest CREATE granted): into a new database the schema keeps the
/// new database's default without Keep owners and gets the source's with it.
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
    }
}
