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
fn export(s: &mut TestSession, path: &Path, mut params: Json) {
    params["path"] = json!(path);
    s.run_blocking("database.export", params, T).unwrap_or_else(|e| panic!("export: {e} [{}] {}", e.code(), e.data()));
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

/// The databases on `server` whose names start with this file's prefix.
fn ours(server: &Server) -> Vec<String> {
    let names = dbee_testkit::psql(server, &format!("SELECT datname FROM pg_database WHERE starts_with(datname, '{PREFIX}_') ORDER BY 1")).unwrap();
    names.lines().map(str::to_owned).collect()
}

/// A fresh name for a new database, with the databases an earlier run of this file left on
/// `server` dropped first, and a guard that drops it at the end, also after a failed assertion.
/// The tests that make databases run one at a time: each drops the leftovers of the prefix and
/// checks that none is left, which another test's database in flight would upset.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn new_database(server: &'static Server) -> (String, DropAtEnd<'static>, std::sync::MutexGuard<'static, ()>) {
    let one = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for old in ours(server) {
        let _ = dbee_testkit::psql(server, &format!("DROP DATABASE IF EXISTS \"{old}\" WITH (FORCE)"));
    }
    let name = dbee_testkit::unique(PREFIX);
    let guard = DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    (name, guard, one)
}

fn import_err(s: &mut TestSession, params: Json) -> dbee_engine::EngineError {
    match s.run_blocking("database.import", params, T) {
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
        let (name, _drop, _one) = new_database(server);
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
        let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
        let (name, _drop, _one) = new_database(server);
        let e = import_err(&mut s, json!({ "path": path, "into": "new", "name": name }));
        refused_as_rows_only(&e, &path.display().to_string());
        assert_eq!(ours(server), Vec::<String>::new(), "no database was made");
    }
    // pg_dump's own data-only file is the same: rows for tables the new database lacks.
    let data = file(&s, "data.sql");
    std::fs::write(&data, format!("{PG_HEAD}COPY public.t (a) FROM stdin;\n1\n\\.\n{PG_END}")).unwrap();
    let (name, _drop, _one) = new_database(server);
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
            let (name, _drop, _one) = new_database(server);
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
        let (name, _drop, _one) = new_database(server);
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
    let (base, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
        let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
    let (name, _drop, _one) = new_database(server);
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
            let (name, _drop, _one) = new_database(server);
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
            let (name, _drop, _one) = new_database(server);
            s.run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
                .unwrap_or_else(|e| panic!("{} {format}: {e} [{}] {}", server.name, e.code(), e.data()));
            assert_eq!(psql_on(server, &name, "SELECT sc.f(2)"), "3", "{} {format}", server.name);
            psql_on(server, &name, "CALL sc.p(1)");
            let rows = "SELECT string_agg(a || ':' || note, ',' ORDER BY a) FROM sc.t";
            assert_eq!(psql_on(server, &name, rows), "1:END;,10:two", "{} {format}", server.name);
        }
    }
}

// ---- replacing the rows of tables from a file of rows -------------------------------------------

/// Every row of `table` on `db`, as text, in one line: what a replace is compared by.
fn rows_of(server: &Server, db: &str, table: &str) -> String {
    psql_on(server, db, &format!("SELECT coalesce(string_agg(x::text, ' | ' ORDER BY x::text), '') FROM {table} x"))
}

/// Schema `sc`'s catalog on `db`, in one line: its relations with their kinds and grants, its
/// constraints, its indexes, its sequences' values and its triggers.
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
           (SELECT string_agg(tgname::text || ':' || tgenabled::text, ',' ORDER BY tgname) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid WHERE c.relnamespace = 'sc'::regnamespace))",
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
            let done = s
                .run_blocking("database.import", json!({ "path": f, "into": "replace", "schema": "sc" }), T)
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
        let done = s
            .run_blocking("database.import", json!({ "path": path, "into": "replace", "schema": "sc" }), T)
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
    let server = pg14();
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
        ("dumpRefused", format!("{head}{seq}SELECT pg_catalog.setval('public.s', 1, true);\nINSERT INTO \"t\" (\"id\") VALUES (16);\n{end}")),
        ("dumpIncomplete", format!("{head}INSERT INTO \"t\" (\"id\") VALUES (15);\n")),
        ("replaceRefused", format!("{head}INSERT INTO \"p\" (\"id\") VALUES (1);\n{end}")),
        ("badParams", format!("--\n-- PostgreSQL database dump\n--\n\nCREATE TABLE sc.n (a int);\nINSERT INTO sc.n VALUES (1);\n{pg_end}")),
    ];
    for (i, (code, text)) in cases.iter().enumerate() {
        let path = file(&s, &format!("bad{i}.sql"));
        std::fs::write(&path, text).unwrap();
        let e = import_err(&mut s, json!({ "path": path, "into": "replace", "schema": "sc" }));
        assert_eq!(e.code(), *code, "case {i}: {e} {}", e.data());
        assert_eq!(all(), before, "case {i} changed a table");
        assert_eq!(catalog_of(server, &src), catalog, "case {i} changed the catalog");
        assert_eq!(s.inspect()["transfers"], json!([]), "case {i}");
    }
}
