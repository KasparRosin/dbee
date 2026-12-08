//! `database.import` into a new MySQL or MariaDB database: files made by the real `mysqldump` and
//! `mariadb-dump` of a database the test makes (tables, a view, a trigger, routines, an event), run
//! by the family's own client (`mysql`, `mariadb`) that dbee starts; the client's own commands and
//! local files refused by its switches; a file that names a database of its own refused before
//! anything runs; a failure or a cancel leaving nothing behind. The only
//! databases made are `m4_my_<run>_<unique>` (each test's source and new databases, and the other
//! database a file aims at), each dropped at its test's end, also after a failed assertion.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{T, TestSession, config_for, open, pw, save, session, session_in};
use dbee_config::{ConnectionConfig, SshAuth, SslMode};
use dbee_engine::{EngineError, Json, Outcome};
use dbee_testkit::{DropAtEnd, Kind, Server, require_testdb, require_tool};
use serde_json::json;

const PREFIX: &str = "m4_my";

fn servers() -> Vec<&'static Server> {
    common::db().servers_of(&[Kind::MySql, Kind::MariaDb]).collect()
}

fn server(name: &str) -> &'static Server {
    common::db().server(name).unwrap_or_else(|| panic!("no server {name}"))
}

/// A session connected to `server` directly.
fn on(server: &'static Server) -> TestSession {
    let mut s = session();
    let id = save(&mut s, config_for(&dbee_testkit::target(server)), Some(pw()));
    open(&mut s, json!({ "id": id }));
    s
}

/// The databases on `server`, in order.
fn databases(server: &Server) -> Vec<String> {
    dbee_testkit::mysql(server, "SHOW DATABASES").unwrap().lines().map(str::to_owned).collect()
}

/// This run's tag, `m4_my_<unique>`: every database name the file makes holds it.
fn run() -> &'static str {
    static RUN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RUN.get_or_init(|| dbee_testkit::unique(PREFIX))
}

/// The databases on `server` whose names hold this run's tag, in order: what the file's tests
/// compare before and after, so that another run's databases coming or going on the shared server
/// are not theirs to see.
fn ours(server: &Server) -> Vec<String> {
    databases(server).into_iter().filter(|d| d.contains(run())).collect()
}

/// The tests that make databases run one at a time, so that a test comparing a server's database
/// list before and after sees only its own.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A test's databases and its turn: the databases are dropped before the next test's turn starts
/// (fields drop in their order), so that test's list of databases never holds them.
struct Made {
    _drop: DropAtEnd<'static>,
    _one: std::sync::MutexGuard<'static, ()>,
}

/// `n` fresh database names on `server`, unique to this test, with a guard that drops exactly
/// them at the end, also after a failed assertion. Nothing is dropped by a name's prefix: tests of
/// other binaries may hold databases of the same prefix at the same time.
fn names(server: &'static Server, n: usize) -> (Vec<String>, Made) {
    let one = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let names: Vec<String> = (0..n).map(|_| dbee_testkit::unique(run())).collect();
    let guard = DropAtEnd::new(server, names.iter().map(|n| format!("DATABASE IF EXISTS `{n}`")));
    (names, Made { _drop: guard, _one: one })
}

/// A database with what a dump writes: tables (bytes that are not UTF-8 among the values), a
/// view, a trigger, a procedure, a function, an event; on MariaDB a sequence and rows it numbered.
fn make_source(server: &Server, name: &str) {
    let sequence = if server.kind == Kind::MariaDb {
        "CREATE SEQUENCE seq START WITH 100; CREATE TABLE numbered (id INT NOT NULL PRIMARY KEY, v TEXT); \
         INSERT INTO numbered VALUES (nextval(seq), 'a'), (nextval(seq), 'b');"
    } else {
        ""
    };
    let sql = format!(
        "CREATE DATABASE `{name}` CHARACTER SET utf8mb4; USE `{name}`; \
         CREATE TABLE items (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40), note TEXT, bin VARBINARY(16), d DECIMAL(10,2), up VARCHAR(40)) ENGINE=InnoDB; \
         CREATE TABLE logs (id INT PRIMARY KEY, msg TEXT) ENGINE=MyISAM; \
         {sequence} \
         \nDELIMITER //\n\
         CREATE TRIGGER items_bi BEFORE INSERT ON items FOR EACH ROW BEGIN SET NEW.up = UPPER(NEW.name); END // \n\
         CREATE PROCEDURE count_of(IN t VARCHAR(64)) BEGIN SET @s = CONCAT('SELECT count(*) FROM ', t); PREPARE q FROM @s; EXECUTE q; DEALLOCATE PREPARE q; END // \n\
         CREATE FUNCTION plus_one(x INT) RETURNS INT DETERMINISTIC RETURN x + 1 // \n\
         CREATE EVENT tidy ON SCHEDULE EVERY 1 DAY STARTS '2037-01-01 00:00:00' DO DELETE FROM logs WHERE id < 0 // \n\
         \nDELIMITER ;\n\
         INSERT INTO items (name, note, bin, d) VALUES ('a''b', 'back\\\\slash \"q\" ;', UNHEX('00DEADBEEF5C27FF'), -12.5), (NULL, NULL, NULL, NULL); \
         INSERT INTO logs VALUES (1, 'one'), (2, 'two'); \
         CREATE VIEW item_names AS SELECT i.id, i.name, i.up FROM items i;"
    );
    dbee_testkit::mysql(server, &sql).unwrap();
}

/// What the import must carry over, read from database `db`: every row, the routines, the
/// triggers, the views and the events.
fn contents(server: &Server, db: &str) -> Vec<String> {
    let mut sql = vec![
        format!("SELECT id, name, note, HEX(bin), d, up FROM `{db}`.items ORDER BY id"),
        format!("SELECT * FROM `{db}`.logs ORDER BY id"),
        format!("SELECT * FROM `{db}`.item_names ORDER BY id"),
        format!("SELECT routine_type, routine_name FROM information_schema.routines WHERE routine_schema = '{db}' ORDER BY 2"),
        format!("SELECT trigger_name, action_timing, event_manipulation FROM information_schema.triggers WHERE trigger_schema = '{db}' ORDER BY 1"),
        format!("SELECT table_name FROM information_schema.views WHERE table_schema = '{db}' ORDER BY 1"),
        format!("SELECT event_name FROM information_schema.events WHERE event_schema = '{db}' ORDER BY 1"),
        format!("SELECT `{db}`.plus_one(41)"),
    ];
    if server.kind == Kind::MariaDb {
        sql.push(format!("SELECT * FROM `{db}`.numbered ORDER BY id"));
        sql.push(format!("SELECT table_name FROM information_schema.tables WHERE table_schema = '{db}' AND table_type = 'SEQUENCE'"));
    }
    // A query of a routine the file did not carry fails: said as such, the same in both.
    sql.iter().map(|q| dbee_testkit::mysql(server, q).unwrap_or_else(|_| "fails".into())).collect()
}

/// The client of `server`'s family, as a result's `tool` names it.
fn client_of(server: &Server) -> &'static str {
    if server.kind == Kind::MariaDb { "mariadb" } else { "mysql" }
}

/// The dump tool of `server`'s own family.
fn own_tool(server: &Server) -> (PathBuf, &'static str) {
    if server.kind == Kind::MariaDb {
        (require_tool_path("mariadb-dump", "mariadb-dump 13"), "--skip-ssl")
    } else {
        (require_tool_path("mysqldump", "mysqldump 26.10"), "--ssl-mode=DISABLED")
    }
}

fn require_tool_path(name: &str, what: &str) -> PathBuf {
    match dbee_testkit::on_path(name) {
        Some(p) => p,
        None => panic!("{}", dbee_testkit::no_tool(what)),
    }
}

/// `tool`'s dump of `db` on `server` into `path`, with `options`.
fn dump(tool: &Path, tls: &str, server: &Server, db: &str, options: &[&str], path: &Path) {
    let out = dbee_testkit::dump_command(tool, server).unwrap().arg(tls).args(options).arg(db).output().unwrap();
    assert!(out.status.success(), "{}: {}", tool.display(), String::from_utf8_lossy(&out.stderr));
    std::fs::write(path, &out.stdout).unwrap();
}

/// `path` gzipped beside it (`<path>.gz`), by the system's `gzip`.
fn gzip(path: &Path) -> PathBuf {
    let out = std::process::Command::new("gzip").arg("-kf").arg(path).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    PathBuf::from(format!("{}.gz", path.display()))
}

fn file(s: &TestSession, name: &str) -> PathBuf {
    let dir = s.home.home.join("dumps");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn import(s: &mut TestSession, path: &Path, name: &str) -> Result<Json, EngineError> {
    s.run_blocking("database.import", json!({ "path": path, "name": name }), T)
}

fn imported(s: &mut TestSession, path: &Path, name: &str) -> Json {
    import(s, path, name).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", path.display(), e.code(), e.data()))
}

/// The head and the last line a mysqldump file has, around `body`.
fn mysqldump_file(body: &str) -> String {
    format!(
        "-- MySQL dump 10.13  Distrib 8.0.46, for Linux (x86_64)\n--\n-- Host: 127.0.0.1    Database: shop\n-- ------------------------------------------------------\n-- Server version\t8.0.46\n\n\
         /*!40101 SET NAMES utf8mb4 */;\n{body}\n-- Dump completed on 2026-12-06 06:00:00\n"
    )
}

/// A dump of the source on every MySQL-family server by its own family's tool, with routines,
/// events and triggers, into a new database on the same server, run by the family's client: every
/// row, routine, trigger, view and event is there, the same as in the source; the same file
/// gzipped too. The answer names the client and counts no statements or rows.
#[test]
fn new_database_on_each_mysql_family_server() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 3);
        let (source, new, packed) = (&n[0], &n[1], &n[2]);
        make_source(server, source);
        let (tool, tls) = own_tool(server);
        let path = file(&s, "whole.sql");
        dump(&tool, tls, server, source, &["--routines", "--events", "--triggers"], &path);
        let before = ours(server);
        let done = imported(&mut s, &path, new);
        assert_eq!(done["database"], json!(new));
        assert_eq!(done["tool"]["tool"], json!(client_of(server)), "{}: {done}", server.name);
        assert!(done.get("statements").is_none() && done.get("rows").is_none(), "{}: {done}", server.name);
        assert_eq!(done["warnings"], json!([]), "{}", server.name);
        assert_eq!(done["tlsNote"], Json::Null, "{}", server.name);
        assert_eq!(contents(server, new), contents(server, source), "{}", server.name);
        imported(&mut s, &gzip(&path), packed);
        assert_eq!(contents(server, packed), contents(server, source), "{}: the gzipped file", server.name);
        let mut after = ours(server);
        after.retain(|d| d != new && d != packed);
        assert_eq!(after, before, "{}: nothing but the new databases was made", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// Every option set of each tool of the machine, from every server it can dump, into a new
/// database on that server: each loads, but for a file of the other family's tool that the server
/// cannot read, which fails in the client's words and leaves nothing. (`--databases` is not among
/// them: its file names its own database and is refused, as
/// `a_dump_made_with_databases_is_refused_and_the_live_database_keeps_its_row` shows.)
#[test]
fn default_files_of_every_tool_load() {
    require_testdb!();
    let tools = [
        (require_tool!(dbee_testkit::on_path("mysqldump"), "mysqldump 26.10"), "--ssl-mode=DISABLED"),
        (require_tool!(dbee_testkit::on_path("mariadb-dump"), "mariadb-dump 13"), "--skip-ssl"),
    ];
    let options: [&[&str]; 3] = [&[], &["--single-transaction", "--routines", "--events"], &["--skip-extended-insert", "--hex-blob"]];
    let mut loaded = 0;
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1 + tools.len() * options.len());
        make_source(server, &n[0]);
        let mut k = 1;
        for (tool, tls) in &tools {
            for o in options {
                let new = &n[k];
                k += 1;
                let path = file(&s, &format!("f{k}.sql"));
                let out = dbee_testkit::dump_command(tool, server).unwrap().arg(tls).args(o).arg(&n[0]).output().unwrap();
                if !out.status.success() {
                    eprintln!("{} {o:?} cannot dump {}", tool.display(), server.name);
                    continue;
                }
                std::fs::write(&path, &out.stdout).unwrap();
                let own = tool.ends_with(if server.kind == Kind::MariaDb { "mariadb-dump" } else { "mysqldump" });
                match import(&mut s, &path, new) {
                    Ok(_) => {
                        assert_eq!(contents(server, new)[..3], contents(server, &n[0])[..3], "{} {o:?} on {}", tool.display(), server.name);
                        loaded += 1;
                    }
                    Err(e) if e.code() == "toolFailed" && !own => {
                        eprintln!("CROSS {} {o:?} into {}: {e}", tool.display(), server.name);
                        assert!(e.data()["firstLine"].as_str().is_some_and(|l| l.starts_with("ERROR ")), "{e} {}", e.data());
                        assert!(!databases(server).contains(new));
                    }
                    Err(e) => panic!("{} {o:?} on {}: {e} [{}] {}", tool.display(), server.name, e.code(), e.data()),
                }
            }
        }
    }
    assert!(loaded >= 20, "{loaded} files loaded");
}

/// A routine dump saved with CR LF line ends (as an editor on Windows saves it) loads the same as
/// the file the tool wrote, `DELIMITER ;;` lines and all, on each family's server.
#[test]
fn a_dump_with_crlf_line_ends_loads() {
    require_testdb!();
    for name in ["mysql80", "mysqlnew", "mariadbnew"] {
        let server = server(name);
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        make_source(server, &n[0]);
        let (tool, tls) = own_tool(server);
        let path = file(&s, "crlf.sql");
        dump(&tool, tls, server, &n[0], &["--routines", "--events", "--triggers"], &path);
        let text = std::fs::read(&path).unwrap();
        assert!(text.windows(10).any(|w| w == b"DELIMITER "), "{name}: the dump has routines");
        let mut crlf = Vec::with_capacity(text.len() + text.len() / 16);
        for b in text {
            if b == b'\n' {
                crlf.push(b'\r');
            }
            crlf.push(b);
        }
        std::fs::write(&path, crlf).unwrap();
        let done = imported(&mut s, &path, &n[1]);
        assert_eq!(done["database"], json!(n[1]), "{name}");
        assert_eq!(contents(server, &n[1]), contents(server, &n[0]), "{name}");
    }
}

/// The same import through the test sshd: in the connection's own TLS mode, and in verify-full
/// with the CA file, where MySQL's client checks the chain but not the name (it reaches
/// `127.0.0.1`) and MariaDB's accepts only the certificate dbee checked; the answer says which
/// (`tlsNote`).
#[test]
fn through_the_sshd() {
    let db = require_testdb!();
    for name in ["mysql80", "mariadbnew"] {
        let server = server(name);
        let pinned = if server.kind == Kind::MariaDb { "certificatePinned" } else { "nameUnchecked" };
        for (mode, note) in [(None, Json::Null), (Some(SslMode::VerifyFull), json!(pinned))] {
            let mut s = session_in(dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line)));
            let config = common::via_ssh_to(server, &config_for(&dbee_testkit::target(server)), SshAuth::Key { path: None });
            let config = match mode {
                Some(ssl_mode) => ConnectionConfig { ssl_mode, ca_file: Some(db.ca_file.clone()), ..config },
                None => config,
            };
            open(&mut s, json!({ "config": config, "password": pw() }));
            assert_eq!(s.inspect()["connection"]["ssh"], true);
            let (n, _made) = names(server, 2);
            make_source(server, &n[0]);
            let (tool, tls) = own_tool(server);
            let path = file(&s, "ssh.sql");
            dump(&tool, tls, server, &n[0], &["--routines", "--triggers"], &path);
            let done = imported(&mut s, &path, &n[1]);
            assert_eq!(done["tlsNote"]["code"], note, "{name} {mode:?}: {done}");
            assert_eq!(contents(server, &n[1])[..5], contents(server, &n[0])[..5], "{name} {mode:?}");
        }
    }
}

/// The sessions the server lists for database `db`.
fn sessions_on(server: &Server, db: &str) -> String {
    dbee_testkit::mysql(server, &format!("SELECT id FROM information_schema.processlist WHERE db = '{db}'")).unwrap()
}

/// A file whose trigger makes an insert wait: a cancel during the wait ends the client, ends its
/// session on the server, and the new database is dropped.
#[test]
fn cancel_ends_the_client_and_drops_the_database() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let path = file(&s, "slow.sql");
        let body = "CREATE TABLE t (a INT);\nDELIMITER ;;\nCREATE TRIGGER slow BEFORE INSERT ON t FOR EACH ROW SET NEW.a = NEW.a + SLEEP(60) ;;\nDELIMITER ;\nINSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2);\n";
        std::fs::write(&path, mysqldump_file(body)).unwrap();
        let job = match s.execute("database.import", json!({ "path": path, "name": new })) {
            Ok(Outcome::Started(job)) => job,
            other => panic!("not started: {other:?}"),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let inserting = format!("SELECT count(*) FROM information_schema.processlist WHERE db = '{new}' AND info LIKE 'INSERT%'");
        while dbee_testkit::mysql(server, &inserting).unwrap().trim() != "1" {
            assert!(s.inspect()["transfers"] != json!([]), "{}: the load ended: {}", server.name, s.inspect()["lastTransfer"]);
            assert!(Instant::now() < deadline, "{}: the load never reached the insert", server.name);
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
        let e = s.wait(job, T).unwrap_err();
        assert_eq!(e.code(), "cancelled", "{}: {e} {}", server.name, e.data());
        assert!(started.elapsed() < Duration::from_secs(30), "{}: the cancel waited for the sleep", server.name);
        assert!(!databases(server).contains(new), "{}: the new database was dropped", server.name);
        assert_eq!(sessions_on(server, new), "", "{}: no session is left on it", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// A cancel while the job reads its file, before anything else, ends the import, and no database
/// is made. The file is `/dev/zero`, which has no end: an import that reads its file to the end
/// before it looks at the cancel never answers, and the wait for it runs out.
#[test]
fn a_cancel_while_the_file_is_read_ends_the_import() {
    require_testdb!();
    let server = server("mysqlnew");
    let mut s = on(server);
    let (n, _made) = names(server, 1);
    let new = &n[0];
    let job = match s.execute("database.import", json!({ "path": "/dev/zero", "name": new })) {
        Ok(Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
    assert!(!databases(server).contains(new), "no database was made");
    assert_eq!(s.inspect()["transfers"], json!([]));
}

/// A file from the newest MariaDB into MariaDB 10.11.
#[test]
fn mariadb13_dump_into_mariadb1011() {
    require_testdb!();
    let (from, into) = (server("mariadbnew"), server("mariadb1011"));
    let (n, _made) = names(from, 1);
    let m = [dbee_testkit::unique(run())];
    let _drop2 = DropAtEnd::new(into, [format!("DATABASE IF EXISTS `{}`", m[0])]);
    make_source(from, &n[0]);
    let mut s = on(into);
    let path = file(&s, "mariadb13.sql");
    dump(&require_tool_path("mariadb-dump", "mariadb-dump 13"), "--skip-ssl", from, &n[0], &["--routines", "--events", "--triggers"], &path);
    match import(&mut s, &path, &m[0]) {
        Ok(_) => assert_eq!(contents(into, &m[0]), contents(from, &n[0])),
        Err(e) => {
            // A version that cannot read the newer file fails naming both.
            assert_eq!(e.code(), "toolFailed", "{e} {}", e.data());
            assert!(e.to_string().contains("MariaDB"), "{e}");
            assert!(!databases(into).contains(&m[0]));
        }
    }
}

/// `mariadb-dump`'s file of a table with rows whose column default reads a sequence: the default
/// names the source database (`nextval(`<source>`.`seq`)`) and the rows are written between `LOCK
/// TABLES` of that table alone, so MariaDB's client stops at the first row with the server's error
/// 1100 (the sequence was not locked). The import fails in the client's words and the new
/// database is gone.
#[test]
fn a_mariadb_dump_of_rows_whose_default_reads_a_sequence_fails_in_the_client_s_words() {
    require_testdb!();
    for server in common::db().servers_of(&[Kind::MariaDb]) {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (source, new) = (&n[0], &n[1]);
        dbee_testkit::mysql(
            server,
            &format!(
                "CREATE DATABASE `{source}`; USE `{source}`; CREATE SEQUENCE seq; \
                 CREATE TABLE numbered (id INT NOT NULL DEFAULT nextval(seq) PRIMARY KEY, v TEXT); INSERT INTO numbered (v) VALUES ('a');"
            ),
        )
        .unwrap();
        let (tool, tls) = own_tool(server);
        let path = file(&s, "sequence.sql");
        dump(&tool, tls, server, source, &[], &path);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains(&format!("nextval(`{source}`.`seq`)")), "{}: the dump names the source's sequence", server.name);
        let before = ours(server);
        let e = import(&mut s, &path, new).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{}: {e} {}", server.name, e.data());
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.starts_with("ERROR 1100 ") && first.contains("Table 'seq' was not locked with LOCK TABLES"), "{}: {first}", server.name);
        assert!(e.to_string().starts_with(&first), "{}: the message is the client's line: {e}", server.name);
        assert_eq!(ours(server), before, "{}: the new database is gone", server.name);
    }
}

/// A file from MySQL 8.0 (its default collation is unknown to 5.7) into MySQL 5.7: the server's
/// refusal in the client's words, with the two versions named; nothing is left.
#[test]
fn mysql80_dump_into_mysql57_fails_unchanged_naming_versions() {
    require_testdb!();
    let (from, into) = (server("mysql80"), server("mysql57"));
    let (n, _made) = names(from, 1);
    let m = dbee_testkit::unique(run());
    let _drop2 = DropAtEnd::new(into, [format!("DATABASE IF EXISTS `{m}`")]);
    make_source(from, &n[0]);
    let mut s = on(into);
    let path = file(&s, "mysql80.sql");
    dump(&require_tool_path("mysqldump", "mysqldump 26.10"), "--ssl-mode=DISABLED", from, &n[0], &[], &path);
    let before = ours(into);
    let e = import(&mut s, &path, &m).unwrap_err();
    assert_eq!(e.code(), "toolFailed", "{e} {}", e.data());
    let message = e.to_string();
    assert!(message.contains(&from.version) && message.contains(&into.version), "{message}");
    assert!(e.data()["firstLine"].as_str().is_some_and(|m| m.contains("utf8mb4_0900_ai_ci")), "the server's words unchanged: {}", e.data());
    assert!(e.data()["versions"]["file"].as_str().is_some_and(|v| v.contains(&from.version)), "{}", e.data());
    assert_eq!(ours(into), before);
}

/// Routine, trigger and event bodies as people write them, with unquoted names that are also
/// words of statements (`password`, `reset`, `master`, `global`, `flush`): a real dump of such a
/// database imports on every MySQL-family server, and the routines work in the copy.
#[test]
fn bodies_with_unquoted_names_like_reset_and_password_import() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (source, new) = (&n[0], &n[1]);
        let sql = format!(
            "CREATE DATABASE `{source}` CHARACTER SET utf8mb4; USE `{source}`; \
             CREATE TABLE users (id INT PRIMARY KEY, password VARCHAR(40), reset INT, master INT, global INT, flush INT); \
             INSERT INTO users VALUES (1, 'old', 0, 0, 0, 0); \
             \nDELIMITER //\n\
             CREATE PROCEDURE set_password(IN who INT, IN pw VARCHAR(40)) BEGIN \
               DECLARE reset INT DEFAULT 1; \
               UPDATE users SET password = pw, reset = reset + 1, master = 1, global = 2 WHERE id = who; \
               IF reset > 0 THEN UPDATE users SET flush = 4 WHERE id = who; END IF; \
             END // \n\
             CREATE FUNCTION password_of(who INT) RETURNS VARCHAR(40) READS SQL DATA RETURN (SELECT password FROM users WHERE id = who) // \n\
             CREATE TRIGGER users_bu BEFORE UPDATE ON users FOR EACH ROW BEGIN SET NEW.reset = NEW.reset + 10; END // \n\
             \nDELIMITER ;\n"
        );
        dbee_testkit::mysql(server, &sql).unwrap();
        let (tool, tls) = own_tool(server);
        let path = file(&s, "names.sql");
        dump(&tool, tls, server, source, &["--routines", "--triggers"], &path);
        let done = imported(&mut s, &path, new);
        assert_eq!(done["database"], json!(new), "{}", server.name);
        let call = |db: &str| {
            dbee_testkit::mysql(
                server,
                &format!("CALL `{db}`.set_password(1, 'new'); SELECT `{db}`.password_of(1), reset, master, global, flush FROM `{db}`.users"),
            )
            .unwrap()
        };
        assert_eq!(call(new), call(source), "{}", server.name);
        assert!(call(new).starts_with("new"), "{}", server.name);
    }
}

/// The ids of the server's sessions, but this query's own.
fn session_ids(server: &Server) -> Vec<String> {
    let all = dbee_testkit::mysql(server, "SELECT id FROM information_schema.processlist WHERE id <> CONNECTION_ID()").unwrap();
    all.lines().map(str::to_owned).collect()
}

/// The connection that made the new database is ended by the server while the client runs the
/// file, and a later statement of the file fails: the import fails in the client's words for that
/// statement, and the new database is still dropped (through a connection opened again for it).
#[test]
fn control_connection_killed_during_the_load_leaves_nothing() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let path = file(&s, "killed.sql");
        let body = "CREATE TABLE t (a INT);\nDELIMITER ;;\nCREATE TRIGGER slow BEFORE INSERT ON t FOR EACH ROW SET NEW.a = NEW.a + SLEEP(3) ;;\nDELIMITER ;\nINSERT INTO t VALUES (1);\nINSERT INTO missing VALUES (2);\n";
        std::fs::write(&path, mysqldump_file(body)).unwrap();
        let before = session_ids(server);
        let job = match s.execute("database.import", json!({ "path": path, "name": new })) {
            Ok(Outcome::Started(job)) => job,
            other => panic!("not started: {other:?}"),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let inserting = format!("SELECT id FROM information_schema.processlist WHERE db = '{new}' AND info LIKE 'INSERT%'");
        let load = loop {
            let id = dbee_testkit::mysql(server, &inserting).unwrap();
            if !id.trim().is_empty() {
                break id.trim().to_owned();
            }
            assert!(Instant::now() < deadline, "{}: the load never reached the insert", server.name);
            std::thread::sleep(Duration::from_millis(50));
        };
        let control: Vec<String> = session_ids(server).into_iter().filter(|id| !before.contains(id) && *id != load).collect();
        assert!(!control.is_empty(), "{}: the control connection is listed", server.name);
        for id in &control {
            // A session of another test may have ended since it was listed: the server answers
            // 1094 (unknown thread id), and there is nothing left to kill.
            if let Err(e) = dbee_testkit::mysql(server, &format!("KILL {id}")) {
                assert!(e.to_string().contains("1094"), "{}: KILL {id}: {e}", server.name);
            }
        }
        let e = s.wait(job, T).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{}: {e} {}", server.name, e.data());
        assert!(e.to_string().contains("missing"), "{}: the user reads the failing statement's words: {e}", server.name);
        assert!(!databases(server).contains(new), "{}: the new database was dropped", server.name);
        assert_eq!(sessions_on(server, new), "", "{}: no session is left on it", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// A new database's name that is already a database of the server: `CREATE DATABASE` fails, the
/// import fails with the server's words, and that database is left as it was.
#[test]
fn an_existing_database_name_is_left_as_it_was() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let there = &n[0];
        dbee_testkit::mysql(
            server,
            &format!("CREATE DATABASE `{there}`; CREATE TABLE `{there}`.keep (a INT); INSERT INTO `{there}`.keep VALUES (42);"),
        )
        .unwrap();
        let path = file(&s, "exists.sql");
        std::fs::write(&path, mysqldump_file("CREATE TABLE t (a INT);\nINSERT INTO t VALUES (1);\n")).unwrap();
        let e = import(&mut s, &path, there).unwrap_err();
        assert_eq!((e.code(), e.data()["serverCode"].as_str()), ("server", Some("1007")), "{}: {e} {}", server.name, e.data());
        assert_eq!(dbee_testkit::mysql(server, &format!("SELECT a FROM `{there}`.keep")).unwrap(), "42\n", "{}", server.name);
        assert_eq!(dbee_testkit::mysql(server, &format!("SHOW TABLES FROM `{there}`")).unwrap(), "keep\n", "{}", server.name);
    }
}

/// `name` padded with `pad` to `chars` characters.
fn padded(name: &str, pad: char, chars: usize) -> String {
    let mut out = name.to_owned();
    while out.chars().count() < chars {
        out.push(pad);
    }
    out
}

/// MySQL and MariaDB take a database name of up to 64 characters, counted as characters: 63, 64,
/// and 64 with two-byte letters among them (94 bytes) make the database; 65 is refused before
/// anything runs.
#[test]
fn a_new_database_name_of_up_to_64_characters_is_taken() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 3);
        let wide = padded(&padded(&n[2], 'ä', n[2].chars().count() + 30), 'x', 64);
        let taken = [padded(&n[0], 'x', 63), padded(&n[1], 'x', 64), wide];
        let _drop = DropAtEnd::new(server, taken.iter().map(|n| format!("DATABASE IF EXISTS `{n}`")));
        let path = file(&s, "named.sql");
        std::fs::write(&path, mysqldump_file("CREATE TABLE t (a INT);\nINSERT INTO t VALUES (1);\n")).unwrap();
        for name in &taken {
            imported(&mut s, &path, name);
            assert_eq!(dbee_testkit::mysql(server, &format!("SELECT a FROM `{name}`.t")).unwrap(), "1\n", "{}: {name}", server.name);
        }
        let over = padded(&n[0], 'x', 65);
        let before = ours(server);
        let e = import(&mut s, &path, &over).unwrap_err();
        assert!(e.to_string().contains("can't be longer than 64 characters; this one is 65"), "{}: {e}", server.name);
        assert_eq!(ours(server), before, "{}", server.name);
    }
}

/// A failed import whose new database cannot be dropped after the failure (the account may make
/// it but not drop it) names that database in the answer (`leftDatabase`) and does not say that
/// nothing was imported: the database stays, with what loaded before the failure.
#[test]
fn a_new_database_that_cannot_be_dropped_is_named() {
    require_testdb!();
    for server in servers() {
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let (user, _user) = no_drop(server, new);
        let mut s = session();
        let config = ConnectionConfig { user, database: String::new(), ..config_for(&dbee_testkit::target(server)) };
        let id = save(&mut s, config, Some(pw()));
        open(&mut s, json!({ "id": id }));
        let path = file(&s, "nodrop.sql");
        std::fs::write(&path, mysqldump_file("CREATE TABLE t (a INT);\nINSERT INTO t VALUES (1);\nSHUTDOWN;\n")).unwrap();
        let e = import(&mut s, &path, new).unwrap_err();
        assert_eq!(e.data()["leftDatabase"], json!(new), "{}: {e} {}", server.name, e.data());
        assert!(e.to_string().contains(new.as_str()) && !e.to_string().contains("nothing was imported"), "{}: {e}", server.name);
        assert!(databases(server).contains(new), "{}: the database stays", server.name);
    }
}

/// A new account of `server` that may make database `new` and do anything in it but drop it: its
/// name, and a guard that drops the account at the end.
fn no_drop(server: &'static Server, new: &str) -> (String, DropAtEnd<'static>) {
    let user = dbee_testkit::unique("m4_my_nodrop");
    let guard = DropAtEnd::new(server, [format!("USER IF EXISTS '{user}'@'%'")]);
    let grants = format!("GRANT ALL ON `{new}`.* TO '{user}'@'%'; REVOKE DROP ON `{new}`.* FROM '{user}'@'%'");
    dbee_testkit::mysql(server, &format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{}'; {grants}", pw())).unwrap();
    (user, guard)
}

/// A cancelled import whose new database cannot be dropped afterwards (the account may make it but
/// not drop it) answers `cancelled`, names the database (`leftDatabase`) and does not say that
/// nothing was written or changed: the database stays.
#[test]
fn a_cancelled_import_whose_database_cannot_be_dropped_names_it() {
    require_testdb!();
    let server = server("mysqlnew");
    let (n, _made) = names(server, 1);
    let new = &n[0];
    let (user, _user) = no_drop(server, new);
    let mut s = session();
    let config = ConnectionConfig { user, database: String::new(), ..config_for(&dbee_testkit::target(server)) };
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    let path = file(&s, "slow.sql");
    std::fs::write(
        &path,
        mysqldump_file(
            "CREATE TABLE t (a INT);
INSERT INTO t VALUES (1);
DO SLEEP(60);
",
        ),
    )
    .unwrap();
    let job = match s.execute("database.import", json!({ "path": path, "name": new })) {
        Ok(Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let sleeping = format!("SELECT count(*) FROM information_schema.processlist WHERE db = '{new}' AND info LIKE 'DO SLEEP%'");
    while dbee_testkit::mysql(server, &sleeping).unwrap().trim() != "1" {
        assert!(s.inspect()["transfers"] != json!([]), "the load ended: {}", s.inspect()["lastTransfer"]);
        assert!(Instant::now() < deadline, "the load never reached the sleep");
        std::thread::sleep(Duration::from_millis(50));
    }
    s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!((e.code(), &e.data()["leftDatabase"]), ("cancelled", &json!(new)), "{e} {}", e.data());
    assert!(e.to_string().contains(&format!("The new database {new} ")) && !e.to_string().contains("nothing was"), "{e}");
    assert!(databases(server).contains(new), "the database stays");
}

/// An import that fails after its new database was made with an error of dbee's own, not the
/// server's or the client's (the client cannot be started: it removed itself when the search asked
/// for its help), and whose database cannot be dropped afterwards names that database
/// (`leftDatabase`) in the same words.
#[test]
fn a_failure_of_dbee_s_own_whose_database_cannot_be_dropped_names_it() {
    require_testdb!();
    let server = server("mariadbnew");
    let (n, _made) = names(server, 1);
    let new = &n[0];
    let (user, _user) = no_drop(server, new);
    let tools = stub_client(server, "  --sandbox           Disallow commands");
    stub_edited(&tools.join("mariadb"), "; exit 0;;", "; rm -f \"$0\"; exit 0;;");
    let (mut s, path) = with_stub_client_as(server, tools, SslMode::Disable, Some(user.as_str()));
    let e = import(&mut s, &path, new).unwrap_err();
    assert_eq!((e.code(), &e.data()["leftDatabase"]), ("badParams", &json!(new)), "{e} {}", e.data());
    assert!(e.to_string().contains(&format!("The new database {new} ")), "{e}");
    assert!(databases(server).contains(new), "the database stays");
}

/// A session of a new account of `server` that may do anything in database `new` and nothing
/// else, with a guard that drops the account at the end.
fn limited(server: &'static Server, new: &str) -> (TestSession, DropAtEnd<'static>) {
    let user = dbee_testkit::unique("m4_my_limited");
    let guard = DropAtEnd::new(server, [format!("USER IF EXISTS '{user}'@'%'")]);
    dbee_testkit::mysql(server, &format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{}'; GRANT ALL ON `{new}`.* TO '{user}'@'%'", pw())).unwrap();
    let mut s = session();
    let config = ConnectionConfig { user, database: String::new(), ..config_for(&dbee_testkit::target(server)) };
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    (s, guard)
}

/// An account that may not set another account as a definer imports a dump whose trigger names
/// one (`DEFINER=`, as mysqldump always writes): the client stops at the server's error 1227. Where
/// the server names the right to set a definer (`SET_USER_ID`, `SET_ANY_DEFINER`, `SET USER`), the
/// refusal is known (`definerNotAllowed`) and said with what to do; MySQL 5.7 names `SUPER` alone,
/// as it does for a setting, and the words name both causes. The new database is gone.
#[test]
fn a_definer_the_account_may_not_set_fails_in_the_server_s_words() {
    require_testdb!();
    for server in servers() {
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let (mut s, _user) = limited(server, new);
        let path = file(&s, "definer.sql");
        let body = "CREATE TABLE t (a INT);\nDELIMITER ;;\n/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = NEW.a + 1 */;;\nDELIMITER ;\n";
        std::fs::write(&path, mysqldump_file(body)).unwrap();
        let before = ours(server);
        let e = import(&mut s, &path, new).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{}: {e} {}", server.name, e.data());
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.starts_with("ERROR 1227 "), "{}: {}", server.name, e.data());
        let message = e.to_string();
        assert!(message.starts_with(&first) && message.contains("DEFINER="), "{}: {message}", server.name);
        if server.name == "mysql57" {
            assert_eq!(e.data()["known"], Json::Null, "{}: {message} {}", server.name, e.data());
            assert!(message.contains("server setting"), "{}: both causes: {message}", server.name);
        } else {
            assert_eq!(e.data()["known"], "definerNotAllowed", "{}: {message} {}", server.name, e.data());
            assert!(!message.contains("server setting"), "{}: {message}", server.name);
        }
        assert_eq!(ours(server), before, "{}: the new database is gone", server.name);
    }
}

/// The same account imports a file of a server with GTIDs, which turns the binary log off for its
/// session as mysqldump writes it (`SET @@SESSION.SQL_LOG_BIN= 0`): the server refuses that with
/// error 1227 as well, naming the rights of a setting, and it is not called a definer. The message
/// is the server's line, but on MySQL 5.7, which names `SUPER` alone for both, where the words
/// name both causes. The new database is gone.
#[test]
fn a_setting_the_account_may_not_change_is_not_called_a_definer() {
    require_testdb!();
    for server in servers() {
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let (mut s, _user) = limited(server, new);
        let path = file(&s, "setting.sql");
        let body = "SET @MYSQLDUMP_TEMP_LOG_BIN = @@SESSION.SQL_LOG_BIN;\nSET @@SESSION.SQL_LOG_BIN= 0;\nCREATE TABLE t (a INT);\n";
        std::fs::write(&path, mysqldump_file(body)).unwrap();
        let before = ours(server);
        let e = import(&mut s, &path, new).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{}: {e} {}", server.name, e.data());
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.starts_with("ERROR 1227 ") && first.contains("at line 9"), "{}: {}", server.name, e.data());
        assert_eq!(e.data()["known"], Json::Null, "{}: {e} {}", server.name, e.data());
        let message = e.to_string();
        assert!(message.starts_with(&first), "{}: {message}", server.name);
        if server.name == "mysql57" {
            assert!(message.contains("DEFINER=") && message.contains("server setting"), "{}: both causes: {message}", server.name);
        } else {
            assert!(!message.contains("DEFINER="), "{}: not a definer: {message}", server.name);
        }
        assert_eq!(ours(server), before, "{}: the new database is gone", server.name);
    }
}

/// SQL no known tool made (a phpMyAdmin-style file of `CREATE TABLE` and `INSERT`) is run as
/// written. Only the file's first 64 KiB are looked at for a database of its own: a `USE` past
/// them, and a statement that names another database's table in full, would run as written too.
#[test]
fn a_plain_sql_file_no_tool_made_runs_as_written() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let path = file(&s, "plain.sql");
        let text = "-- phpMyAdmin SQL Dump\n-- version 5.2.1\n\nSET SQL_MODE = \"NO_AUTO_VALUE_ON_ZERO\";\nSTART TRANSACTION;\n\n\
             CREATE TABLE `items` (\n  `id` int(11) NOT NULL,\n  `name` varchar(40) DEFAULT NULL\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;\n\n\
             INSERT INTO `items` (`id`, `name`) VALUES\n(1, 'a'),\n(2, 'b;c');\n\nALTER TABLE `items`\n  ADD PRIMARY KEY (`id`);\nCOMMIT;\n";
        std::fs::write(&path, text).unwrap();
        let done = imported(&mut s, &path, new);
        assert_eq!(done["database"], json!(new), "{}", server.name);
        assert_eq!(
            dbee_testkit::mysql(server, &format!("SELECT id, name FROM `{new}`.items ORDER BY id")).unwrap(),
            "1\ta\n2\tb;c\n",
            "{}",
            server.name
        );
        assert_eq!(dbee_testkit::mysql(server, &format!("SHOW TABLES FROM `{new}`")).unwrap(), "items\n", "{}", server.name);
    }
}

/// What to do with a file that names a database of its own, as the refusal says it.
const ONE_DATABASE: &str =
    "Make the dump of one database, without --databases or --all-databases, or remove the file's CREATE DATABASE and USE lines.";

/// `import`'s answer in words, for an assertion's message.
fn said(answer: &Result<Json, EngineError>) -> String {
    match answer {
        Ok(done) => format!("imported: {done}"),
        Err(e) => format!("[{}] {e} {}", e.code(), e.data()),
    }
}

/// Asserts that `answer` is the refusal of a file that names a database of its own, for the line
/// that starts with `line`, and that `database.inspectFile` on the same connection says the same
/// of `path`: it does not fit, for the same reason, and no client would run it.
fn refused_for_naming(s: &mut TestSession, server: &Server, path: &Path, answer: &Result<Json, EngineError>, line: &str) {
    let what = format!("{} {}", server.name, path.display());
    let Err(e) = answer else { panic!("{what}: {}", said(answer)) };
    assert_eq!((e.code(), &e.data()["why"]["code"]), ("dumpRefused", &json!("namesDatabase")), "{what}: {}", said(answer));
    let why = e.data()["why"]["message"].as_str().unwrap_or_default().to_owned();
    let number = e.data()["line"].as_u64().unwrap_or_default();
    assert!(why.starts_with(&format!("Line {number} ")) && why.contains(&format!("({line}")), "{what}: {why}");
    assert!(e.data()["statement"].as_str().unwrap_or_default().starts_with(line), "{what}: {}", e.data());
    assert_eq!(e.data()["whatToDo"], json!({ "code": "dumpOneDatabase", "message": ONE_DATABASE }), "{what}");
    let f = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{what}: inspectFile: {e}"));
    assert_eq!(
        (&f["fits"], &f["why"], &f["whatToDo"], &f["tool"]),
        (&json!(false), &e.data()["why"], &e.data()["whatToDo"], &Json::Null),
        "{what}: {f}"
    );
}

/// A dump by each server's own family's tool with `options` (`--databases` among them) of a
/// database whose one row read `backup` then, changed to `live` after: the file creates the
/// database it names and switches to it. Its import into a new database (the file and its gzip)
/// is refused before anything runs, for the line that starts with `line` (its words name the
/// line); the live database keeps its row and no new database is made.
fn a_dump_of_its_own_database_is_refused(options: &[&str], line: impl Fn(&str) -> String) {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (live, new) = (&n[0], &n[1]);
        dbee_testkit::mysql(
            server,
            &format!("CREATE DATABASE `{live}`; CREATE TABLE `{live}`.t (v VARCHAR(20)); INSERT INTO `{live}`.t VALUES ('backup')"),
        )
        .unwrap();
        let path = file(&s, "named.sql");
        let (tool, tls) = own_tool(server);
        dump(&tool, tls, server, live, options, &path);
        dbee_testkit::mysql(server, &format!("UPDATE `{live}`.t SET v = 'live'")).unwrap();
        for path in [path.clone(), gzip(&path)] {
            let answer = import(&mut s, &path, new);
            let row = dbee_testkit::mysql(server, &format!("SELECT v FROM `{live}`.t")).unwrap_or_else(|e| e.to_string());
            assert_eq!(row, "live\n", "{} {}: the live database changed; the import answered {}", server.name, path.display(), said(&answer));
            refused_for_naming(&mut s, server, &path, &answer, &line(live));
            assert_eq!(ours(server), vec![live.clone()], "{} {}: no new database", server.name, path.display());
        }
    }
}

/// A `--databases` dump, refused by the dump tool's own mark of a named database's part.
#[test]
fn a_dump_made_with_databases_is_refused_and_the_live_database_keeps_its_row() {
    a_dump_of_its_own_database_is_refused(&["--databases"], |live| format!("-- Current Database: `{live}`"));
}

/// A `--databases` dump without comments has no mark: it is refused by its `CREATE DATABASE` line.
#[test]
fn a_dump_made_with_databases_and_no_comments_is_refused_by_its_create_database() {
    a_dump_of_its_own_database_is_refused(&["--skip-comments", "--databases"], |_| "CREATE DATABASE".to_owned());
}

/// SQL no known tool made that switches to another database in its head (a `use` in small
/// letters, after blanks) is refused before anything runs, and the other database keeps its
/// table.
#[test]
fn a_use_of_another_database_in_a_file_no_tool_made_is_refused() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (other, new) = (&n[0], &n[1]);
        dbee_testkit::mysql(server, &format!("CREATE DATABASE `{other}`; CREATE TABLE `{other}`.kept (a INT)")).unwrap();
        let path = file(&s, "use.sql");
        std::fs::write(&path, format!("CREATE TABLE items (id INT);\n\n  use `{other}`;\nDROP TABLE kept;\n")).unwrap();
        let answer = import(&mut s, &path, new);
        let tables = dbee_testkit::mysql(server, &format!("SHOW TABLES FROM `{other}`")).unwrap_or_else(|e| e.to_string());
        assert_eq!(tables, "kept\n", "{}: the other database changed; the import answered {}", server.name, said(&answer));
        refused_for_naming(&mut s, server, &path, &answer, &format!("use `{other}`;"));
        assert_eq!(answer.as_ref().err().map(|e| e.data()["line"].clone()), Some(json!(3)), "{}: {}", server.name, said(&answer));
        assert_eq!(ours(server), vec![other.clone()], "{}: no new database", server.name);
    }
}

/// A file of no bytes, or of white space only (also gzipped), holds no dump: its import into a
/// new MySQL or MariaDB database is refused (`dumpRefused`, `emptyFile`) before anything is made.
#[test]
fn an_empty_file_is_refused_and_makes_no_database() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let empty = file(&s, "empty.sql");
        std::fs::write(&empty, "").unwrap();
        let blank = file(&s, "blank.sql");
        std::fs::write(&blank, " \n\t\r\n\n").unwrap();
        for path in [empty.clone(), blank.clone(), gzip(&blank)] {
            let (n, _made) = names(server, 1);
            let e = import(&mut s, &path, &n[0]).unwrap_err();
            assert_eq!(
                (e.code(), &e.data()["why"]["code"]),
                ("dumpRefused", &json!("emptyFile")),
                "{} {}: {e} {}",
                server.name,
                path.display(),
                e.data()
            );
            assert_eq!(ours(server), Vec::<String>::new(), "{} {}", server.name, path.display());
        }
    }
}

/// Each of the client's own commands, and a local file to load, in a file of each family's server
/// (one line per file, between two statements): the client's switches refuse it, the import
/// fails in the client's words, nothing after the line runs, no program ran (the marker file
/// stays absent), no file was written or read, the other database is unchanged and the new
/// database is gone.
#[test]
fn client_commands_and_local_files_are_refused() {
    require_testdb!();
    for name in ["mysql80", "mariadbnew"] {
        let server = server(name);
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (other, new) = (&n[0], &n[1]);
        dbee_testkit::mysql(server, &format!("CREATE DATABASE `{other}`; CREATE TABLE `{other}`.t (i INT)")).unwrap();
        let dir = s.home.home.join("hostile");
        std::fs::create_dir_all(&dir).unwrap();
        let (marker, tee, inc, data) = (dir.join("ran"), dir.join("tee.out"), dir.join("inc.sql"), dir.join("data.txt"));
        std::fs::write(&inc, format!("CREATE TABLE `{other}`.sourced (i INT);\n")).unwrap();
        std::fs::write(&data, "1\n2\n").unwrap();
        let lines = [
            format!("system touch {}", marker.display()),
            format!("\\! touch {}", marker.display()),
            format!("source {}", inc.display()),
            format!("\\. {}", inc.display()),
            format!("tee {}", tee.display()),
            format!("LOAD DATA LOCAL INFILE '{}' INTO TABLE `{other}`.t;", data.display()),
            format!("connect {other}"),
        ];
        for line in &lines {
            let path = dir.join("hostile.sql");
            std::fs::write(
                &path,
                mysqldump_file(&format!("CREATE TABLE t (i INT);\nSELECT 1;\n{line}\nCREATE TABLE `{other}`.after_line (i INT);\n")),
            )
            .unwrap();
            let before = ours(server);
            let e = import(&mut s, &path, new).unwrap_err();
            assert_eq!(e.code(), "toolFailed", "{name} [{line}]: {e} {}", e.data());
            assert!(e.data()["firstLine"].as_str().is_some_and(|l| l.contains("ERROR")), "{name} [{line}]: {}", e.data());
            assert!(!marker.exists() && !tee.exists(), "{name} [{line}]: a program ran or a file was written");
            assert_eq!(dbee_testkit::mysql(server, &format!("SHOW TABLES FROM `{other}`")).unwrap(), "t\n", "{name} [{line}]");
            assert_eq!(dbee_testkit::mysql(server, &format!("SELECT count(*) FROM `{other}`.t")).unwrap(), "0\n", "{name} [{line}]");
            assert_eq!(ours(server), before, "{name} [{line}]: the new database is gone");
        }
    }
}

/// A file that fails half-way (a statement on a table that is not there, after a table and a row
/// were made): the client's error line names the statement's line, and the new database, with
/// what loaded before the failure, is dropped.
#[test]
fn a_failure_half_way_drops_the_new_database() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let path = file(&s, "half.sql");
        std::fs::write(
            &path,
            mysqldump_file("CREATE TABLE a (i INT);\nINSERT INTO a VALUES (1);\nSELECT * FROM nosuchtable;\nCREATE TABLE b (i INT);\n"),
        )
        .unwrap();
        let before = ours(server);
        let e = import(&mut s, &path, &n[0]).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{}: {e} {}", server.name, e.data());
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.starts_with("ERROR 1146 ") && first.contains("at line 10") && first.contains("nosuchtable"), "{}: {first}", server.name);
        assert!(e.to_string().starts_with(&first), "{}: the message is the client's line: {e}", server.name);
        assert_eq!(ours(server), before, "{}: the new database is gone", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// A failing statement whose own text reads like an error (a string with a line `error 1213:
/// deadlock found`): MariaDB's client prints the statement before its error line, and only the
/// client's error line says what failed. The import's first line is that `ERROR 1146`, and no
/// cause is read from the statement's words.
#[test]
fn only_the_client_s_error_line_says_what_failed() {
    require_testdb!();
    for name in ["mysql80", "mariadbnew"] {
        let server = server(name);
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let path = file(&s, "words.sql");
        std::fs::write(&path, mysqldump_file("SELECT 1 FROM missing WHERE v = 'x\nerror 1213: deadlock found';\n")).unwrap();
        let before = ours(server);
        let e = import(&mut s, &path, &n[0]).unwrap_err();
        assert_eq!(e.code(), "toolFailed", "{name}: {e} {}", e.data());
        let first = e.data()["firstLine"].as_str().unwrap_or_default().to_owned();
        assert!(first.starts_with("ERROR 1146 ") && first.contains("at line 8") && first.contains("missing"), "{name}: {first}");
        assert_eq!(e.data()["known"], Json::Null, "{name}: {}", e.data());
        assert_eq!(ours(server), before, "{name}: the new database is gone");
    }
}

/// A large cell (20 MiB), larger than the clients' own packet limit (16 MiB), in a dump of the
/// export's options: it loads whole, as the export wrote it. MySQL 8.0 and newer, whose servers
/// take such a statement by default.
#[test]
fn a_cell_larger_than_the_client_s_default_packet_imports_whole() {
    let db = require_testdb!();
    const CELL: usize = 20 << 20;
    let mut ran = 0;
    for server in db.servers_of(&[Kind::MySql]).filter(|s| s.major() >= 8) {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let sql = format!(
            "CREATE DATABASE `{0}`; CREATE TABLE `{0}`.t (id INT PRIMARY KEY, b LONGBLOB); INSERT INTO `{0}`.t VALUES (1, REPEAT('ab', {1}))",
            n[0],
            CELL / 2
        );
        dbee_testkit::mysql(server, &sql).unwrap();
        let path = file(&s, "big.sql");
        dump(&require_tool_path("mysqldump", "mysqldump 26.10"), "--ssl-mode=DISABLED", server, &n[0], &["--hex-blob"], &path);
        imported(&mut s, &path, &n[1]);
        // Compared by the server itself: the newest MySQL has no MD5().
        let same = format!("SELECT LENGTH(c.b), c.b = s.b FROM `{}`.t c JOIN `{}`.t s USING (id)", n[1], n[0]);
        assert_eq!(dbee_testkit::mysql(server, &same).unwrap(), format!("{CELL}\t1\n"), "{}", server.name);
        ran += 1;
    }
    assert!(ran >= 2, "{ran}");
}

/// A folder of a stub dump tool and its client beside it, of `server`'s family: each answers
/// `--version` with a real version line, and `--help` with `help`; asked for anything else the
/// client reads its input and ends 0. Every run's arguments go into `ran.log` there.
fn stub_client(server: &Server, help: &str) -> PathBuf {
    let dir = dbee_testkit::repo_root().join("target").join("engine-stubs").join(dbee_testkit::unique("myclient"));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("ran.log");
    let (tool, tool_line, client, client_line) = if server.kind == Kind::MariaDb {
        (
            "mariadb-dump",
            "mariadb-dump from 13.0.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)",
            "mariadb",
            "mariadb from 13.0.2-MariaDB, client 15.2 for debian-linux-gnu (x86_64) using  EditLine wrapper",
        )
    } else {
        (
            "mysqldump",
            "mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)",
            "mysql",
            "mysql  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)",
        )
    };
    for (name, line) in [(tool, tool_line), (client, client_line)] {
        let body = format!(
            "#!/bin/sh\necho \"$0 $*\" >> '{}'\nif [ \"$1\" = --version ]; then echo '{line}'; exit 0; fi\n\
             for a in \"$@\"; do case \"$a\" in --help) printf '%s\\n' '{help}'; exit 0;; esac; done\n/bin/cat > /dev/null\nexit 0\n",
            log.display()
        );
        let part = dir.join(format!("{name}.part"));
        std::fs::write(&part, body).unwrap();
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&part, dir.join(name)).unwrap();
    }
    dir
}

/// The stub at `path` with `from` in its script replaced by `to`.
fn stub_edited(path: &Path, from: &str, to: &str) {
    let part = path.with_extension("part");
    std::fs::write(&part, std::fs::read_to_string(path).unwrap().replace(from, to)).unwrap();
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&part, path).unwrap();
}

/// A client that ends 0 before it read its whole input (here it reads none of it) did not run the
/// whole file: the import fails in the words PostgreSQL's does (`… ended before it read the whole
/// file`), its command line and output are kept (`lastTransfer`), and the new database is dropped.
#[test]
fn a_client_that_ends_before_it_read_the_whole_file_fails() {
    require_testdb!();
    let server = server("mariadbnew");
    let (n, _made) = names(server, 1);
    let tools = stub_client(server, "  --sandbox           Disallow commands");
    stub_edited(&tools.join("mariadb"), "/bin/cat > /dev/null\n", "echo 'mariadb: stopped early' >&2\n");
    let (mut s, path) = with_stub_client(server, tools, SslMode::Disable);
    // More than a pipe holds, so that the writing of the input meets the client's end.
    let rows = "INSERT INTO t VALUES (1);\n".repeat(40_000);
    std::fs::write(&path, mysqldump_file(&format!("CREATE TABLE t (a INT);\n{rows}"))).unwrap();
    let e = import(&mut s, &path, &n[0]).unwrap_err();
    assert!(e.to_string().contains("mariadb ended before it read the whole file"), "{e} [{}] {}", e.code(), e.data());
    let last = s.inspect()["lastTransfer"].clone();
    assert!(last["output"].as_str().is_some_and(|o| o.contains("mariadb: stopped early")), "the client's output: {last}");
    assert!(!databases(server).contains(&n[0]), "the new database was dropped");
}

/// A session that looks for tools only in `tools` (an isolated run), connected to `server` in
/// `mode` with the test CA, and a dump file in its home.
fn with_stub_client(server: &'static Server, tools: PathBuf, mode: SslMode) -> (TestSession, PathBuf) {
    with_stub_client_as(server, tools, mode, None)
}

/// [`with_stub_client`], connected as `user` when given.
fn with_stub_client_as(server: &'static Server, tools: PathBuf, mode: SslMode, user: Option<&str>) -> (TestSession, PathBuf) {
    let db = common::db();
    let home = dbee_testkit::temp_home(None, None);
    let keys = db.ca_file.parent().unwrap().to_path_buf();
    let dir = home.home.clone();
    let mut s = common::session_in_adjusted(home, |o| {
        o.allowed_targets = Some(vec![("127.0.0.1".into(), server.port)]);
        o.allowed_dirs = Some(vec![dir, keys]);
    });
    s.set_tool_dirs(vec![tools]);
    let mut config = ConnectionConfig { ssl_mode: mode, ca_file: Some(db.ca_file.clone()), ..config_for(&dbee_testkit::target(server)) };
    if let Some(user) = user {
        (config.user, config.database) = (user.to_owned(), String::new());
    }
    let id = save(&mut s, config, Some(pw()));
    open(&mut s, json!({ "id": id }));
    let path = s.home.home.join("d.sql");
    std::fs::write(&path, mysqldump_file("CREATE TABLE t (a INT);\n")).unwrap();
    (s, path)
}

/// The lines of a stub folder's `ran.log` that ran `name` with arguments other than for its
/// version or its help.
fn runs_of(tools: &Path, name: &str) -> Vec<String> {
    let log = std::fs::read_to_string(tools.join("ran.log")).unwrap_or_default();
    log.lines()
        .filter(|l| l.split(' ').next().is_some_and(|p| p.ends_with(&format!("/{name}"))) && l.contains("--defaults-file="))
        .map(str::to_owned)
        .collect()
}

/// A client whose help lacks the switches that turn its own commands off (`--commands` and
/// `--system-command`; `--sandbox`) is listed with `clientTooOld` and never run for the import:
/// the import answers `toolMissing` with that list, and makes nothing.
#[test]
fn a_client_without_its_switches_is_listed_not_run() {
    require_testdb!();
    for name in ["mysql80", "mariadbnew"] {
        let server = server(name);
        let (_n, _made) = names(server, 0);
        let tools = stub_client(server, "  --binary-mode       Binary mode\n  --local-infile      Enable LOAD DATA LOCAL INFILE.");
        let (mut s, path) = with_stub_client(server, tools.clone(), SslMode::Disable);
        let before = ours(server);
        let e = import(&mut s, &path, &dbee_testkit::unique(run())).unwrap_err();
        assert_eq!(e.code(), "toolMissing", "{name}: {e} {}", e.data());
        let found = e.data()["found"].as_array().cloned().unwrap_or_default();
        let client = found.iter().find(|f| f["tool"] == client_of(server)).unwrap_or_else(|| panic!("{name}: {}", e.data()));
        assert_eq!((&client["fits"], &client["why"]["code"]), (&json!(false), &json!("clientTooOld")), "{name}: {client}");
        assert_eq!(runs_of(&tools, client_of(server)), Vec::<String>::new(), "{name}: the client never ran for the import");
        assert_eq!(ours(server), before, "{name}: nothing was made");
    }
}

/// MariaDB's client is told the certificate dbee accepted (`--ssl-fp`) where the connection
/// checks one (verify-ca with the CA file): a client whose own help lacks `--ssl-fp` is refused
/// before anything is made (`toolTooOldForTls`, naming it and no version), one whose help lists
/// it runs with the fingerprint.
#[test]
fn a_mariadb_client_is_asked_for_ssl_fp_by_its_help() {
    require_testdb!();
    let server = server("mariadbnew");
    for takes in [false, true] {
        let (n, _made) = names(server, 1);
        let help = if takes {
            "  --sandbox           Disallow commands\n  --ssl-fp=name       Server certificate fingerprint (implies --ssl)."
        } else {
            "  --sandbox           Disallow commands\n  --ssl-verify-server-cert"
        };
        let tools = stub_client(server, help);
        let (mut s, path) = with_stub_client(server, tools.clone(), SslMode::VerifyCa);
        let before = ours(server);
        match import(&mut s, &path, &n[0]) {
            Err(e) if !takes => {
                assert_eq!((e.code(), e.data()["why"]["code"].as_str()), ("toolRefused", Some("toolTooOldForTls")), "{e} {}", e.data());
                assert_eq!(e.to_string(), "This mariadb cannot be told which certificate to accept: it has no --ssl-fp.");
                assert_eq!(runs_of(&tools, "mariadb"), Vec::<String>::new(), "the client never ran for the import");
                assert_eq!(ours(server), before, "nothing was made");
            }
            Ok(done) if takes => {
                assert_eq!(done["tool"]["tool"], "mariadb", "{done}");
                let runs = runs_of(&tools, "mariadb");
                assert_eq!(runs.len(), 1, "{runs:?}");
                assert!(
                    runs[0].contains(" --ssl-fp=") && runs[0].contains(" --sandbox ") && runs[0].contains(&format!("--database={}", n[0])),
                    "{runs:?}"
                );
            }
            other => panic!("takes {takes}: {other:?}"),
        }
    }
}
