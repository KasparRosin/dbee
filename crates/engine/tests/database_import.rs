//! `database.inspectFile` on files made by the real tools (`pg_dump`, `mysqldump`,
//! `mariadb-dump`, the `sqlite3` shell, dbee's copy of a SQLite file), plain and gzipped: what each
//! file is, who made it, whether it is complete, whether it fits the connection and which client
//! an import runs; and `database.import` into a new PostgreSQL database by `psql` and
//! `pg_restore`. The files come from exports of the seeded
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

/// [`both`] on a SQLite connection, whose import takes no gzipped file: the gzip copy does not
/// fit (`compressed`, `unpackFirst`) and says the rest as the plain file.
fn both_on_sqlite(s: &mut TestSession, path: &Path) -> Json {
    let plain = facts(s, path);
    let mut gz = facts(s, &gzipped(path));
    assert_eq!(
        (&gz["compressed"], &gz["fits"], &gz["why"]["code"], &gz["whatToDo"]["code"]),
        (&json!(true), &json!(false), &json!("compressed"), &json!("unpackFirst")),
        "{gz}"
    );
    for key in ["compressed", "fits", "why", "whatToDo"] {
        gz[key] = plain[key].clone();
    }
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
        // The client an import runs: the connection family's, beside its dump tool.
        let client = if kind == Kind::MySql { "mysql" } else { "mariadb" };
        assert_eq!(f["tool"]["needs"]["tool"], client, "{f}");
        assert!(f["tool"]["found"].as_array().unwrap().iter().any(|t| t["tool"] == client), "{f}");
    }

    // SQLite: dbee's own export, a copy of the database file, and the sqlite3 shell's `.dump`. The
    // copy is a SQLite database file, known by its first bytes, plain or gzipped; it fits SQLite
    // plain, and gzipped it does not, as SQLite's import takes no gzipped file.
    let t = target(Kind::Sqlite);
    let mut s = connected_to(&t);
    let own = file(&s, "seed.sqlite");
    export(&mut s, &own, json!({}));
    let f = both_on_sqlite(&mut s, &own);
    assert_eq!(
        (&f["kind"], &f["source"]["engine"], &f["complete"], &f["madeBy"], &f["fits"], &f["tool"]),
        (&json!("sqliteDatabase"), &json!("SQLite"), &Json::Null, &Json::Null, &json!(true), &Json::Null),
        "{f}"
    );
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let shell = file(&s, "shell.sql");
    let out = Command::new(sqlite3).arg("-readonly").arg(t.file().unwrap()).arg(".dump").output().unwrap();
    assert!(out.status.success());
    std::fs::write(&shell, &out.stdout).unwrap();
    let f = both_on_sqlite(&mut s, &shell);
    assert_eq!((f["kind"].clone(), f["madeBy"]["tool"].clone(), f["complete"].clone()), (json!("sqliteSql"), json!("sqlite3"), json!(true)), "{f}");

    // A SQLite database file: known by its first bytes; it fits SQLite only.
    let db = t.file().unwrap().to_path_buf();
    let f = facts(&mut s, &db);
    assert_eq!(
        (&f["kind"], &f["source"]["engine"], &f["complete"], &f["madeBy"], &f["fits"], &f["tool"]),
        (&json!("sqliteDatabase"), &json!("SQLite"), &Json::Null, &Json::Null, &json!(true), &Json::Null),
        "{f}"
    );
    let f = facts(&mut on(pg14()), &db);
    assert_eq!((&f["fits"], &f["why"]["code"]), (&json!(false), &json!("otherEngine")), "{f}");
    assert!(f["why"]["message"].as_str().unwrap().contains("a SQLite database file"), "{f}");

    // SQL no known tool made: it fits, and the engine's own client runs it as written.
    let unknown = file(&s, "hand.sql");
    std::fs::write(&unknown, "CREATE TABLE t (a int);\nINSERT INTO t VALUES (1);\n").unwrap();
    let f = both_on_sqlite(&mut s, &unknown);
    assert_eq!(
        (f["kind"].clone(), f["complete"].clone(), f["madeBy"].clone(), f["fits"].clone()),
        (json!("sql"), Json::Null, Json::Null, json!(true)),
        "{f}"
    );
}

/// The inspection names the clients an import of the file into this connection runs, as
/// `database.findTools` names a tool: `pg_restore and psql` for an archive (the set is looked for
/// by its `pg_restore`), `psql` for a plain dump and for SQL no known tool made; none for dbee's
/// rows or another engine's dump, which do not fit.
#[test]
fn the_client_an_import_runs_is_named() {
    require_testdb!();
    let mut s = on(pgnew());
    let archive = file(&s, "a.dump");
    export(&mut s, &archive, json!({ "format": "archive" }));
    let plain = file(&s, "a.sql");
    export(&mut s, &plain, json!({ "format": "sql" }));
    let hand = file(&s, "hand.sql");
    std::fs::write(&hand, "CREATE TABLE t (a int);\n").unwrap();
    for (path, tool, chosen) in [(&archive, "pg_restore", "pg_restore and psql"), (&plain, "psql", "psql"), (&hand, "psql", "psql")] {
        let f = facts(&mut s, path);
        assert_eq!(
            (&f["fits"], &f["tool"]["family"], &f["tool"]["needs"]["tool"], &f["tool"]["chosen"]["tool"]),
            (&json!(true), &json!("postgres"), &json!(tool), &json!(chosen)),
            "{}: {f}",
            path.display()
        );
        assert!(f["tool"]["chosen"]["path"].as_str().unwrap().ends_with(&format!("/{tool}")), "{f}");
        assert_eq!(f["tool"]["formats"], json!([]), "{f}");
    }
    let rows = file(&s, "rows.sql");
    std::fs::write(&rows, "-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"a\") VALUES\n  (CAST('1' AS integer));\n").unwrap();
    let my = file(&s, "my.sql");
    std::fs::write(
        &my,
        "-- MySQL dump 10.13  Distrib 8.0.40, for Linux (x86_64)\nCREATE TABLE t (a int);\n-- Dump completed on 2026-12-05 20:00:00\n",
    )
    .unwrap();
    for path in [&rows, &my] {
        let f = facts(&mut s, path);
        assert_eq!((&f["fits"], &f["tool"]), (&json!(false), &Json::Null), "{}: {f}", path.display());
    }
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

    let data = file(&s, "d.dump");
    export(&mut s, &data, json!({ "format": "archive", "what": "data" }));
    let f = facts(&mut s, &data);
    assert_eq!(f["objects"]["tables"], json!(0), "{f}");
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

/// A file of no bytes, or of white space only (also gzipped), holds no dump: it fits no
/// connection and none without one (`emptyFile`, "The file is empty."), names no tool, and its
/// import into a new PostgreSQL database is refused before anything is made.
#[test]
fn an_empty_file_fits_nothing_and_makes_no_database() {
    require_testdb!();
    let server = pg14();
    let mut pg = on(server);
    let empty = file(&pg, "empty.sql");
    std::fs::write(&empty, "").unwrap();
    let blank = file(&pg, "blank.sql");
    std::fs::write(&blank, " \n\t\r\n\n").unwrap();
    let paths = [empty.clone(), blank.clone(), gzipped(&blank)];
    let mut sessions = [connected_to(&target(Kind::MySql)), connected_to(&target(Kind::Sqlite)), session()];
    for path in &paths {
        for s in std::iter::once(&mut pg).chain(sessions.iter_mut()) {
            let f = facts(s, path);
            assert_eq!((&f["fits"], &f["why"]["code"], &f["tool"]), (&json!(false), &json!("emptyFile"), &Json::Null), "{}: {f}", path.display());
            assert_eq!(f["why"]["message"], "The file is empty.", "{f}");
        }
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut pg, json!({ "path": path, "name": name }));
        assert_eq!((e.code(), &e.data()["why"]["code"]), ("dumpRefused", &json!("emptyFile")), "{}: {e} {}", path.display(), e.data());
        assert_eq!(ours(server), Vec::<String>::new(), "{}", path.display());
    }
}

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

/// A file that commits half-way (its own `COMMIT` ends psql's one transaction early) and then
/// fails: psql stops at the error, and the new database, with what was committed in it, is
/// dropped. The answer is `toolFailed` with psql's own line.
#[test]
fn a_file_that_commits_and_then_fails_leaves_no_database() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let (name, _one, _drop) = new_database(server);
        let path = file(&s, "n1.sql");
        let text = format!(
            "{PG_HEAD}CREATE TABLE public.victim (a int);\nINSERT INTO public.victim VALUES (4);\nCOMMIT;\nINSERT INTO public.victim VALUES (5);\nSELECT 1/0;\n{PG_END}"
        );
        std::fs::write(&path, &text).unwrap();
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
        assert_eq!((e.code(), &e.data()["tool"], &e.data()["exit"]), ("toolFailed", &json!("psql"), &json!(3)), "{}: {e} {}", server.name, e.data());
        let first = e.data()["firstLine"].as_str().unwrap().to_owned();
        assert!(first.starts_with("psql:<stdin>:") && first.ends_with("ERROR:  division by zero"), "{}: {first}", server.name);
        assert_eq!(ours(server), Vec::<String>::new(), "{}: the new database was dropped", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
        assert_eq!(s.inspect()["lastTransfer"]["code"], "toolFailed");
    }
}

#[test]
fn a_copy_the_server_rejects_leaves_no_database_and_no_session() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let (name, _one, _drop) = new_database(server);
        let path = file(&s, "copy.sql");
        // The server rejects the COPY as it starts (no such table): psql stops there.
        let text = format!(
            "{PG_HEAD}CREATE TABLE public.kept (a int);\nINSERT INTO public.kept VALUES (4);\nCOPY public.no_such_table (a) FROM stdin;\n1\n\\.\n{PG_END}"
        );
        std::fs::write(&path, &text).unwrap();
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
        assert_eq!(e.code(), "toolFailed", "{}: {e} {}", server.name, e.data());
        assert!(e.data()["firstLine"].as_str().unwrap().contains("relation \"public.no_such_table\" does not exist"), "{}", e.data());
        assert_eq!(ours(server), Vec::<String>::new(), "{}: the new database was dropped", server.name);
        let sessions = format!("SELECT count(*) FROM pg_stat_activity WHERE datname = '{name}'");
        assert_eq!(psql_on(server, "dbee", &sessions), "0", "{}", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// A whole plain dump of the seeded database into a new one on the same server, run by psql:
/// every table and every row.
#[test]
fn restore_into_a_new_database_pgnew() {
    require_testdb!();
    let server = pgnew();
    let mut s = on(server);
    let path = file(&s, "whole.sql");
    export(&mut s, &path, json!({ "format": "sql" }));
    let (name, _one, _drop) = new_database(server);
    let done =
        s.run_blocking("database.import", json!({ "path": path, "name": name }), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!((done.get("into"), done.get("statements"), done.get("rows")), (None, None, None), "{done}");
    assert_eq!((&done["database"], &done["tool"]["tool"]), (&json!(name), &json!("psql")), "{done}");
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

/// A plain dump of the newest server into a new database on PostgreSQL 14: the inspection says
/// first that the file comes from a newer server; dbee leaves out the line `SET
/// transaction_timeout = 0;` of its head, which 14 refuses, and the file loads.
#[test]
fn dump_from_18_into_a_new_database_on_pg14() {
    require_testdb!();
    let setup = ["CREATE TABLE t (a int, b text)".to_owned(), "INSERT INTO t SELECT g, 'r' || g FROM generate_series(1, 50) g".to_owned()];
    let (mut new, _src, _gone) = source_database(pgnew(), &setup);
    let path = file(&new, "from-new.sql");
    export(&mut new, &path, json!({ "format": "sql" }));
    assert!(std::fs::read_to_string(&path).unwrap().lines().any(|l| l == "SET transaction_timeout = 0;"));
    let server = pg14();
    let mut s = on(server);
    assert!(facts(&mut s, &path).get("olderTarget").is_some());
    let (name, _one, _drop) = new_database(server);
    import(&mut s, json!({ "path": path, "name": name })).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(psql_on(server, &name, "SELECT count(*) || '/' || sum(a) FROM public.t"), "50/1275");
}

/// What the newest pg_dump writes of a PostgreSQL 14 database, plain and as an archive, loads
/// whole into a new database on 14 by the newest psql (and pg_restore): tables with a generated
/// column, a partitioned table, a materialized view, a sequence at its value, a large object.
#[test]
fn the_newest_pg_dump_s_files_of_a_pg14_database_load_on_pg14() {
    require_testdb!();
    let server = pg14();
    let setup = [
        "CREATE TABLE t (a int PRIMARY KEY, b bytea, j jsonb, g int GENERATED ALWAYS AS (a * 2) STORED)",
        "INSERT INTO t (a, b, j) SELECT x, '\\x00ff', jsonb_build_object('x', x) FROM generate_series(1, 50) x",
        "CREATE TABLE p (k int, v text) PARTITION BY RANGE (k)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100)",
        "INSERT INTO p VALUES (1, 'one')",
        "CREATE MATERIALIZED VIEW m AS SELECT a, g FROM t",
        "CREATE SEQUENCE s",
        "SELECT setval('s', 42)",
        "SELECT lo_from_bytea(0, 'large')",
    ]
    .map(String::from);
    let (s0, src, _gone) = source_database(server, &setup);
    drop(s0);
    let mut s = on(server);
    let whole = whole_of(server, &src);
    let large = "SELECT count(*) FROM pg_largeobject_metadata";
    for (name, args) in [("newest.sql", &[][..]), ("newest.dump", &["-Fc"][..])] {
        let path = file(&s, name);
        pg_dump_newest(server, &src, &path, args);
        let (new, _one, _drop) = new_database(server);
        import(&mut s, json!({ "path": path, "name": new })).unwrap_or_else(|e| panic!("{name}: {e} [{}] {}", e.code(), e.data()));
        assert_eq!(whole_of(server, &new), whole, "{name}");
        assert_eq!(psql_on(server, &new, "SELECT count(*) || '/' || sum(g) FROM m"), "50/2550", "{name}");
        assert_eq!(psql_on(server, &new, large), "1", "{name}");
    }
}

/// An archive whose script fails half-way (with "Keep owners and grants", a table's owner is a
/// role the server no longer has): psql stops at that statement, pg_restore is ended, and the new
/// database, with the tables made before it, is dropped. The answer is `toolFailed` with psql's
/// own line.
#[test]
fn a_failing_statement_half_way_through_an_archive_leaves_no_database() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (role, _role) = reader(server);
        let setup = [
            "CREATE TABLE first (a int)".to_owned(),
            "INSERT INTO first VALUES (1)".to_owned(),
            "CREATE TABLE owned (a int)".to_owned(),
            format!("ALTER TABLE owned OWNER TO \"{role}\""),
        ];
        let (mut s, src, _gone) = source_database(server, &setup);
        let path = file(&s, &format!("gone-owner-{}.dump", server.name));
        export(&mut s, &path, json!({ "format": "archive", "keepOwners": true }));
        psql_on(server, &src, "ALTER TABLE owned OWNER TO CURRENT_USER");
        dbee_testkit::psql(server, &format!("DROP ROLE \"{role}\"")).unwrap();
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "name": name, "keepOwners": true }));
        assert_eq!((e.code(), &e.data()["tool"]), ("toolFailed", &json!("psql")), "{}: {e} {}", server.name, e.data());
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.contains(&format!("role \"{role}\" does not exist")), "{}: {first}", server.name);
        assert_eq!(ours(server), Vec::<String>::new(), "{}", server.name);
    }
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
    let done =
        s.run_blocking("database.import", json!({ "path": gz, "name": name }), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["path"], json!(gz));
    let q = "SELECT (SELECT count(*) FROM shop.orders) || '/' || (SELECT count(*) FROM shop.customers)";
    assert_eq!(psql_on(server, &name, q), psql_on(server, "dbee", q));
}

/// Through the test sshd: the new database is made, and psql fills it through a loopback forward
/// of the connection's tunnel, from a plain file and from the script pg_restore writes of an
/// archive.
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
    for (format, tool) in [("sql", "psql"), ("archive", "pg_restore and psql")] {
        let path = file(&s, &format!("tunnel.{format}"));
        export(&mut s, &path, json!({ "format": format }));
        let (name, _one, _drop) = new_database(server);
        let done = s
            .run_blocking("database.import", json!({ "path": path, "name": name }), T)
            .unwrap_or_else(|e| panic!("{format}: {e} [{}] {}", e.code(), e.data()));
        assert_eq!((&done["database"], &done["tool"]["tool"]), (&json!(name), &json!(tool)), "{done}");
        let q = "SELECT count(*) FROM shop.orders";
        assert_eq!(psql_on(server, &name, q), psql_on(server, "dbee", q), "{format}");
    }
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
    assert_eq!(e.data()["whatToDo"]["code"], "runInQueryTab", "{what}: {}", e.data());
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
        assert_eq!((&f["fits"], &f["why"]["code"]), (&json!(false), &json!("rowsOnly")), "{}: {f}", path.display());
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
        refused_as_rows_only(&e, &path.display().to_string());
        assert_eq!(ours(server), Vec::<String>::new(), "no database was made");
    }

    let t = target(Kind::Sqlite);
    let mut s = connected_to(&t);
    for path in rows_export(&mut s, "main", &["customers", "orders"]) {
        let into = file(&s, "rows.db");
        let e = import_err(&mut s, json!({ "path": path, "file": into }));
        refused_as_rows_only(&e, &path.display().to_string());
        assert!(!into.exists(), "no file was made");
    }
}

/// A file that begins with the line dbee's INSERT writer writes is named as dbee's, with the
/// engine it came from. It makes no table, so it fits no new database: on its own engine the
/// words say where it loads (`rowsOnly`), on another they name its engine.
#[test]
fn a_dbee_rows_file_is_named_as_dbee_s_and_fits_no_new_database() {
    require_testdb!();
    let mut s = on(pg14());
    let pg = file(&s, "pg_rows.sql");
    std::fs::write(&pg, "-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"a\") VALUES\n  (CAST('1' AS integer));\n").unwrap();
    let f = facts(&mut s, &pg);
    assert_eq!(
        (&f["madeBy"]["tool"], &f["source"]["engine"], &f["fits"], &f["why"]["code"], &f["whatToDo"]["code"]),
        (&json!("dbee"), &json!("PostgreSQL"), &json!(false), &json!("rowsOnly"), &json!("runInQueryTab")),
        "{f}"
    );
    let my = file(&s, "my_rows.sql");
    std::fs::write(&my, "-- dbee rows export (MySQL)\nSET time_zone = '+00:00';\nINSERT INTO `t` (`a`) VALUES\n  (1);\n").unwrap();
    let f = facts(&mut s, &my);
    assert_eq!((&f["madeBy"]["tool"], &f["source"]["engine"], &f["fits"]), (&json!("dbee"), &json!("MySQL"), &json!(false)), "{f}");
    assert_eq!(f["why"]["code"], "otherEngine", "{f}");
    assert!(f["why"]["message"].as_str().unwrap().contains("rows dbee exported from MySQL"), "{f}");
}

// ---- an archive, restored by pg_restore ----------------------------------------------------------

/// A whole archive of the seeded database into a new one, by the newest tools: psql runs the
/// script `pg_restore` writes of it; every table and every row, and the result names both. On
/// PostgreSQL 14 the archive is `pg_dump` 14's (the export's choice), whose script `pg_restore`
/// 17 and newer writes with `SET transaction_timeout = 0;`.
#[test]
fn an_archive_imports_into_a_new_database() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let mut s = on(server);
        let path = file(&s, "whole.dump");
        export(&mut s, &path, json!({ "format": "archive" }));
        let made_by = facts(&mut s, &path)["madeBy"]["version"].as_str().unwrap_or_default().to_owned();
        assert!(made_by.starts_with(&format!("{}.", server.major())), "{}: {made_by}", server.name);
        let (name, _one, _drop) = new_database(server);
        let done = s
            .run_blocking("database.import", json!({ "path": path, "name": name }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["tool"]["tool"], "pg_restore and psql", "{done}");
        assert!(done["tool"]["path"].as_str().unwrap().ends_with("/pg_restore"), "{done}");
        assert_eq!((done.get("statements"), done.get("rows")), (None, None), "{done}");
        let tables = "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'shop' AND c.relkind IN ('r', 'p', 'v', 'm')";
        assert_eq!(psql_on(server, &name, tables), psql_on(server, "dbee", tables), "{}", server.name);
        let rows = "SELECT (SELECT count(*) FROM shop.orders) || '/' || (SELECT count(*) FROM shop.customers)";
        assert_eq!(psql_on(server, &name, rows), psql_on(server, "dbee", rows), "{}", server.name);
    }
}

/// A new database whose name reads like a connection string is made and filled under that very
/// name, by psql (a plain file) and by pg_restore (an archive): the client's conninfo quotes it
/// as the database's name.
#[test]
fn a_database_named_like_a_conninfo_is_a_name() {
    require_testdb!();
    let server = pg14();
    let mut s = on(server);
    let (base, _one, _drop) = new_database(server);
    for format in ["archive", "sql"] {
        let path = file(&s, &format!("named.{format}"));
        export(&mut s, &path, json!({ "format": format }));
        for name in [format!("{base} dbname=postgres"), format!("{base}=postgresql://127.0.0.1/postgres"), format!("{base}'x\\")] {
            let _gone = DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
            s.run_blocking("database.import", json!({ "path": path, "name": name }), T)
                .unwrap_or_else(|e| panic!("{format} {name}: {e} [{}] {}", e.code(), e.data()));
            let q = "SELECT count(*) FROM shop.orders";
            assert_eq!(psql_on(server, &name, q), psql_on(server, "dbee", q), "{format} {name}");
            let shop = "SELECT count(*) FROM pg_namespace WHERE nspname = 'shop'";
            assert_eq!(psql_on(server, "postgres", shop), "0", "{format} {name}: nothing went into postgres");
        }
    }
}

/// A stub psql's help, which lists `\restrict`, and its run: it copies its input into
/// `input.log` beside it, and at the input's end writes `eof.log` there.
const PSQL_READS: (&str, &str) = (
    "  \\restrict RESTRICT_KEY  enter restricted mode with provided key",
    "d=\"$(dirname \"$0\")\"\ncat > \"$d/input.log\"\necho eof > \"$d/eof.log\"\n",
);

/// A folder of stub `pg_dump` and `pg_restore` 18.1, and with `psql` a stub `psql` 18.1 whose
/// `--help…` prints `psql.0`: each answers `--version` (and psql its help); otherwise psql runs
/// `psql.1`, the others `script`; `pg_restore`'s mode is `restore_mode`. Each run's name and
/// first argument go into `ran.log` there.
fn stub_set(script: &str, restore_mode: u32, psql: Option<(&str, &str)>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique("restore"));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("ran.log");
    let tools: &[&str] = if psql.is_some() { &["pg_dump", "pg_restore", "psql"] } else { &["pg_dump", "pg_restore"] };
    for tool in tools {
        let run = match psql {
            Some((help, run)) if *tool == "psql" => format!("case \"$1\" in --help*) printf '%s\\n' '{help}'; exit 0;; esac\n{run}"),
            _ => script.to_owned(),
        };
        let body = format!(
            "#!/bin/sh\necho \"$0 $1\" >> '{}'\nif [ \"$1\" = --version ]; then echo '{tool} (PostgreSQL) 18.1'; exit 0; fi\n{run}",
            log.display()
        );
        let part = dir.join(format!("{tool}.part"));
        std::fs::write(&part, body).unwrap();
        let mode = if *tool == "pg_restore" { restore_mode } else { 0o755 };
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

/// A `pg_restore` that dies half-way, after a part of its script: psql, which got that part, is
/// ended before its input closes (it never sees the input's end, at which it would commit), the
/// import answers `toolFailed` with pg_restore's first error line, and the new database is gone.
/// pg_restore was told to write the archive's script on its output, without owners and grants,
/// the archive named last by its absolute path; it connects nowhere: no password file, and an
/// environment built from nothing.
#[test]
fn a_failing_pg_restore_commits_nothing() {
    require_testdb!();
    let server = pg14();
    let script = "d=\"$(dirname \"$0\")\"\nenv > \"$d/env.log\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$d/args.log\"\necho 'CREATE TABLE public.half (a int);'\necho 'pg_restore: error: could not read from input file: end of file' >&2\nexit 1\n";
    let tools = stub_set(script, 0o755, Some(PSQL_READS));
    let (mut s, path, _home) = with_stub_tools(server, tools.clone());
    let (name, _one, _drop) = new_database(server);
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
    assert_eq!(e.code(), "toolFailed", "{e} {}", e.data());
    assert_eq!((&e.data()["tool"], &e.data()["exit"]), (&json!("pg_restore"), &json!(1)), "{}", e.data());
    assert!(e.data()["firstLine"].as_str().unwrap().contains("end of file"), "{}", e.data());
    assert_eq!(ours(server), Vec::<String>::new(), "the new database was dropped");
    // psql got dbee's `\restrict` and the part, and was ended before its input's end.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let input = loop {
        let input = std::fs::read_to_string(tools.join("input.log")).unwrap_or_default();
        if input.contains("CREATE TABLE public.half") || std::time::Instant::now() > deadline {
            break input;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(input.starts_with("\\restrict ") && input.ends_with("CREATE TABLE public.half (a int);\n"), "{input}");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!tools.join("eof.log").exists(), "psql saw its input's end");
    let args = std::fs::read_to_string(tools.join("args.log")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let path = path.display().to_string();
    assert_eq!(args, ["--verbose", "--no-owner", "--no-acl", "--file=-", path.as_str()], "{args:?}");
    // pg_restore runs with an environment built from nothing: no PG… variable, no HOME, no PATH
    // (the shell running the stub adds its own PWD, and perhaps SHLVL and `_`).
    let env = std::fs::read_to_string(tools.join("env.log")).unwrap();
    let mut names: Vec<&str> =
        env.lines().filter_map(|l| l.split_once('=').map(|(n, _)| n)).filter(|n| !matches!(*n, "PWD" | "OLDPWD" | "SHLVL" | "_")).collect();
    names.sort_unstable();
    assert_eq!(names, ["LANG", "LC_ALL"], "{env}");
}

/// A cancel while `pg_restore` still runs: the tool is stopped, the new database dropped, and the
/// answer is `cancelled` (the tool's end is the cancel's doing).
#[test]
fn a_cancel_during_pg_restore_answers_cancelled() {
    require_testdb!();
    let server = pg14();
    let (mut s, path, _home) = with_stub_tools(server, stub_set("exec sleep 60\n", 0o755, Some(PSQL_READS)));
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

/// An archive is handed to `pg_restore` by its absolute path only: named relatively (also by a
/// name beginning with `-`, which the tool would read as an option) it is refused before the
/// tool runs it, and no database is left.
#[test]
fn an_archive_named_by_a_relative_path_never_reaches_pg_restore() {
    require_testdb!();
    let server = pg14();
    let tools = stub_set("echo ran >> \"$(dirname \"$0\")/restore.log\"\nexit 1\n", 0o755, Some(PSQL_READS));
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
    let tools = stub_set("exit 1\n", 0o757, None);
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
    let tools = stub_set("exit 1\n", 0o755, Some(PSQL_READS));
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

/// A rule of two actions (in brackets, with a `;` between them), a procedure with an SQL-standard
/// body and a type named `begin` are each one statement for psql: plain and as an archive, on
/// pg14 and the newest, they import into a new database and work there. A function named `begin`
/// is not: pg_dump writes the name unquoted, and psql reads the word in a `CREATE FUNCTION` as the
/// start of a block, so it runs on past the statement's end; the import fails in psql's words and
/// leaves no database.
#[test]
fn a_rule_of_two_actions_imports_and_a_function_named_begin_stops_psql() {
    require_testdb!();
    let setup = [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.t (a int)",
        "CREATE TABLE sc.u (a int)",
        "CREATE TABLE sc.v (a int)",
        "CREATE TYPE sc.begin AS (a int)",
        "CREATE TABLE sc.w (b sc.begin)",
        "INSERT INTO sc.w VALUES (ROW(8))",
        "CREATE PROCEDURE sc.end(x int) LANGUAGE sql BEGIN ATOMIC INSERT INTO sc.v VALUES (x); END",
        "CREATE RULE two AS ON INSERT TO sc.t DO INSTEAD (INSERT INTO sc.u VALUES (new.a); INSERT INTO sc.v VALUES (new.a + 1))",
    ]
    .map(String::from);
    for server in [pg14(), pgnew()] {
        let (mut s, source, _gone) = source_database(server, &setup);
        for format in ["sql", "archive"] {
            let path = file(&s, &format!("split.{format}"));
            export(&mut s, &path, json!({ "format": format }));
            let (name, _one, _drop) = new_database(server);
            s.run_blocking("database.import", json!({ "path": path, "name": name }), T)
                .unwrap_or_else(|e| panic!("{} {format}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(psql_on(server, &name, "SELECT ((b).a)::text FROM sc.w"), "8", "{} {format}", server.name);
            psql_on(server, &name, "CALL sc.end(1)");
            psql_on(server, &name, "INSERT INTO sc.t VALUES (10)");
            let rows =
                "SELECT (SELECT string_agg(a::text, ',' ORDER BY a) FROM sc.u) || '/' || (SELECT string_agg(a::text, ',' ORDER BY a) FROM sc.v)";
            assert_eq!(psql_on(server, &name, rows), "10/1,11", "{} {format}", server.name);
        }
        psql_on(server, &source, "CREATE FUNCTION sc.begin() RETURNS int LANGUAGE sql AS 'SELECT 7'");
        for format in ["sql", "archive"] {
            let path = file(&s, &format!("begin.{format}"));
            export(&mut s, &path, json!({ "format": format }));
            let (name, _one, _drop) = new_database(server);
            let e = import_err(&mut s, json!({ "path": path, "name": name }));
            assert_eq!((e.code(), &e.data()["tool"]), ("toolFailed", &json!("psql")), "{} {format}: {e} {}", server.name, e.data());
            assert_eq!(ours(server), Vec::<String>::new(), "{} {format}", server.name);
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
            .run_blocking("database.import", json!({ "path": archive, "name": name, "tables": [{ "schema": "sc", "table": "docs" }] }), T)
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

/// The connection dbee made the new database from is ended by the server while `pg_restore` still
/// runs (as a timeout on an SSH or NAT path ends an idle one), then `pg_restore` fails: the new
/// database is dropped through a connection opened again for it. When none can be opened either
/// (the database the connection names takes no connections), the new database stays and the
/// answer names it: `leftDatabase` in its data and a sentence in its message.
#[test]
fn a_new_database_whose_connection_was_ended_is_dropped_or_named() {
    require_testdb!();
    let server = pg14();
    for refused in [false, true] {
        let (_s0, src, _gone) = source_database(server, &["CREATE TABLE t (a int)".to_owned()]);
        let home = dbee_testkit::temp_home(None, None);
        let archive = home.home.join("left.dump");
        pg_dump_args(server, &src, &archive, &["-Fc"]);
        let script = "d=\"$(dirname \"$0\")\"\ni=0\nwhile [ ! -e \"$d/go\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\necho 'pg_restore: error: bad block' >&2\nexit 1\n";
        let tools = stub_set(script, 0o755, Some(PSQL_READS));
        let mut s = stub_session(server, &src, tools.clone(), &home);
        let (name, _one, _drop) = new_database(server);
        let job = started(&mut s, json!({ "path": archive, "name": name }));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !ours(server).contains(&name) {
            assert!(std::time::Instant::now() < deadline, "the new database was never made");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if refused {
            psql_on(server, "postgres", &format!("ALTER DATABASE \"{src}\" ALLOW_CONNECTIONS false"));
        }
        psql_on(server, "postgres", &format!("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = '{src}'"));
        std::fs::write(tools.join("go"), "").unwrap();
        let e = s.wait(job, T).unwrap_err();
        if refused {
            assert_eq!(e.data()["leftDatabase"], json!(name), "{e} {}", e.data());
            assert!(e.to_string().contains(&format!("The new database {name} could not be dropped")), "{e}");
        } else {
            assert_eq!(e.data()["leftDatabase"], Json::Null, "{e} {}", e.data());
            assert_eq!(ours(server), Vec::<String>::new(), "the new database was dropped");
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
        let done = s.run_blocking("database.import", json!({ "path": path, "name": name }), T);
        drop(held);
        let done = done.unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_eq!(done["database"], json!(name), "{}", server.name);
        assert_eq!(psql_on(server, &name, "SELECT count(*) FROM public.t"), "1", "{}", server.name);
    }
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

/// Imports the archive at `path` into a new database without "Keep owners and grants" and into
/// one with it. Without, pg_restore leaves every GRANT and REVOKE out (`--no-acl`): the schema
/// `public` has the new database's own rights (`default`) and the function revoked from PUBLIC
/// is open to it, as every new function is. With it, both are as in the source (`source`).
fn into_new_databases(s: &mut TestSession, server: &'static Server, path: &Path, role: &str, default: &str, source: &str) {
    for (keep, want, closed) in [(false, default, false), (true, source, true)] {
        let (new, _one, _drop) = new_database(server);
        import(s, json!({ "path": path, "name": new, "keepOwners": keep }))
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", path.display(), e.code(), e.data()));
        assert_eq!(schema_rights_of(server, &new, role), want, "{}: Keep owners {keep}", path.display());
        assert_eq!(closed_to(server, &new, role), closed, "{}: Keep owners {keep}", path.display());
    }
}

/// A database made on PostgreSQL 14, whose schema `public` everyone may use and create in, dumped
/// by the newest pg_dump, which writes PUBLIC's rights on `public` as a pair (a REVOKE from PUBLIC
/// and a GRANT to PUBLIC), and `SET transaction_timeout = 0;` in its head, which dbee leaves out
/// for 14. The archive goes in as [`into_new_databases`] says; the plain file's pair and its
/// REVOKE on the function run as written, so the new database has the source's rights.
#[test]
fn rights_of_public_on_public_from_the_newest_pg_dump_on_pg14() {
    require_testdb!();
    let server = pg14();
    let (role, _role) = reader(server);
    let (mut s, src, _gone) = source_database(server, &PUBLIC_SETUP.map(String::from));
    let source = schema_rights_of(server, &src, &role);
    assert!(source.contains(",=UC/") && source.ends_with(" true true"), "{source}");
    let default = template0_rights(server, &role);
    let archive = file(&s, "public.dump");
    pg_dump_newest(server, &src, &archive, &["-Fc"]);
    into_new_databases(&mut s, server, &archive, &role, &default, &source);
    let plain = file(&s, "public.sql");
    pg_dump_newest(server, &src, &plain, &[]);
    let text = std::fs::read_to_string(&plain).unwrap();
    assert!(text.contains("ON SCHEMA public FROM PUBLIC;") && text.contains("ON SCHEMA public TO PUBLIC;"), "no pair in {text}");
    assert!(text.lines().any(|l| l == "SET transaction_timeout = 0;"), "{text}");
    let (new, _one, _drop) = new_database(server);
    import(&mut s, json!({ "path": plain, "name": new })).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(schema_rights_of(server, &new, &role), source);
    assert!(closed_to(server, &new, &role));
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

// ---- what psql runs of a plain file ---------------------------------------------------------------

/// psql runs none of a file's backslash commands: `\!` (alone, and after SQL on its line), `\o |`,
/// `\g |`, `\copy … program`, `\w`, `\i`, `\connect`, `\setenv`, `\set`, `\restrict` of its own, a
/// backquote in `\unrestrict` and a wrong key. Each file fails at that line in psql's own words
/// (exit 3), no program runs and no file is written (no marker file), and the new database is
/// gone.
#[test]
fn a_bang_line_in_a_plain_file_runs_nothing() {
    require_testdb!();
    let server = pgnew();
    let mut s = on(server);
    let marker = s.home.home.join("marker");
    let m = marker.display().to_string();
    let lines = [
        format!("\\! touch {m}"),
        format!("SELECT 4; \\! touch {m}"),
        format!("\\o |touch {m}"),
        format!("SELECT 3 \\g |touch {m}"),
        format!("\\copy (SELECT 1) TO PROGRAM 'touch {m}'"),
        format!("\\w {m}"),
        "\\i /etc/hostname".to_owned(),
        "\\connect postgres".to_owned(),
        format!("\\setenv PAGER 'touch {m}'"),
        "\\set ON_ERROR_STOP 0".to_owned(),
        "\\restrict OTHERKEY".to_owned(),
        format!("\\unrestrict `touch {m}`"),
        "\\unrestrict WRONGKEY".to_owned(),
    ];
    for line in lines {
        let path = file(&s, "bang.sql");
        std::fs::write(&path, format!("{PG_HEAD}CREATE TABLE public.t (a int);\n{line}\nCREATE TABLE public.after (a int);\n{PG_END}")).unwrap();
        let (name, _one, _drop) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "name": name }));
        assert_eq!((e.code(), &e.data()["tool"], &e.data()["exit"]), ("toolFailed", &json!("psql"), &json!(3)), "{line}: {e} {}", e.data());
        let first = e.data()["firstLine"].as_str().unwrap().to_owned();
        assert!(first.contains("backslash commands are restricted") || first.contains("\\unrestrict: wrong key"), "{line}: {first}");
        assert!(!marker.exists(), "{line}: a program ran or a file was written");
        assert_eq!(ours(server), Vec::<String>::new(), "{line}");
    }
}

/// The rows of table `t` in `server`'s database `db`, joined by commas; `no table t` without it.
fn rows_of_t(server: &Server, db: &str) -> String {
    match psql_on(server, db, "SELECT to_regclass('public.t')::text").as_str() {
        "" => "no table t".to_owned(),
        _ => psql_on(server, db, "SELECT string_agg(v, ',' ORDER BY v) FROM t"),
    }
}

/// A plain `pg_dump --clean --create` file of a live database, imported into a new one: psql runs
/// the whole file in one transaction (`--single-transaction`), so the file's `DROP DATABASE` of the
/// live database fails in psql's words before anything else is done there. The live database
/// keeps its table and its row (changed after the dump), and the new database is gone.
#[test]
fn a_pg_dump_clean_create_file_fails_in_psql_s_words_and_the_live_database_keeps_its_row() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let setup = ["CREATE TABLE t (v text)", "INSERT INTO t VALUES ('backup')"].map(String::from);
        let (s0, live, _gone) = source_database(server, &setup);
        drop(s0);
        let mut s = on(server);
        let path = file(&s, "clean-create.sql");
        pg_dump_args(server, &live, &path, &["--clean", "--create"]);
        psql_on(server, &live, "UPDATE t SET v = 'live'");
        let (name, _one, _drop) = new_database(server);
        let answer = import(&mut s, json!({ "path": path, "name": name }));
        let said = match &answer {
            Ok(done) => format!("imported: {done}"),
            Err(e) => format!("[{}] {e} {}", e.code(), e.data()),
        };
        assert_eq!(rows_of_t(server, &live), "live", "{}: the live database changed; the import answered {said}", server.name);
        let e = answer.unwrap_err();
        assert_eq!((e.code(), &e.data()["tool"]), ("toolFailed", &json!("psql")), "{}: {said}", server.name);
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.ends_with("ERROR:  DROP DATABASE cannot run inside a transaction block"), "{}: {first}", server.name);
        assert_eq!(ours(server), Vec::<String>::new(), "{}: the new database was dropped", server.name);
    }
}

/// Files of pg_dump 18 and 14, each with `\restrict <key>` in its head and `\unrestrict <key>` as
/// its last line, load whole: each on its own server, and the 14 file on the newest too.
#[test]
fn pg_dump_18_and_14_files_with_their_own_restrict_load() {
    require_testdb!();
    let mut files = Vec::new();
    for server in [pgnew(), pg14()] {
        // The session's home holds the file: the session is kept with it.
        let mut s = on(server);
        let path = file(&s, &format!("own-restrict-{}.sql", server.name));
        export(&mut s, &path, json!({ "format": "sql" }));
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let key = lines[4].strip_prefix("\\restrict ").unwrap_or_else(|| panic!("{}: line 5 is {:?}", server.name, lines[4]));
        let last = lines.iter().rev().find(|l| !l.is_empty()).copied();
        assert_eq!(last, Some(format!("\\unrestrict {key}").as_str()), "{}", server.name);
        files.push((server, path, s));
    }
    let q = "SELECT (SELECT count(*) FROM shop.orders) || '/' || (SELECT count(*) FROM shop.customers)";
    for (from, into) in [(0, pgnew()), (1, pg14()), (1, pgnew())] {
        let (source, path, _) = &files[from];
        let mut s = on(into);
        let (name, _one, _drop) = new_database(into);
        let done = import(&mut s, json!({ "path": path, "name": name }))
            .unwrap_or_else(|e| panic!("{} into {}: {e} [{}] {}", source.name, into.name, e.code(), e.data()));
        assert_eq!(done["tool"]["tool"], "psql", "{done}");
        assert_eq!(psql_on(into, &name, q), psql_on(source, "dbee", q), "{} into {}", source.name, into.name);
    }
}

/// Rows and a function body that hold what reads like psql's commands (`\restrict`,
/// `\unrestrict`, `\!`) load as they were: pg_dump escapes them in COPY rows (in a table of one
/// column such a row is a whole line that starts `\\restrict` or `\\unrestrict`), and psql reads
/// a function's body as SQL. No program runs.
#[test]
fn restrict_lines_inside_copy_data_load_as_data() {
    require_testdb!();
    let dir = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique("marker"));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("ran");
    let m = marker.display().to_string();
    for server in [pg14(), pgnew()] {
        let setup = [
            "CREATE TABLE n (id int PRIMARY KEY, v text)".to_owned(),
            format!(
                "INSERT INTO n VALUES (1, NULL), (2, E'\\\\unrestrict x'), (3, E'\\\\restrict abc'), (4, E'\\\\! touch {m}'), (5, E'line\\n\\\\unrestrict abc'), (6, chr(13) || 'estrict abc')"
            ),
            format!("CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN ' \\! touch {m}'; END $$"),
            "CREATE TABLE m (v text)".to_owned(),
            "INSERT INTO m VALUES (E'\\\\restrict abc'), (E'\\\\unrestrict abc'), (NULL)".to_owned(),
        ];
        let (mut s, src, _gone) = source_database(server, &setup);
        let path = file(&s, "data.sql");
        export(&mut s, &path, json!({ "format": "sql" }));
        let (name, _one, _drop) = new_database(server);
        import(&mut s, json!({ "path": path, "name": name })).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        let q = "SELECT string_agg(id || '=' || coalesce(md5(v), 'null'), ',' ORDER BY id) || '/' || md5(f()) FROM n";
        assert_eq!(psql_on(server, &name, q), psql_on(server, &src, q), "{}", server.name);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.lines().any(|l| l == "\\\\restrict abc") && text.lines().any(|l| l == "\\\\unrestrict abc"), "{}: {text}", server.name);
        let q = "SELECT string_agg(coalesce(v, 'null'), ',' ORDER BY v NULLS LAST) FROM m";
        assert_eq!(psql_on(server, &name, q), "\\restrict abc,\\unrestrict abc,null", "{}", server.name);
        assert!(!marker.exists(), "{}: a program ran", server.name);
    }
}

/// A psql whose help does not list `\restrict` (older than PostgreSQL's August 2025 releases) is
/// listed with `clientTooOld` and never run: on a plain file, and on an archive, whose script it
/// would run; a set without a psql beside its pg_restore is listed with `noClient` for an
/// archive. Each import answers that no usable tool was found, says why, runs no tool on the
/// file and makes no database.
#[test]
fn a_psql_without_restrict_is_listed_not_run() {
    require_testdb!();
    let server = pg14();
    let ran = "echo ran >> \"$(dirname \"$0\")/file.log\"\nexit 0\n";
    let too_old = stub_set(ran, 0o755, Some(("  \\q                     quit psql", ran)));
    let home = dbee_testkit::temp_home(None, None);
    let path = home.home.join("plain.sql");
    std::fs::write(&path, format!("{PG_HEAD}CREATE TABLE public.t (a int);\n{PG_END}")).unwrap();
    let archive = home.home.join("whole.dump");
    pg_dump_args(server, "dbee", &archive, &["-Fc"]);
    let mut s = stub_session(server, "dbee", too_old.clone(), &home);
    let (name, _one, _drop) = new_database(server);
    let e = import_err(&mut s, json!({ "path": path, "name": name }));
    assert_eq!(e.code(), "toolMissing", "{e} {}", e.data());
    assert!(e.to_string().starts_with("No psql "), "{e}");
    let data = e.data().to_string();
    assert!(data.contains("clientTooOld") && data.contains("this psql cannot turn off its own commands"), "{data}");
    for (tools, code) in [(too_old, "clientTooOld"), (stub_set(ran, 0o755, None), "noClient")] {
        let mut s = stub_session(server, "dbee", tools.clone(), &home);
        let e = import_err(&mut s, json!({ "path": archive, "name": name }));
        assert_eq!(e.code(), "toolMissing", "{code}: {e} {}", e.data());
        assert!(e.data().to_string().contains(code), "{code}: {}", e.data());
        assert!(!tools.join("file.log").exists(), "{code}: a tool ran on the file");
    }
    assert_eq!(ours(server), Vec::<String>::new());
}

/// An archive's owners and grants are restored only with "Keep owners and grants": without it
/// (`--no-owner --no-acl`) a table another role owns belongs to the importing login and that
/// role's grant on another table is not there; with it, both are as in the source.
#[test]
fn keep_owners_off_restores_an_archive_without_owners() {
    require_testdb!();
    for server in [pg14(), pgnew()] {
        let (role, _role) = reader(server);
        let setup = [
            "CREATE TABLE owned (a int)".to_owned(),
            format!("ALTER TABLE owned OWNER TO \"{role}\""),
            "CREATE TABLE granted (a int)".to_owned(),
            format!("GRANT SELECT ON granted TO \"{role}\""),
        ];
        let (mut s, src, _gone) = source_database(server, &setup);
        let login = psql_on(server, &src, "SELECT current_user");
        let path = file(&s, &format!("owners-{}.dump", server.name));
        export(&mut s, &path, json!({ "format": "archive", "keepOwners": true }));
        for (keep, owner, may) in [(false, login.as_str(), "false"), (true, role.as_str(), "true")] {
            let (name, _one, _drop) = new_database(server);
            import(&mut s, json!({ "path": path, "name": name, "keepOwners": keep }))
                .unwrap_or_else(|e| panic!("{} {keep}: {e} [{}] {}", server.name, e.code(), e.data()));
            let q = format!(
                "SELECT (SELECT tableowner FROM pg_tables WHERE tablename = 'owned') || '/' || has_table_privilege('{role}', 'public.granted', 'SELECT')::text"
            );
            assert_eq!(psql_on(server, &name, &q), format!("{owner}/{may}"), "{} Keep owners {keep}", server.name);
        }
    }
}
