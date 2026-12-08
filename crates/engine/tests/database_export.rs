//! `database.export` on MySQL, MariaDB and SQLite, through the real command: the family's own
//! dump tool with its own TLS options (directly and through the test sshd), and SQLite's own
//! copy of the file (`VACUUM INTO`). The exports read the seeded database `shop` and change
//! nothing; a test that needs the tool to wait holds a table lock in a client session of its own.
//! One export of this file runs at a time.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use common::{T, TestSession, open, pw, save, session, session_in};
use dbee_config::{ConnectionConfig, DbKind, SshAuth, SslMode};
use dbee_dump::tools::{ToolEnv, ToolFamily, found_major, search};
use dbee_engine::{JobId, Json, Outcome};
use dbee_testkit::{Kind, Server, TestDb, require_testdb, require_tool, temp_home};
use serde_json::json;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The dev image's tool of `family` at exactly `major`.
fn tool_of(family: ToolFamily, major: u32) -> Option<dbee_dump::tools::Found> {
    found_major(&search(&ToolEnv::of_this_machine(Vec::new(), Vec::new()), family), family, major)
}

/// Both families' tools of the dev image: `mysqldump` 26.10 and `mariadb-dump` 13.0.
fn require_tools() {
    require_tool!(tool_of(ToolFamily::Mysql, 26), "mysqldump 26.10");
    require_tool!(tool_of(ToolFamily::Mariadb, 13), "mariadb-dump 13.0");
}

/// `server`'s connection to database `shop` as root, in `mode`.
fn config(server: &Server, mode: SslMode, ca: Option<&Path>) -> ConnectionConfig {
    ConnectionConfig {
        name: server.name.clone(),
        kind: if server.kind == Kind::MariaDb { DbKind::MariaDb } else { DbKind::MySql },
        host: "127.0.0.1".into(),
        port: server.port,
        user: "root".into(),
        database: "shop".into(),
        ssl_mode: mode,
        ca_file: ca.map(Path::to_path_buf),
        ..ConnectionConfig::default()
    }
}

fn direct(server: &Server, mode: SslMode, ca: Option<&Path>) -> TestSession {
    let mut s = session();
    let id = save(&mut s, config(server, mode, ca), Some(pw()));
    open(&mut s, json!({ "id": id }));
    s
}

/// Through the test sshd, the host the server's service name.
fn through_sshd(db: &TestDb, server: &Server) -> TestSession {
    through_sshd_in(db, server, SslMode::Prefer, None)
}

/// [`through_sshd`] in `mode` with `ca`.
fn through_sshd_in(db: &TestDb, server: &Server, mode: SslMode, ca: Option<&Path>) -> TestSession {
    let mut s = session_in(temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line)));
    let c = config(server, mode, ca);
    let c =
        ConnectionConfig { host: server.name.clone(), port: server.service_port, ssh: Some(common::ssh_config(SshAuth::Key { path: None })), ..c };
    let id = save(&mut s, c, Some(pw()));
    open(&mut s, json!({ "id": id }));
    s
}

fn started(o: Result<Outcome, dbee_engine::EngineError>) -> JobId {
    match o {
        Ok(Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    }
}

fn out_dir(s: &TestSession) -> PathBuf {
    let dir = s.home.home.join("out");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// The base tables of `shop` on `server`, by the server's own catalog.
fn shop_tables(server: &Server) -> u64 {
    let n = dbee_testkit::mysql(server, "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'shop' AND TABLE_TYPE = 'BASE TABLE'")
        .unwrap();
    n.trim().parse().unwrap()
}

/// The export dialog's data.
fn dialog_of(s: &mut TestSession) -> Json {
    s.run_blocking("database.export", json!({ "dialog": true }), T).unwrap();
    match s.take_ui_requests().pop() {
        Some(dbee_engine::UiRequest::Dialog { name: "exportDatabase", data }) => data,
        other => panic!("{other:?}"),
    }
}

/// Exports `shop` into a new file: the result and the file's text.
fn export(s: &mut TestSession, params: Json) -> Result<(Json, String), dbee_engine::EngineError> {
    let path = out_dir(s).join(dbee_testkit::unique("shop") + ".sql");
    let mut params = params;
    params["path"] = json!(path);
    let done = s.run_blocking("database.export", params, T)?;
    let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
    Ok((done, text))
}

/// A whole dump of `shop`: every table, the tool's trailer, and nothing that names a database.
fn assert_whole(name: &str, text: &str) {
    assert!(text.contains("CREATE TABLE `customers`") && text.contains("INSERT INTO `customers`"), "{name}: {}", &text[..text.len().min(2000)]);
    assert!(text.trim_end().lines().last().is_some_and(|l| l.starts_with("-- Dump completed")), "{name}: no trailer");
    assert!(!text.contains("CREATE DATABASE") && !text.lines().any(|l| l.starts_with("USE ")), "{name}: names a database");
}

/// A connection without a default database: the dialog offers the server's databases and picks
/// none, and the command never guesses one.
#[test]
fn a_connection_without_a_database_picks_none() {
    let db = require_testdb!();
    let server = db.server("mysql80").unwrap();
    let mut s = session();
    let id = save(&mut s, ConnectionConfig { database: String::new(), ..config(server, SslMode::Prefer, None) }, Some(pw()));
    open(&mut s, json!({ "id": id }));
    let dialog = dialog_of(&mut s);
    assert_eq!((&dialog["database"], &dialog["tables"]), (&Json::Null, &json!([])), "{dialog}");
    let databases: Vec<&str> = dialog["databases"].as_array().unwrap().iter().map(|d| d.as_str().unwrap()).collect();
    assert!(databases.contains(&"shop"), "{dialog}");
    assert!(!databases.contains(&"information_schema") && !databases.contains(&"mysql"), "{dialog}");
    let path = out_dir(&s).join("none.sql");
    let e = s.execute("database.export", json!({ "path": path })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
    assert!(!path.exists());
    // With a default database the dialog names it and still lists the others.
    let mut s = direct(server, SslMode::Prefer, None);
    let dialog = dialog_of(&mut s);
    assert_eq!(dialog["database"], json!("shop"), "{dialog}");
    assert!(dialog["databases"].as_array().unwrap().contains(&json!("shop")), "{dialog}");
}

// ---- What the account may read ----------------------------------------------------------------

/// A database `m4b_obj_<unique>` on `server` with a table, a trigger on it, a procedure and an
/// event; and an account `m4b_ro_<unique>` that may read its tables only (no EVENT, no TRIGGER,
/// nothing that shows routines). Dropped at the end.
fn objects_db(server: &Server) -> (String, String, dbee_testkit::DropAtEnd<'_>) {
    let (db, user) = (dbee_testkit::unique("m4b_obj"), dbee_testkit::unique("m4b_ro"));
    let back = format!("m4b_back_{}", &db["m4b_obj_".len()..]);
    let guard = dbee_testkit::DropAtEnd::new(
        server,
        [format!("DATABASE IF EXISTS `{db}`"), format!("DATABASE IF EXISTS `{back}`"), format!("USER IF EXISTS '{user}'@'%'")],
    );
    let sql = format!(
        "CREATE DATABASE `{db}`; USE `{db}`; CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 1); \
         CREATE TRIGGER t_bump BEFORE INSERT ON t FOR EACH ROW SET NEW.n = NEW.n + 1; \
         CREATE PROCEDURE p_count() SELECT COUNT(*) FROM t; \
         CREATE EVENT e_tick ON SCHEDULE EVERY 1 DAY DISABLE DO DELETE FROM t WHERE id < 0; \
         CREATE USER '{user}'@'%' IDENTIFIED BY '{}'; GRANT SELECT, SHOW VIEW, LOCK TABLES ON `{db}`.* TO '{user}'@'%'",
        pw()
    );
    dbee_testkit::mysql(server, &sql).unwrap();
    (db, user, guard)
}

/// The triggers, routines and events of `db` on `server`, as `[triggers, routines, events]`.
fn objects_in(server: &Server, db: &str) -> [u64; 3] {
    let count = |table: &str, column: &str| {
        dbee_testkit::mysql(server, &format!("SELECT COUNT(*) FROM information_schema.{table} WHERE {column} = '{db}'"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    [count("TRIGGERS", "TRIGGER_SCHEMA"), count("ROUTINES", "ROUTINE_SCHEMA"), count("EVENTS", "EVENT_SCHEMA")]
}

/// The family's own client of the dev image, loading `file` into `db` on `server` as root.
fn load_with_client(server: &Server, db: &str, file: &Path) {
    let (name, extra): (&str, &[&str]) = match server.kind {
        Kind::MariaDb => ("mariadb", &["--skip-ssl-verify-server-cert"]),
        _ => ("mysql", &[]),
    };
    let client = require_tool!(dbee_testkit::on_path(name), name);
    let out = std::process::Command::new(client)
        .env("MYSQL_PWD", pw())
        .args(["--host=127.0.0.1", &format!("--port={}", server.port), "--user=root", "--default-character-set=utf8mb4", "--batch"])
        .args(extra)
        .arg(db)
        .stdin(std::fs::File::open(file).unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "{name} {db} < {}: {}", file.display(), String::from_utf8_lossy(&out.stderr));
}

/// A whole export holds the database's triggers, routines and events, and loads back with the
/// family's own client into a new database with all three. An account without the rights to read
/// them gets a file without them and a warning for each, naming the right: never a failure.
#[test]
fn routines_events_and_triggers_or_a_warning_for_each() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let (objects, user, _drop) = objects_db(server);
        // Root: every kind, loaded back.
        let mut s = direct(server, SslMode::Prefer, None);
        let path = out_dir(&s).join(format!("{name}-all.sql"));
        let done =
            s.run_blocking("database.export", json!({ "path": path, "database": objects }), T).unwrap_or_else(|e| panic!("{name}: {e} {}", e.data()));
        assert_eq!(done["warnings"], json!([]), "{name}: {done}");
        let text = std::fs::read_to_string(&path).unwrap();
        for what in ["t_bump", "p_count", "e_tick"] {
            assert!(text.contains(what), "{name}: no {what} in the file");
        }
        let back = format!("m4b_back_{}", &objects["m4b_obj_".len()..]);
        dbee_testkit::mysql(server, &format!("CREATE DATABASE `{back}`")).unwrap();
        load_with_client(server, &back, &path);
        assert_eq!(objects_in(server, &back), [1, 1, 1], "{name}: loaded back");
        // The account without the rights.
        let mut s = session();
        let config = ConnectionConfig { user: user.clone(), database: objects.clone(), ..config(server, SslMode::Prefer, None) };
        let id = save(&mut s, config, Some(pw()));
        open(&mut s, json!({ "id": id }));
        let path = out_dir(&s).join(format!("{name}-ro.sql"));
        let done = s.run_blocking("database.export", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{name}: {e} {}", e.data()));
        let warnings = done["warnings"].as_array().unwrap_or_else(|| panic!("{name}: {done}"));
        let codes: Vec<&str> = warnings.iter().map(|w| w["code"].as_str().unwrap()).collect();
        // `mysqldump` 26 also reads masking policies, from a table the account may not read:
        // `performance_schema.column_masking_policy`, on every MySQL server.
        let mut expected = vec!["eventsLeftOut", "routinesLeftOut", "triggersLeftOut"];
        if name == "mysql80" {
            expected.push("maskingPoliciesLeftOut");
        }
        assert_eq!(codes, expected, "{name}: {done}");
        if name == "mysql80" {
            assert!(warnings[3]["message"].as_str().unwrap().contains("performance_schema.column_masking_policy"), "{name}: {done}");
        }
        assert!(warnings[0]["message"].as_str().unwrap().contains("EVENT"), "{name}: {done}");
        assert!(warnings[2]["message"].as_str().unwrap().contains("TRIGGER"), "{name}: {done}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("CREATE TABLE `t`") && !text.contains("t_bump") && !text.contains("p_count") && !text.contains("e_tick"), "{name}");
    }
}

/// The export of `db` on `server`, with `params`, by a new account that `grants` makes: in it
/// `{user}`, `{role}` and `{db}` stand for theirs and `{exact}` for `db` with each `_` escaped (a
/// name without a wildcard). The account and its role are dropped at the end. The result and the
/// file's text.
fn export_as(server: &Server, db: &str, grants: &str, params: Json) -> (Json, String) {
    let (user, role) = (dbee_testkit::unique("m4b_acct"), dbee_testkit::unique("m4b_role"));
    let _drop = dbee_testkit::DropAtEnd::new(server, [format!("USER IF EXISTS '{user}'@'%'"), format!("ROLE IF EXISTS `{role}`")]);
    let grants = grants
        .replace("{user}", &format!("'{user}'@'%'"))
        .replace("{role}", &format!("`{role}`"))
        .replace("{exact}", &db.replace('_', "\\_"))
        .replace("{db}", db);
    dbee_testkit::mysql(server, &format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{}'; {grants}", pw())).unwrap();
    let mut s = session();
    let config = ConnectionConfig { user: user.clone(), database: db.to_owned(), ..config(server, SslMode::Prefer, None) };
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    let path = out_dir(&s).join(format!("{user}.sql"));
    let mut params = params;
    params["path"] = json!(path);
    let done = s.run_blocking("database.export", params, T).unwrap_or_else(|e| panic!("{}: {e} {}", server.name, e.data()));
    (done, std::fs::read_to_string(&path).unwrap())
}

/// The codes of an export's warnings.
fn codes(done: &Json) -> Vec<&str> {
    done["warnings"].as_array().unwrap_or_else(|| panic!("{done}")).iter().map(|w| w["code"].as_str().unwrap()).collect()
}

/// `kinds`, then on MySQL the masking policies, which `mysqldump` 26 reads from a table none of
/// these accounts may read.
fn left_out<'a>(name: &str, kinds: &[&'a str]) -> Vec<&'a str> {
    let mut all = kinds.to_vec();
    if name.starts_with("mysql") {
        all.push("maskingPoliciesLeftOut");
    }
    all
}

/// Rights that come through the account's default role: `SHOW GRANTS` shows them (MySQL adds
/// them to the account's own lines, MariaDB lists the role's), so a role with the tables only
/// leaves out events, routines and triggers, each with a warning, never a failure; a role with
/// every right leaves out nothing.
#[test]
fn rights_through_the_default_role() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let (objects, _ro, _drop) = objects_db(server);
        let default = if server.kind == Kind::MariaDb { "SET DEFAULT ROLE {role} FOR {user}" } else { "SET DEFAULT ROLE {role} TO {user}" };
        let role = |rights: &str| ["CREATE ROLE {role}", rights, "GRANT {role} TO {user}", default].join("; ");
        let tables = role("GRANT SELECT, SHOW VIEW, LOCK TABLES ON `{db}`.* TO {role}");
        let (done, text) = export_as(server, &objects, &tables, json!({}));
        assert_eq!(codes(&done), left_out(name, &["eventsLeftOut", "routinesLeftOut", "triggersLeftOut"]), "{name}: {done}");
        assert!(text.contains("CREATE TABLE `t`") && !text.contains("t_bump") && !text.contains("p_count") && !text.contains("e_tick"), "{name}");
        let every = if server.kind == Kind::MariaDb {
            role("GRANT SELECT, SHOW VIEW, LOCK TABLES, EVENT, TRIGGER, SHOW CREATE ROUTINE ON `{db}`.* TO {role}")
        } else {
            role("GRANT SELECT, SHOW VIEW, LOCK TABLES, EVENT, TRIGGER ON `{db}`.* TO {role}; GRANT SHOW_ROUTINE ON *.* TO {role}")
        };
        let (done, text) = export_as(server, &objects, &every, json!({}));
        assert_eq!(codes(&done), left_out(name, &[]), "{name}: {done}");
        for what in ["t_bump", "p_count", "e_tick"] {
            assert!(text.contains(what), "{name}: no {what} in the file");
        }
    }
}

/// Two database rows of one account: one names the database exactly, one is a pattern that takes
/// it too. The server applies the exact row alone, so the pattern's EVENT and TRIGGER give
/// nothing: both kinds are left out with a warning, never a failure.
#[test]
fn an_exact_database_row_hides_a_pattern_row() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let (objects, _ro, _drop) = objects_db(server);
        let grants = "GRANT SELECT, SHOW VIEW, LOCK TABLES ON `{exact}`.* TO {user}; GRANT EVENT, TRIGGER ON `m4b\\_obj\\_%`.* TO {user}";
        let (done, text) = export_as(server, &objects, grants, json!({}));
        assert_eq!(codes(&done), left_out(name, &["eventsLeftOut", "routinesLeftOut", "triggersLeftOut"]), "{name}: {done}");
        assert!(text.contains("CREATE TABLE `t`") && !text.contains("t_bump") && !text.contains("e_tick"), "{name}");
    }
}

/// The TRIGGER right on one table: the tool dumps that table's triggers. The whole database's
/// export warns that the file holds no other table's; the export of that table alone does not.
#[test]
fn the_trigger_right_on_one_table() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let (objects, _ro, _drop) = objects_db(server);
        let grants = "GRANT SELECT, SHOW VIEW, LOCK TABLES ON `{db}`.* TO {user}; GRANT TRIGGER ON `{db}`.`t` TO {user}";
        let (done, text) = export_as(server, &objects, grants, json!({}));
        assert_eq!(codes(&done), left_out(name, &["eventsLeftOut", "routinesLeftOut", "triggersLeftOut"]), "{name}: {done}");
        assert!(text.contains("t_bump"), "{name}: the trigger of t is not in the file");
        assert!(done["warnings"][2]["message"].as_str().unwrap().contains("other than t:"), "{name}: {done}");
        let (done, text) = export_as(server, &objects, grants, json!({ "tables": [{ "schema": objects, "table": "t" }] }));
        assert_eq!(codes(&done), left_out(name, &[]), "{name}: {done}");
        assert!(text.contains("t_bump"), "{name}: the trigger of t is not in the file");
    }
}

/// Every MySQL-family server, directly, in each TLS mode: the dialog, the progress and the result
/// count the database's tables (not the server's), and the file is a whole dump. MySQL 5.7 in a
/// TLS mode is refused in the driver's words: its image offers only ciphers rustls lacks.
#[test]
fn database_export_on_each_mysql_family_server() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    let mut ran = Vec::new();
    for server in db.servers_of(&[Kind::MySql, Kind::MariaDb]) {
        let five = server.kind == Kind::MySql && server.major() == 5;
        let tables = shop_tables(server);
        assert!(tables >= 2, "{}", server.name);
        // MySQL 5.7's image offers only Diffie-Hellman ciphers, which rustls lacks: dbee's own
        // connection refuses it in a TLS mode, so the export is reached only without TLS.
        let ca = Some(db.ca_file.as_path());
        let modes: &[(SslMode, Option<&Path>)] = if five {
            &[(SslMode::Disable, None), (SslMode::Prefer, None)]
        } else {
            &[
                (SslMode::Disable, None),
                (SslMode::Prefer, None),
                (SslMode::Require, None),
                (SslMode::Require, ca),
                (SslMode::VerifyCa, ca),
                (SslMode::VerifyFull, ca),
            ]
        };
        for (mode, ca) in modes.iter().copied() {
            let name = format!("{} {mode:?}{}", server.name, if ca.is_some() { " with the CA file" } else { "" });
            let mut s = direct(server, mode, ca);
            let r = export(&mut s, json!({}));
            let (done, text) = r.unwrap_or_else(|e| panic!("{name}: {e} [{}] {}", e.code(), e.data()));
            assert_whole(&name, &text);
            assert_eq!(done["tables"], json!(tables), "{name}: {done}");
            assert_eq!(dialog_of(&mut s)["tables"].as_array().unwrap().len() as u64, tables, "{name}");
            let family = if server.kind == Kind::MariaDb { "mariadb-dump" } else { "mysqldump" };
            assert_eq!(done["tool"]["tool"], json!(family), "{name}: {done}");
            assert_eq!(s.inspect()["transfers"], json!([]));
            assert_eq!(files(&out_dir(&s)).len(), 1, "{name}: no part file left");
            ran.push(format!("{name}: {} {}", done["tool"]["tool"], done["tool"]["version"]));
        }
    }
    eprintln!("{}", ran.join("\n"));
    assert!(ran.len() >= 26, "{ran:?}");
}

/// A cell larger than `mysqldump`'s own packet limit (24 MiB) exports whole: dbee gives the tool
/// the largest limit it takes. On the MySQL servers of version 8 and newer (a MariaDB server's
/// own limit, 16 MiB, holds no larger cell), in a database of the test's own.
#[test]
fn a_cell_larger_than_the_tool_s_default_packet_exports_whole() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    const CELL: usize = 30 << 20;
    let mut ran = 0;
    for server in db.servers_of(&[Kind::MySql]).filter(|s| s.major() >= 8) {
        let name = dbee_testkit::unique("m4b_big");
        let _gone = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{name}`")]);
        let sql = format!(
            "CREATE DATABASE `{name}`; CREATE TABLE `{name}`.t (id INT PRIMARY KEY, b LONGBLOB); INSERT INTO `{name}`.t VALUES (1, REPEAT('ab', {}))",
            CELL / 2
        );
        dbee_testkit::mysql(server, &sql).unwrap();
        let length = dbee_testkit::mysql(server, &format!("SELECT LENGTH(b) FROM `{name}`.t")).unwrap();
        assert_eq!(length.trim(), CELL.to_string(), "{}: the cell was stored whole", server.name);
        let mut s = session();
        let id = save(&mut s, ConnectionConfig { database: name.clone(), ..config(server, SslMode::Disable, None) }, Some(pw()));
        open(&mut s, json!({ "id": id }));
        let path = out_dir(&s).join("big.sql");
        s.run_blocking("database.export", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        let text = std::fs::read_to_string(&path).unwrap();
        let hex = text.find("(1,0x").map(|at| &text[at + 5..]).and_then(|rest| rest.split(')').next()).unwrap_or("");
        assert_eq!(hex.len(), CELL * 2, "{}: the cell's length in the file", server.name);
        assert!(hex.as_bytes().chunks(4).all(|c| c == b"6162"), "{}: the cell's bytes", server.name);
        ran += 1;
    }
    assert!(ran >= 2, "{ran}");
}

/// Every MySQL-family server through the test sshd, the host the server's service name (which
/// resolves only behind the sshd).
#[test]
fn through_the_sshd_on_each_mysql_family_server() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    for server in db.servers_of(&[Kind::MySql, Kind::MariaDb]) {
        let mut s = through_sshd(db, server);
        let (done, text) = export(&mut s, json!({})).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", server.name, e.code(), e.data()));
        assert_whole(&server.name, &text);
        assert_eq!(done["tables"], json!(shop_tables(server)), "{}", server.name);
        eprintln!("{} through the sshd: {} {}", server.name, done["tool"]["tool"], done["tool"]["version"]);
    }
}

/// What the dialog and the result say of a MySQL-family tool through SSH under `verify-full`.
fn ssh_sentence(server: &Server) -> &'static str {
    if server.kind == Kind::MariaDb {
        "Through SSH, mariadb-dump accepts only the certificate dbee checked when it connected."
    } else {
        "Through SSH, mysqldump checks the certificate against the CA but cannot check the server's name."
    }
}

/// Every MySQL-family server dbee reaches with TLS, through the test sshd in each mode that has
/// it: the export runs (MariaDB's tool given the certificate dbee's connection accepted, MySQL's
/// the CA), and under `verify-full` the tool state and the result say what the tool checks.
#[test]
fn through_the_sshd_in_each_tls_mode() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    let ca = Some(db.ca_file.as_path());
    let mut ran = Vec::new();
    // MySQL 5.7's image offers only ciphers rustls lacks: dbee's own connection has no TLS there.
    for server in db.servers_of(&[Kind::MySql, Kind::MariaDb]).filter(|s| !(s.kind == Kind::MySql && s.major() == 5)) {
        for (mode, ca) in [(SslMode::Require, None), (SslMode::Require, ca), (SslMode::VerifyCa, ca), (SslMode::VerifyFull, ca)] {
            let name = format!("{} {mode:?}{} through the sshd", server.name, if ca.is_some() { " with the CA file" } else { "" });
            let mut s = through_sshd_in(db, server, mode, ca);
            let state = s.run_blocking("database.findTools", json!({}), T).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(state["refusal"], Json::Null, "{name}: {state}");
            let (done, text) = export(&mut s, json!({})).unwrap_or_else(|e| panic!("{name}: {e} [{}] {}", e.code(), e.data()));
            assert_whole(&name, &text);
            let note = if mode == SslMode::VerifyFull {
                let code = if server.kind == Kind::MariaDb { "certificatePinned" } else { "nameUnchecked" };
                json!({ "code": code, "message": ssh_sentence(server) })
            } else {
                Json::Null
            };
            assert_eq!(state["tlsNote"], note, "{name}: {state}");
            assert_eq!(done["tlsNote"], note, "{name}: {done}");
            ran.push(name);
        }
    }
    eprintln!("{}", ran.join("\n"));
    assert!(ran.len() >= 16, "{ran:?}");
}

/// MariaDB's tool through the test sshd under `verify-ca`, its command built at the dump level:
/// given the SHA-256 that dbee's own connection through the tunnel kept, it dumps; given any
/// other, it refuses in its own words. (The export through the sshd gives it the kept one:
/// `through_the_sshd_in_each_tls_mode`.)
#[test]
fn mariadb_dump_through_the_sshd_takes_only_the_certificate_dbee_accepted() {
    use dbee_dump::command::{ToolCommand, mysql};
    use dbee_dump::tls::{TlsInput, ToolTls, Via, tls_plan};
    use std::io::Read;
    use std::sync::Arc;
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    let tool = tool_of(ToolFamily::Mariadb, 13).unwrap();
    let version = tool.reported.as_ref().unwrap().version;
    let rt = tokio::runtime::Runtime::new().unwrap();
    let home = temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
    let env = dbee_ssh::SshEnv { ssh_dir: Some(home.ssh_dir()), agent: dbee_ssh::AgentSource::None };
    let ssh = common::ssh_config(SshAuth::Key { path: None });
    let tunnel = Arc::new(rt.block_on(dbee_ssh::Tunnel::open(&ssh, &env, &dbee_ssh::SshSecrets::default(), None)).unwrap());
    let drivers = dbee_drivers::all();
    let base = dbee_testkit::repo_root().join("target").join("testkit").join("database");
    std::fs::create_dir_all(&base).unwrap();
    let mut ran = 0;
    for server in db.servers_of(&[Kind::MariaDb]) {
        let c = ConnectionConfig {
            host: server.name.clone(),
            port: server.service_port,
            ssh: Some(ssh.clone()),
            ..config(server, SslMode::VerifyCa, Some(db.ca_file.as_path()))
        };
        let target = dbee_driver::Target {
            config: &c,
            password: Some(&db.password),
            tunnel: Some(Arc::clone(&tunnel)),
            purpose: dbee_driver::Purpose::Browse,
            create_file: false,
            allowed_dirs: None,
        };
        let conn = rt.block_on(drivers.for_kind(DbKind::MariaDb).unwrap().connect(target)).unwrap();
        let kept = conn.tls_fingerprint().unwrap_or_else(|| panic!("{}: no fingerprint kept", server.name));
        let mut other = kept;
        other[0] ^= 1;
        for (fingerprint, takes) in [(kept, true), (other, false)] {
            let name = format!("{} {}", server.name, if takes { "the kept certificate" } else { "another certificate" });
            let input = TlsInput {
                family: ToolFamily::Mariadb,
                tool: version,
                mode: SslMode::VerifyCa,
                ca: Some(db.ca_file.clone()),
                browse_tls: true,
                via: Via::Ssh,
                allow_public_key: false,
                fingerprint: Some(fingerprint),
                ssl_fp: true,
            };
            let Ok(ToolTls::My(tls)) = tls_plan(&input) else { panic!("{name}: {input:?}") };
            let forward = rt.block_on(tunnel.forward(&server.name, server.service_port, mysql::FORWARD_ACCEPTS)).unwrap();
            let run = dbee_dump::secrets::RunDir::create(&base).unwrap();
            let mut cmd = ToolCommand::new(tool.program(), &run);
            let to = mysql::MyTarget { host: &server.name, port: server.service_port, forward: Some(forward.addr.port()), user: "root" };
            mysql::connect(&mut cmd, &run, &to, &db.password, &tls).unwrap();
            cmd.flag("--no-data").names(&["shop"]).unwrap();
            let mut running = dbee_dump::run::start(cmd, dbee_dump::run::Limits::default(), None).unwrap();
            forward.admit_only(running.pid());
            let mut out = String::new();
            running.take_stdout().unwrap().read_to_string(&mut out).unwrap();
            let ended = running.wait().unwrap();
            assert_eq!(ended.success(), takes, "{name}: {:?}", ended.lines);
            if takes {
                assert!(out.contains("CREATE TABLE `customers`"), "{name}: {out}");
            } else {
                assert!(ended.lines.iter().any(|l| l.contains("Fingerprint validation")), "{name}: {:?}", ended.lines);
            }
        }
        ran += 1;
    }
    rt.block_on(tunnel.close());
    assert!(ran >= 2, "{ran}");
}

/// A CA file changed between dbee's login and the export: the tool reads it itself and fails in
/// its own words (MySQL's tool under `verify-ca`, MariaDB's under `verify-full`, each given the
/// CA file). The system's bundle does not hold the test CA.
#[test]
fn a_ca_file_changed_after_the_login_fails_in_the_tool_s_words() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    let bundle = std::fs::read("/etc/ssl/certs/ca-certificates.crt").expect("the system's CA bundle");
    let mut ran = 0;
    for server in db.servers_of(&[Kind::MySql, Kind::MariaDb]).filter(|s| !(s.kind == Kind::MySql && s.major() == 5)) {
        let mode = if server.kind == Kind::MariaDb { SslMode::VerifyFull } else { SslMode::VerifyCa };
        let dir = dbee_testkit::repo_root().join("target").join("testkit").join("database");
        std::fs::create_dir_all(&dir).unwrap();
        let ca = dir.join(dbee_testkit::unique("ca") + ".crt");
        std::fs::copy(&db.ca_file, &ca).unwrap();
        let mut s = direct(server, mode, Some(&ca));
        std::fs::write(&ca, &bundle).unwrap();
        let e = export(&mut s, json!({})).err().unwrap_or_else(|| panic!("{}: the export ran", server.name));
        assert_eq!(e.code(), "toolFailed", "{}: {e} {}", server.name, e.data());
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.contains("2026"), "{}: {first}", server.name);
        assert_eq!(files(&out_dir(&s)), Vec::<String>::new(), "{}: no file left", server.name);
        std::fs::remove_file(&ca).unwrap();
        ran += 1;
    }
    assert!(ran >= 4, "{ran}");
}

/// MySQL 5.7's root logs in with `mysql_native_password`, a plugin of MySQL's newer client tools,
/// found in the folder next to the tool's: the export runs, and the rule names that folder.
#[test]
fn mysql57_with_native_password_uses_the_plugin_dir() {
    let db = require_testdb!();
    let tool = require_tool!(tool_of(ToolFamily::Mysql, 26), "mysqldump 26.10");
    let _one = serial();
    let real = std::fs::canonicalize(tool.path_of("mysqldump")).unwrap();
    let plugins = dbee_dump::export::plugin_dir(&real).expect("the dev image's MySQL tools have a plugin folder");
    assert!(plugins.join("mysql_native_password.so").exists(), "{}", plugins.display());
    let server = db.server("mysql57").unwrap();
    let mut s = direct(server, SslMode::Disable, None);
    let (done, text) = export(&mut s, json!({})).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_whole("mysql57", &text);
    assert_eq!(done["tool"]["version"].as_str().map(|v| v.starts_with("26.")), Some(true), "{done}");
}

/// Picked tables only, and a picked name that starts with `--` stays a table name, never an option.
#[test]
fn picked_tables_only_and_names_never_options() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let mut s = direct(server, SslMode::Prefer, None);
        let (done, text) = export(&mut s, json!({ "tables": [{ "schema": "shop", "table": "customers" }] })).unwrap();
        assert!(text.contains("CREATE TABLE `customers`") && !text.contains("CREATE TABLE `orders`"), "{name}");
        assert_eq!(done["tables"], json!(1));
        let e = export(&mut s, json!({ "tables": [{ "schema": "shop", "table": "--xml" }] })).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{name}: {e} {}", e.data());
        assert!(e.to_string().contains("--xml"), "{name}: the tool looked for a table named --xml: {e}");
        assert_eq!(files(&out_dir(&s)).len(), 1, "{name}: the failed export left no file");
    }
}

/// The pid of this test process's child whose command line holds `marker`.
fn child_with(marker: &str) -> u32 {
    let me = std::process::id().to_string();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let found = std::fs::read_dir("/proc").unwrap().flatten().find_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.to_owned();
            let cmdline = String::from_utf8_lossy(&std::fs::read(e.path().join("cmdline")).ok()?).into_owned();
            (parent == me && cmdline.contains(marker)).then_some(pid)
        });
        if let Some(pid) = found {
            return pid;
        }
        assert!(Instant::now() < deadline, "no tool started");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn proc_text(pid: u32, what: &str) -> String {
    String::from_utf8_lossy(&std::fs::read(format!("/proc/{pid}/{what}")).unwrap_or_default()).replace('\0', " ")
}

/// The sessions of `root` on `server` running a statement, other than this query and the
/// holder's sleep: the tool's, while it waits on the held lock.
fn readers(server: &Server) -> u64 {
    let sql = "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE USER = 'root' AND COMMAND <> 'Sleep' AND ID <> CONNECTION_ID() AND COALESCE(INFO, '') NOT LIKE '%SLEEP(%'";
    dbee_testkit::mysql(server, sql).unwrap().trim().parse().unwrap()
}

/// While the tool runs, the password is in its option file (0600) only: not on its command line,
/// not in its environment. A cancel then ends the tool, its server session and the part file.
#[test]
fn password_only_in_the_option_file_and_cancel_leaves_nothing() {
    let db = require_testdb!();
    require_tools();
    let _one = serial();
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let mut s = direct(server, SslMode::Prefer, None);
        let dir = out_dir(&s);
        let held = dbee_testkit::hold(server, "LOCK TABLES shop.customers WRITE").unwrap();
        let job = started(s.execute("database.export", json!({ "path": dir.join("shop.sql") })));
        let pid = child_with("--defaults-file=");
        let cmdline = proc_text(pid, "cmdline");
        let environ = proc_text(pid, "environ");
        let password = pw();
        assert!(!cmdline.contains(&password) && !environ.contains(&password), "{name}: {cmdline}\n{environ}");
        assert!(environ.contains("MYSQL_TEST_LOGIN_FILE=") && !environ.contains("MYSQL_PWD"), "{name}: {environ}");
        let my_cnf = cmdline.split_whitespace().find_map(|a| a.strip_prefix("--defaults-file=")).unwrap().to_owned();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&my_cnf).unwrap().permissions().mode() & 0o777, 0o600, "{name}");
        assert!(std::fs::read_to_string(&my_cnf).unwrap().contains(&password), "{name}");
        let deadline = Instant::now() + Duration::from_secs(20);
        while readers(server) == 0 {
            assert!(Instant::now() < deadline, "{name}: the tool's session never waited on the lock");
            std::thread::sleep(Duration::from_millis(50));
        }
        s.run_blocking("export.cancel", json!({ "job": job.0 }), T).unwrap();
        let e = s.wait(job, T).unwrap_err();
        assert_eq!(e.code(), "cancelled", "{name}: {e} {}", e.data());
        let deadline = Instant::now() + Duration::from_secs(20);
        while readers(server) != 0 {
            assert!(Instant::now() < deadline, "{name}: the tool's server session outlived the cancel (the lock is still held)");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!Path::new(&my_cnf).exists(), "{name}: the option file is gone");
        assert_eq!(files(&dir), Vec::<String>::new(), "{name}: no file, no part file");
        drop(held);
    }
}

/// MySQL's archive format does not exist: asked for, it is refused at once.
#[test]
fn mysql_family_refuses_the_archive_format() {
    let db = require_testdb!();
    let server = db.server("mysql80").unwrap();
    let mut s = direct(server, SslMode::Prefer, None);
    let path = out_dir(&s).join("x.dump");
    let e = s.execute("database.export", json!({ "path": path, "format": "archive" })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
}

// ---- SQLite --------------------------------------------------------------------------------------

/// A session on a copy of `file`, made in its home as `db.sqlite`.
fn sqlite_session(file: &Path) -> TestSession {
    let mut s = session();
    let copy = s.home.home.join("db.sqlite");
    std::fs::copy(file, &copy).unwrap();
    let c = ConnectionConfig { name: "file".into(), kind: DbKind::Sqlite, file: Some(copy), ..ConnectionConfig::default() };
    let id = save(&mut s, c, None);
    open(&mut s, json!({ "id": id }));
    s
}

/// The `sqlite3` shell's hash of a database's content and schema: each value by its type and its
/// bytes, so a negative zero is not a positive one.
fn sha3(sqlite3: &Path, file: &Path) -> String {
    sqlite_shell(sqlite3, file, ".sha3sum --schema")
}

/// The seed exported through the command is a copy of its database file: the same content and
/// schema; the dialog's, the progress's and the result's table counts agree. `what`, `tables`
/// and `format` do not apply to SQLite: refused, and nothing is written.
#[test]
fn sqlite_database_export_command() {
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let dir = dbee_testkit::repo_root().join("target").join("sqlite-db");
    std::fs::create_dir_all(&dir).unwrap();
    let seed = dbee_testkit::sqlite_seeded(&dir);
    let mut s = sqlite_session(&seed);
    let dialog = dialog_of(&mut s);
    assert_eq!(dialog["tool"], Json::Null);
    let path = out_dir(&s).join("seed.sqlite");
    for (key, value) in [("what", json!("data")), ("tables", json!([{ "schema": "main", "table": "customers" }])), ("format", json!("sql"))] {
        let e = s.execute("database.export", json!({ "path": path, key: value })).unwrap_err();
        assert_eq!(e.code(), "badParams", "{key}: {e}");
    }
    assert!(!path.exists(), "nothing written");
    let done = s.run_blocking("database.export", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["tables"], json!(dialog["tables"].as_array().unwrap().len()), "{done}");
    assert_eq!((&done["tool"], &done["bytes"], &done["warnings"]), (&Json::Null, &json!(std::fs::metadata(&path).unwrap().len()), &json!([])));
    assert!(std::fs::read(&path).unwrap().starts_with(b"SQLite format 3\0"), "a database file");
    assert_eq!(sha3(&sqlite3, &path), sha3(&sqlite3, &s.home.home.join("db.sqlite")));
}

/// An isolated run, whose list holds only servers, exports a SQLite file in its own folders: a
/// file is no target (as `connection.open` has it), and the copy may write the destination there.
#[test]
fn sqlite_database_export_in_an_isolated_run() {
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let file = sqlite_file(&sqlite3, "isolated", "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);");
    let mut s = common::session_adjusted(|o| o.allowed_targets = Some(vec![("127.0.0.1".into(), 1)]));
    let copy = s.home.home.join("db.sqlite");
    std::fs::copy(&file, &copy).unwrap();
    let _ = std::fs::remove_file(&file);
    let c = ConnectionConfig { name: "file".into(), kind: DbKind::Sqlite, file: Some(copy.clone()), ..ConnectionConfig::default() };
    let id = save(&mut s, c, None);
    open(&mut s, json!({ "id": id }));
    let path = out_dir(&s).join("isolated.sqlite");
    let done = s.run_blocking("database.export", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["path"], json!(path), "{done}");
    assert_eq!(sha3(&sqlite3, &path), sha3(&sqlite3, &copy));
}

/// The copy is exact: rowids with a gap, a negative zero, the AUTOINCREMENT counter, the
/// statistics, `user_version` and `application_id`, a virtual table. Of a database in WAL mode
/// with a write a query tab has not committed, it holds what is committed, and it is not in WAL
/// mode itself.
#[test]
fn sqlite_export_is_an_exact_copy_of_what_is_committed() {
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let file = sqlite_file(
        &sqlite3,
        "exact",
        "PRAGMA journal_mode = WAL; PRAGMA user_version = 7; PRAGMA application_id = 42;
         CREATE TABLE r(a TEXT, y); INSERT INTO r VALUES ('a', -0.0), ('b', 1), ('c', 2); DELETE FROM r WHERE a = 'b';
         CREATE TABLE s(id INTEGER PRIMARY KEY AUTOINCREMENT, v); INSERT INTO s(v) VALUES (1), (2), (3); DELETE FROM s WHERE id = 3;
         CREATE VIRTUAL TABLE ft USING fts5(body); INSERT INTO ft VALUES ('hello world'); ANALYZE;",
    );
    let mut s = sqlite_session(&file);
    let _ = std::fs::remove_file(&file);
    let db = s.home.home.join("db.sqlite");
    let committed = sha3(&sqlite3, &db);
    s.run_blocking("tab.newQuery", json!({ "text": "BEGIN; INSERT INTO s(v) VALUES (9);" }), T).unwrap();
    s.run_blocking("query.run", json!({}), T).unwrap();
    let path = out_dir(&s).join("exact.sqlite");
    s.run_blocking("database.export", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(sha3(&sqlite3, &path), committed, "the copy holds what is committed, each value as it is stored");
    let one = |sql: &str| sqlite_shell(&sqlite3, &path, sql).trim().to_owned();
    assert_eq!(one("SELECT group_concat(rowid) FROM r"), "1,3");
    assert_eq!(one("SELECT group_concat(id) FROM s"), "1,2", "not the row the tab has not committed");
    assert_eq!(one("SELECT seq FROM sqlite_sequence WHERE name = 's'"), "3");
    assert_eq!(one("SELECT count(*) > 0 FROM sqlite_stat1"), "1");
    assert_eq!((one("PRAGMA user_version"), one("PRAGMA application_id")), ("7".to_owned(), "42".to_owned()));
    assert_eq!(one("SELECT count(*) FROM ft WHERE ft MATCH 'hello'"), "1");
    assert_eq!(one("PRAGMA journal_mode"), "delete");
}

/// A file at the destination is replaced whole by the copy (`force`).
#[test]
fn sqlite_export_replaces_a_file_whole() {
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let file = sqlite_file(&sqlite3, "replace", "CREATE TABLE t(a); INSERT INTO t VALUES (1);");
    let mut s = sqlite_session(&file);
    let _ = std::fs::remove_file(&file);
    let out = out_dir(&s);
    let path = out.join("there.sqlite");
    std::fs::write(&path, vec![b'x'; 1 << 20]).unwrap();
    s.run_blocking("database.export", json!({ "path": path, "force": true }), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(sha3(&sqlite3, &path), sha3(&sqlite3, &s.home.home.join("db.sqlite")));
    assert!(std::fs::metadata(&path).unwrap().len() < 1 << 20, "nothing of the old file is left");
    assert_eq!(files(&out), ["there.sqlite"]);
}

/// A session whose query tab holds the SQLite file `file` locked: `BEGIN EXCLUSIVE` in a file in
/// SQLite's rollback journal mode, so that no other connection reads it until the session lets it go.
fn holding(file: &Path) -> TestSession {
    let mut s = session();
    let c = ConnectionConfig { name: "holder".into(), kind: DbKind::Sqlite, file: Some(file.to_path_buf()), ..ConnectionConfig::default() };
    let id = save(&mut s, c, None);
    open(&mut s, json!({ "id": id }));
    s.run_blocking("tab.newQuery", json!({ "text": "BEGIN EXCLUSIVE;" }), T).unwrap();
    s.run_blocking("query.run", json!({}), T).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    s
}

/// An export stopped while another session holds the file locked, so that its copy cannot have
/// ended before the stop on any disk, by CANCEL or by closing the connection: once the file is let
/// go, no copy is made, no part file is left and the file it would replace stays as it was. A
/// cancelled export answers `cancelled`; the result of a connection closed meanwhile is dropped.
#[test]
fn a_stopped_sqlite_export_leaves_no_file() {
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let file = sqlite_file(&sqlite3, "held", "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);");
    for how in ["export.cancel", "connection.close"] {
        let mut s = sqlite_session(&file);
        let mut holder = holding(&s.home.home.join("db.sqlite"));
        let out = out_dir(&s);
        let there = out.join("held.sqlite");
        std::fs::write(&there, "keep me\n").unwrap();
        let job = started(s.execute("database.export", json!({ "path": there, "force": true })));
        if how == "export.cancel" {
            s.run_blocking("export.cancel", json!({ "job": job.0 }), T).unwrap();
        } else {
            s.run_blocking("connection.close", json!({ "force": true }), T).unwrap();
        }
        holder.run_blocking("connection.close", json!({ "force": true }), T).unwrap();
        let r = s.wait(job, T);
        if how == "export.cancel" {
            let e = r.unwrap_err();
            assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
        } else {
            assert_eq!(r.unwrap(), json!({ "ignored": true }), "{how}");
        }
        assert_eq!(files(&out), ["held.sqlite"], "{how}: no part file");
        assert_eq!(std::fs::read_to_string(&there).unwrap(), "keep me\n", "{how}");
    }
    let _ = std::fs::remove_file(&file);
}

/// A `mysqldump` that ends 0 but wrote nothing, or a dump without the tool's trailer (cut short),
/// made no export: `toolFailed`, and no file is left. Text on its error output alone, with a
/// whole dump, is no failure.
#[test]
fn an_empty_or_cut_dump_fails_and_error_text_alone_does_not() {
    use std::os::unix::fs::PermissionsExt;
    let db = require_testdb!();
    let server = db.server("mysql80").unwrap();
    let _one = serial();
    let version = "echo 'mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)'";
    for (name, body, fails) in [
        ("empty", "exit 0", true),
        ("cut", "echo 'CREATE TABLE `t` (id int);'; exit 0", true),
        ("noisy", "echo 'mysqldump: Error: SELECT command denied' >&2; echo '-- Dump completed on 2026-12-05 19:00:00'; exit 0", false),
    ] {
        let dir = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique(name));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("mysqldump");
        std::fs::write(&stub, format!("#!/bin/sh\nif [ \"$1\" = --version ]; then {version}; exit 0; fi\n{body}\n")).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = temp_home(None, None);
        let mut s = common::session_adjusted(|o| {
            o.allowed_targets = Some(vec![("127.0.0.1".into(), server.port)]);
            o.allowed_dirs = Some(vec![home.home.clone()]);
        });
        s.set_tool_dirs(vec![dir]);
        let id = save(&mut s, config(server, SslMode::Prefer, None), Some(pw()));
        open(&mut s, json!({ "id": id }));
        let path = home.home.join("x.sql");
        let r = s.run_blocking("database.export", json!({ "path": path }), T);
        if fails {
            let e = r.unwrap_err();
            assert_eq!((e.code(), &e.data()["exit"]), ("toolFailed", &json!(0)), "{name}: {e} {}", e.data());
            // Each check says its own words: an empty file is not taken for a cut one.
            let said = if name == "empty" { "wrote nothing" } else { "does not end as a complete dump does" };
            assert!(e.data()["firstLine"].as_str().is_some_and(|l| l.contains(said)), "{name}: {}", e.data());
            assert!(!path.exists(), "{name}");
        } else {
            r.unwrap_or_else(|e| panic!("{name}: {e} {}", e.data()));
            assert!(path.exists(), "{name}");
        }
    }
}

/// The MySQL-family tools dump tables of one database: a picked table of another is refused at
/// once, not silently looked for in the exported one.
#[test]
fn a_picked_table_of_another_database_is_refused() {
    let db = require_testdb!();
    let server = db.server("mysql80").unwrap();
    let mut s = direct(server, SslMode::Prefer, None);
    let path = out_dir(&s).join("x.sql");
    let e = s.execute("database.export", json!({ "path": path, "tables": [{ "schema": "mysql", "table": "user" }] })).unwrap_err();
    assert_eq!(e.code(), "badParams", "{e}");
    assert!(!s.busy() && !path.exists());
}

/// A file made by the `sqlite3` shell from `sql`, in the session-free folder `target/sqlite-db`.
fn sqlite_file(sqlite3: &Path, name: &str, sql: &str) -> PathBuf {
    let dir = dbee_testkit::repo_root().join("target").join("sqlite-db");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(dbee_testkit::unique(name) + ".sqlite");
    assert!(std::process::Command::new(sqlite3).arg(&file).arg(sql).status().unwrap().success());
    file
}

/// The `sqlite3` shell's output of `command` on `db`.
fn sqlite_shell(sqlite3: &Path, db: &Path, command: &str) -> String {
    let out = std::process::Command::new(sqlite3).arg(db).arg(command).output().unwrap();
    assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A file or a folder at the destination is answered in the same words by the table, query and
/// database exports: one question for a file there, one error for a folder.
#[test]
fn a_part_error_reads_the_same_from_every_export() {
    let sqlite3 = require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let file = sqlite_file(&sqlite3, "parts", "CREATE TABLE t(a); INSERT INTO t VALUES (1);");
    let mut s = sqlite_session(&file);
    let _ = std::fs::remove_file(&file);
    s.run_blocking("tab.newQuery", json!({ "text": "SELECT a FROM t" }), T).unwrap();
    s.run_blocking("query.run", json!({}), T).unwrap();
    let out = out_dir(&s);
    let there = out.join("there.sql");
    std::fs::write(&there, "keep me\n").unwrap();
    let folder = out.join("folder.sql");
    std::fs::create_dir(&folder).unwrap();
    let answers = |s: &mut TestSession, path: &Path, force: bool| -> Vec<(String, String, Json)> {
        let calls = [
            ("table.export", json!({ "schema": "main", "table": "t", "path": path, "format": "sql", "force": force })),
            ("query.export", json!({ "path": path, "format": "sql", "force": force })),
            ("database.export", json!({ "path": path, "force": force })),
        ];
        calls
            .into_iter()
            .map(|(id, params)| {
                let e = s.execute(id, params).err().unwrap_or_else(|| panic!("{id}: no error"));
                (e.code().to_owned(), e.to_string(), e.data())
            })
            .collect()
    };
    for (path, force) in [(&there, false), (&folder, true)] {
        let all = answers(&mut s, path, force);
        assert!(all.iter().all(|a| *a == all[0]), "{}: {all:#?}", path.display());
    }
    assert_eq!(std::fs::read_to_string(&there).unwrap(), "keep me\n");
    assert!(folder.is_dir());
}

/// A stub `mariadb-dump` 13.0.2 in a folder of its own: `--version` answers its version line,
/// `--help` prints `help`, and asked for anything else it writes a dump with the tool's last line.
/// Every run's arguments go into `ran.log` there.
fn stub_mariadb_dump(help: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique("sslfp"));
    std::fs::create_dir_all(&dir).unwrap();
    let body = format!(
        "#!/bin/sh\necho \"$0 $*\" >> '{}'\n\
         if [ \"$1\" = --version ]; then echo 'mariadb-dump from 13.0.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)'; exit 0; fi\n\
         for a in \"$@\"; do case \"$a\" in --help) printf '%s\\n' '{help}'; exit 0;; esac; done\n\
         printf '%s\\n' '-- MariaDB dump 10.19  Distrib 13.0.2-MariaDB' 'CREATE TABLE t (a INT);' '-- Dump completed on 2026-12-08 10:00:00'\n",
        dir.join("ran.log").display()
    );
    let part = dir.join("mariadb-dump.part");
    std::fs::write(&part, body).unwrap();
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&part, dir.join("mariadb-dump")).unwrap();
    dir
}

/// MariaDB's dump tool is told the certificate dbee accepted (`--ssl-fp`) where the connection
/// checks one (verify-ca with the CA file), and is asked first, once, by its own help whether it
/// takes it: a tool whose help lacks it is refused before it runs (`toolTooOldForTls`, naming it
/// and no version); one whose help lists it runs with the fingerprint.
#[test]
fn a_mariadb_dump_is_asked_for_ssl_fp_by_its_help() {
    let db = require_testdb!();
    let _one = serial();
    let server = db.server("mariadbnew").unwrap();
    for takes in [false, true] {
        let help = if takes {
            "  --ssl-fp=name       Server certificate fingerprint (implies --ssl)."
        } else {
            "  --ssl-verify-server-cert\n                      Verify server certificate."
        };
        let tools = stub_mariadb_dump(help);
        let home = temp_home(None, None);
        let (dir, keys) = (home.home.clone(), db.ca_file.parent().unwrap().to_path_buf());
        let mut s = common::session_in_adjusted(home, |o| {
            o.allowed_targets = Some(vec![("127.0.0.1".into(), server.port)]);
            o.allowed_dirs = Some(vec![dir, keys]);
        });
        s.set_tool_dirs(vec![tools.clone()]);
        let id = save(&mut s, config(server, SslMode::VerifyCa, Some(db.ca_file.as_path())), Some(pw()));
        open(&mut s, json!({ "id": id }));
        let path = s.home.home.join("d.sql");
        let r = s.run_blocking("database.export", json!({ "path": path }), T);
        let log = std::fs::read_to_string(tools.join("ran.log")).unwrap_or_default();
        let helps = log.lines().filter(|l| l.ends_with(" --no-defaults --help")).count();
        let runs: Vec<&str> = log.lines().filter(|l| l.contains("--defaults-file=")).collect();
        assert_eq!(helps, 1, "takes {takes}: asked once: {log}");
        match r {
            Err(e) if !takes => {
                assert_eq!((e.code(), e.data()["why"]["code"].as_str()), ("toolRefused", Some("toolTooOldForTls")), "{e} {}", e.data());
                assert_eq!(e.to_string(), "This mariadb-dump cannot be told which certificate to accept: it has no --ssl-fp.");
                assert!(runs.is_empty() && !path.exists(), "{log}");
            }
            Ok(done) if takes => {
                assert_eq!(done["tool"]["tool"], "mariadb-dump", "{done}");
                assert!(runs.len() == 1 && runs[0].contains(" --ssl-fp="), "{log}");
                assert!(path.exists());
            }
            other => panic!("takes {takes}: {other:?}"),
        }
    }
}
