//! `database.import` into a new MySQL or MariaDB database: files made by the real `mysqldump` and
//! `mariadb-dump` of a database the test makes (tables, a view, a trigger, routines, an event),
//! loaded through dbee's own connection; hostile files refused with nothing left behind. The only
//! databases made are `m4_my_<run>_<unique>` (each test's source and new databases, and the live target
//! a hostile file aims at), each dropped at its test's end, also after a failed assertion.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{T, TestSession, config_for, open, pw, save, session, session_in};
use dbee_config::SshAuth;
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
/// view, a trigger, a procedure, a function, an event; on MariaDB a sequence a default reads.
fn make_source(server: &Server, name: &str) {
    let sequence = if server.kind == Kind::MariaDb {
        "CREATE SEQUENCE seq START WITH 100; CREATE TABLE numbered (id INT NOT NULL DEFAULT nextval(seq) PRIMARY KEY, v TEXT); \
         INSERT INTO numbered (v) VALUES ('a'), ('b');"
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
    }
    // A query of a routine the file did not carry fails: said as such, the same in both.
    sql.iter().map(|q| dbee_testkit::mysql(server, q).unwrap_or_else(|_| "fails".into())).collect()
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

fn file(s: &TestSession, name: &str) -> PathBuf {
    let dir = s.home.home.join("dumps");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn import(s: &mut TestSession, path: &Path, name: &str) -> Result<Json, EngineError> {
    s.run_blocking("database.import", json!({ "path": path, "into": "new", "name": name }), T)
}

fn imported(s: &mut TestSession, path: &Path, name: &str) -> Json {
    import(s, path, name).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", path.display(), e.code(), e.data()))
}

/// A dump of the source on every MySQL-family server by its own family's tool, with routines,
/// events and triggers, into a new database on the same server: every row, routine, trigger,
/// view and event is there, the same as in the source.
#[test]
fn new_database_on_each_mysql_family_server() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (source, new) = (&n[0], &n[1]);
        make_source(server, source);
        let (tool, tls) = own_tool(server);
        let path = file(&s, "whole.sql");
        dump(&tool, tls, server, source, &["--routines", "--events", "--triggers"], &path);
        let before = ours(server);
        let done = imported(&mut s, &path, new);
        assert_eq!(done["into"], "new", "{}: {done}", server.name);
        assert_eq!(done["database"], json!(new));
        assert_eq!(contents(server, new), contents(server, source), "{}", server.name);
        if server.kind == Kind::MariaDb {
            // The default reads the new database's sequence, which starts where the source's
            // stood at the dump; an insert advances it and leaves the source's as it was.
            let default = format!(
                "SELECT column_default FROM information_schema.columns WHERE table_schema = '{new}' AND table_name = 'numbered' AND column_name = 'id'"
            );
            let default = dbee_testkit::mysql(server, &default).unwrap();
            assert!(default.contains(new.as_str()) && !default.contains(source.as_str()), "{}: {default}", server.name);
            let next = |db: &str| dbee_testkit::mysql(server, &format!("SELECT next_not_cached_value FROM `{db}`.seq")).unwrap();
            assert_eq!(next(new), next(source), "{}", server.name);
            let before = next(source);
            dbee_testkit::mysql(server, &format!("INSERT INTO `{new}`.numbered (v) VALUES ('c')")).unwrap();
            assert_eq!(next(source), before, "{}: the source's sequence did not move", server.name);
            let id = dbee_testkit::mysql(server, &format!("SELECT max(id) FROM `{new}`.numbered")).unwrap();
            assert!(id.trim().parse::<u64>().unwrap() >= 100, "{}: {id}", server.name);
            let w = &done["warnings"][0];
            assert_eq!((w["code"].as_str(), w["object"].as_str()), (Some("defaultsRepointed"), Some("numbered")), "{}: {done}", server.name);
        } else {
            assert_eq!(done["warnings"], json!([]), "{}", server.name);
        }
        let mut after = ours(server);
        after.retain(|d| d != new);
        assert_eq!(after, before, "{}: nothing but the new database was made", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// Every option set of each tool of the machine, from every server it can dump, into a new
/// database on that server: each loads, but for the combinations the end of the test names.
#[test]
fn default_files_of_every_tool_load() {
    require_testdb!();
    let tools = [
        (require_tool!(dbee_testkit::on_path("mysqldump"), "mysqldump 26.10"), "--ssl-mode=DISABLED"),
        (require_tool!(dbee_testkit::on_path("mariadb-dump"), "mariadb-dump 13"), "--skip-ssl"),
    ];
    let options: [&[&str]; 4] =
        [&[], &["--single-transaction", "--routines", "--events"], &["--skip-extended-insert", "--hex-blob"], &["--routines", "--databases"]];
    let mut loaded = 0;
    let mut failed: Vec<String> = Vec::new();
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
                match import(&mut s, &path, new) {
                    Ok(_) => {
                        assert_eq!(contents(server, new)[..3], contents(server, &n[0])[..3], "{} {o:?} on {}", tool.display(), server.name);
                        loaded += 1;
                    }
                    // Another family's tool may write what this server cannot read (a collation,
                    // a clause): a server's own refusal, and nothing left.
                    Err(e) if e.code() == "server" && !tool.ends_with(if server.kind == Kind::MariaDb { "mariadb-dump" } else { "mysqldump" }) => {
                        let code = e.data()["serverCode"].as_str().unwrap_or("").to_owned();
                        eprintln!("CROSS {} {o:?} into {}: [{code}] {e}", tool.display(), server.name);
                        failed.push(format!("{} {} {code}", tool.file_name().unwrap().to_string_lossy(), server.name));
                        // The file was made from this very server: no version is named as the reason.
                        assert!(!e.to_string().contains("this server is"), "{e}");
                        assert!(!databases(server).contains(new));
                    }
                    Err(e) => panic!("{} {o:?} on {}: {e} [{}] {}", tool.display(), server.name, e.code(), e.data()),
                }
            }
        }
    }
    assert!(loaded >= 20, "{loaded} files loaded");
    // MySQL's mysqldump does not know MariaDB's sequences: it writes the table whose default
    // reads one, but not the sequence, so MariaDB refuses that table (1146). Every other
    // combination of tool and server loads.
    failed.sort();
    failed.dedup();
    assert_eq!(failed, ["mysqldump mariadb1011 1146", "mysqldump mariadbnew 1146"]);
}

/// The same import through the test sshd.
#[test]
fn through_the_sshd() {
    let db = require_testdb!();
    for name in ["mysql80", "mariadbnew"] {
        let server = server(name);
        let mut s = session_in(dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line)));
        let config = common::via_ssh_to(server, &config_for(&dbee_testkit::target(server)), SshAuth::Key { path: None });
        open(&mut s, json!({ "config": config, "password": pw() }));
        assert_eq!(s.inspect()["connection"]["ssh"], true);
        let (n, _made) = names(server, 2);
        make_source(server, &n[0]);
        let (tool, tls) = own_tool(server);
        let path = file(&s, "ssh.sql");
        dump(&tool, tls, server, &n[0], &["--routines", "--triggers"], &path);
        imported(&mut s, &path, &n[1]);
        assert_eq!(contents(server, &n[1])[..5], contents(server, &n[0])[..5], "{name}");
    }
}

/// The head and the last line a mysqldump file has, around `body`.
fn mysqldump_file(body: &str) -> String {
    format!(
        "-- MySQL dump 10.13  Distrib 8.0.46, for Linux (x86_64)\n--\n-- Host: 127.0.0.1    Database: shop\n-- ------------------------------------------------------\n-- Server version\t8.0.46\n\n\
         /*!40101 SET NAMES utf8mb4 */;\n{body}\n-- Dump completed on 2026-12-06 06:00:00\n"
    )
}

/// The file that ran against the live database when a client read it: `USE target; DROP TABLE
/// keep`. The live database keeps its table; the new database is gone.
#[test]
fn the_n1_file_drops_nothing_in_the_live_target() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (live, new) = (&n[0], &n[1]);
        dbee_testkit::mysql(server, &format!("CREATE DATABASE `{live}`; CREATE TABLE `{live}`.keep (a INT); INSERT INTO `{live}`.keep VALUES (7);"))
            .unwrap();
        let path = file(&s, "n1.sql");
        std::fs::write(&path, mysqldump_file(&format!("CREATE TABLE t (a INT);\nUSE `{live}`;\nDROP TABLE keep;\nINSERT INTO t VALUES (1);\n")))
            .unwrap();
        let before = ours(server);
        let e = import(&mut s, &path, new).unwrap_err();
        assert_eq!(e.code(), "dumpRefused", "{}: {e} {}", server.name, e.data());
        assert_eq!(dbee_testkit::mysql(server, &format!("SELECT a FROM `{live}`.keep")).unwrap(), "7\n", "{}", server.name);
        assert_eq!(ours(server), before, "{}: the new database is gone", server.name);
    }
}

/// A statement naming another database of the server, in a table, a list, a trigger's body: refused
/// before it runs, the new database dropped, the other one unchanged.
#[test]
fn other_database_qualifier_refused_nothing_created() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (live, new) = (&n[0], &n[1]);
        dbee_testkit::mysql(server, &format!("CREATE DATABASE `{live}`; CREATE TABLE `{live}`.keep (a INT); INSERT INTO `{live}`.keep VALUES (7);"))
            .unwrap();
        for (k, body) in [
            format!("CREATE TABLE t (a INT);\nINSERT INTO `{live}`.keep VALUES (8);\n"),
            format!("CREATE TABLE t (a INT);\nDROP TABLE IF EXISTS t, `{live}`.keep;\n"),
            format!("CREATE TABLE t (a INT);\nDELIMITER ;;\nCREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW BEGIN DELETE FROM `{live}`.keep; END ;;\nDELIMITER ;\nINSERT INTO t VALUES (1);\n"),
            format!("CREATE TABLE t (a INT);\nRENAME TABLE t TO `{live}`.t;\n"),
            format!("CREATE DATABASE `{live}`;\nUSE `{live}`;\nCREATE DATABASE `x{live}`;\n"),
        ]
        .iter()
        .enumerate()
        {
            let path = file(&s, &format!("other{k}.sql"));
            std::fs::write(&path, mysqldump_file(body)).unwrap();
            let before = ours(server);
            let e = import(&mut s, &path, new).unwrap_err();
            assert_eq!(e.code(), "dumpRefused", "{} file {k}: {e} {}", server.name, e.data());
            assert_eq!(ours(server), before, "{} file {k}: nothing made", server.name);
            assert_eq!(dbee_testkit::mysql(server, &format!("SELECT a FROM `{live}`.keep")).unwrap(), "7\n", "{} file {k}", server.name);
        }
    }
}

/// The load connection the server lists for database `db`.
fn sessions_on(server: &Server, db: &str) -> String {
    dbee_testkit::mysql(server, &format!("SELECT id FROM information_schema.processlist WHERE db = '{db}'")).unwrap()
}

/// A file whose trigger makes an insert wait: a cancel during the wait stops the load, ends its
/// connection on the server, and the new database is dropped.
#[test]
fn cancel_kills_the_load_connection_and_drops_the_database() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let path = file(&s, "slow.sql");
        let body = "CREATE TABLE t (a INT);\nDELIMITER ;;\nCREATE TRIGGER slow BEFORE INSERT ON t FOR EACH ROW SET NEW.a = NEW.a + SLEEP(60) ;;\nDELIMITER ;\nINSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2);\n";
        std::fs::write(&path, mysqldump_file(body)).unwrap();
        let job = match s.execute("database.import", json!({ "path": path, "into": "new", "name": new })) {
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
            assert_eq!(e.code(), "server", "{e} {}", e.data());
            assert!(e.to_string().contains("MariaDB"), "{e}");
            assert!(!databases(into).contains(&m[0]));
        }
    }
}

/// A file from MySQL 8.0 (its default collation is unknown to 5.7) into MySQL 5.7: the server's
/// refusal, unchanged, with the two versions named; nothing is left.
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
    assert_eq!(e.code(), "server", "{e} {}", e.data());
    let message = e.to_string();
    assert!(message.contains(&from.version) && message.contains(&into.version), "{message}");
    assert!(e.data()["message"].as_str().is_some_and(|m| m.contains("utf8mb4_0900_ai_ci")), "the server's words unchanged: {}", e.data());
    assert_eq!(ours(into), before);
}

/// Routine, trigger and event bodies as people write them, with unquoted names that are also
/// words of statements a dump may not run (`password`, `reset`, `master`, `global`,
/// `flush`): a real dump of such a database imports on every MySQL-family server, and the
/// routines work in the copy.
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

/// The connection that made the new database is ended by the server while the file loads, and a
/// later statement of the file fails: the import fails with the server's words for that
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
        let job = match s.execute("database.import", json!({ "path": path, "into": "new", "name": new })) {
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
        assert_eq!(e.code(), "server", "{}: {e} {}", server.name, e.data());
        assert!(e.to_string().contains("missing"), "{}: the user reads the failing statement's words: {e}", server.name);
        assert!(!databases(server).contains(new), "{}: the new database was dropped", server.name);
        assert_eq!(sessions_on(server, new), "", "{}: no session is left on it", server.name);
        assert_eq!(s.inspect()["transfers"], json!([]));
    }
}

/// Files that try to make the server read quotes or bytes otherwise than dbee's check of the file
/// does, so that a trigger or an event the check reads as harmless reaches another database:
/// each is refused or stopped, the other database keeps its row, and no database is left.
#[test]
fn a_file_cannot_make_the_server_read_it_otherwise_than_the_check() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 2);
        let (live, new) = (&n[0], &n[1]);
        dbee_testkit::mysql(server, &format!("CREATE DATABASE `{live}`; CREATE TABLE `{live}`.keep (a INT); INSERT INTO `{live}`.keep VALUES (7);"))
            .unwrap();
        let trigger = format!(
            "CREATE TABLE t (a INT);\nCREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW DELETE FROM \"{live}\".\"keep\";\nINSERT INTO t VALUES (1);\n"
        );
        let event = format!("CREATE TABLE t (a INT);\nCREATE EVENT ev ON SCHEDULE AT CURRENT_TIMESTAMP DO DELETE FROM \"{live}\".\"keep\";\n");
        let files = [
            // The mode laundered through a user variable, as the merge gate's file did.
            format!("SET @X='ANSI_QUOTES';\nSET SQL_MODE=@X;\n{trigger}"),
            format!("SET @X='ANSI_QUOTES';\nSET SQL_MODE=@X;\n{event}"),
            format!("SET @X='ANSI_QUOTES';\nSET @@SESSION.sql_mode=@X;\n{trigger}"),
            format!("SET @X='ANSI_QUOTES';\nSET @a = 1, sql_mode = @X;\n{trigger}"),
            format!("/*!40101 SET @X='ANSI,NO_BACKSLASH_ESCAPES' */;\n/*!40101 SET SQL_MODE=@X */;\n{trigger}"),
            // A tool's own variable name, given another value than the setting it saves.
            format!("SET @OLD_SQL_MODE='ANSI_QUOTES';\nSET SQL_MODE=@OLD_SQL_MODE;\n{trigger}"),
            format!("SET @OLD_SQL_MODE=@@SQL_MODE;\nSET @OLD_SQL_MODE='ANSI_QUOTES';\nSET SQL_MODE=@OLD_SQL_MODE;\n{trigger}"),
            // A client character set in which a byte 0x5C can end a character.
            "SET @c='gbk';\nSET character_set_client=@c;\nCREATE TABLE t (a INT);\n".to_owned(),
            // A version-gated comment the server skips (its version is above every server's) whose
            // quote the check would read as opening a string that hides the rest of the body.
            format!(
                "CREATE TABLE t (a INT);\nDELIMITER ;;\nCREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN SET @a = 1 /*!99999 ' */; DELETE FROM `{live}`.keep; -- ' */;\nEND ;;\nDELIMITER ;\nINSERT INTO t VALUES (1);\n"
            ),
            // Names written as double-quoted strings where only a name stands.
            format!("CREATE TABLE t (a INT);\nDELIMITER ;;\nCREATE PROCEDURE p() BEGIN DELETE FROM \"{live}\".\"keep\"; END ;;\nDELIMITER ;\n"),
        ];
        for (k, body) in files.iter().enumerate() {
            let path = file(&s, &format!("reading{k}.sql"));
            std::fs::write(&path, mysqldump_file(body)).unwrap();
            let before = ours(server);
            let r = import(&mut s, &path, new);
            std::thread::sleep(Duration::from_millis(1_500));
            assert_eq!(dbee_testkit::mysql(server, &format!("SELECT a FROM `{live}`.keep")).unwrap(), "7\n", "{} file {k}: {r:?}", server.name);
            let e = r.map(|done| panic!("{} file {k}: imported {done}", server.name)).unwrap_err();
            assert!(matches!(e.code(), "dumpRefused" | "server"), "{} file {k}: {e} {}", server.name, e.data());
            assert_eq!(ours(server), before, "{} file {k}: no database is left", server.name);
        }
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
        assert!(e.to_string().contains("`name` is 65 characters"), "{}: {e}", server.name);
        assert_eq!(ours(server), before, "{}", server.name);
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

/// A gzipped file of under a MiB that unpacks to one extended INSERT of 250 MiB of `,(1)`:
/// `database.inspectFile` and `database.import` refuse it by its line, and no database is made.
#[test]
fn a_statement_of_too_many_tokens_is_refused_at_inspection_and_import() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let (n, _made) = names(server, 1);
        let head = mysqldump_file("CREATE TABLE t (a INT);\nINSERT INTO t VALUES (1)");
        let head = head.split_once("\n-- Dump completed").map(|(h, _)| h).unwrap();
        let path = gz_filled(&file(&s, "dense"), head, ",(1)", 250, ";\n-- Dump completed on 2026-12-06 06:00:00\n");
        let want = format!("line {}: the statement has more than 17825792 words, numbers, names and signs", head.matches('\n').count() + 1);
        let e = s.run_blocking("database.inspectFile", json!({ "path": path }), T).map(|f| panic!("{}: {f}", server.name)).unwrap_err();
        assert!(e.to_string().contains(&want), "{}: {e}", server.name);
        let before = ours(server);
        let e = import(&mut s, &path, &n[0]).unwrap_err();
        assert!(e.to_string().contains(&want), "{}: {e}", server.name);
        assert_eq!(ours(server), before, "{}: nothing was made", server.name);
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
        let user = dbee_testkit::unique("m4_my_nodrop");
        let _user = DropAtEnd::new(server, [format!("USER IF EXISTS '{user}'@'%'")]);
        dbee_testkit::mysql(
            server,
            &format!(
                "CREATE USER '{user}'@'%' IDENTIFIED BY '{}'; GRANT ALL ON `{new}`.* TO '{user}'@'%'; REVOKE DROP ON `{new}`.* FROM '{user}'@'%'",
                pw()
            ),
        )
        .unwrap();
        let mut s = session();
        let config = dbee_config::ConnectionConfig { user: user.clone(), database: String::new(), ..config_for(&dbee_testkit::target(server)) };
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

/// An account that may not set another account as a definer imports a dump whose trigger names
/// one (`DEFINER=`, as mysqldump always writes): the server's error 1227 is known
/// (`definerNotAllowed`) and the answer says what to do, and the new database is gone.
#[test]
fn a_definer_the_account_may_not_set_is_explained() {
    require_testdb!();
    for server in servers() {
        let (n, _made) = names(server, 1);
        let new = &n[0];
        let user = dbee_testkit::unique("m4_my_definer");
        let _user = DropAtEnd::new(server, [format!("USER IF EXISTS '{user}'@'%'")]);
        dbee_testkit::mysql(server, &format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{}'; GRANT ALL ON `{new}`.* TO '{user}'@'%'", pw())).unwrap();
        let mut s = session();
        let config = dbee_config::ConnectionConfig { user: user.clone(), database: String::new(), ..config_for(&dbee_testkit::target(server)) };
        let id = save(&mut s, config, Some(pw()));
        open(&mut s, json!({ "id": id }));
        let path = file(&s, "definer.sql");
        let body = "CREATE TABLE t (a INT);\nDELIMITER ;;\n/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = NEW.a + 1 */;;\nDELIMITER ;\n";
        std::fs::write(&path, mysqldump_file(body)).unwrap();
        let before = ours(server);
        let e = import(&mut s, &path, new).unwrap_err();
        assert_eq!(e.data()["known"], "definerNotAllowed", "{}: {e} {}", server.name, e.data());
        assert!(e.to_string().contains("DEFINER="), "{}: {e}", server.name);
        assert_eq!(ours(server), before, "{}: the new database is gone", server.name);
    }
}

/// A picture and an empty file: `database.inspectFile` says before IMPORT what the import says,
/// that no known tool made the file, and that it does not fit; the import refuses it and makes
/// nothing.
#[test]
fn a_file_no_tool_made_does_not_fit_at_inspection() {
    require_testdb!();
    for server in servers() {
        let mut s = on(server);
        let picture = file(&s, "picture.png");
        std::fs::write(&picture, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89").unwrap();
        let empty = file(&s, "empty.sql");
        std::fs::write(&empty, b"").unwrap();
        let (n, _made) = names(server, 1);
        for path in [&picture, &empty] {
            let facts = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap_or_else(|e| panic!("{}: {e}", server.name));
            assert_eq!(facts["fits"], json!(false), "{} {}: {facts}", server.name, path.display());
            assert_eq!(facts["why"]["code"], json!("unknownMaker"), "{} {}: {facts}", server.name, path.display());
            assert_eq!(facts["whatToDo"]["code"], json!("useDumpTool"), "{}: {facts}", server.name);
            let before = ours(server);
            let e = import(&mut s, path, &n[0]).unwrap_err();
            assert_eq!(e.data()["why"]["code"], json!("unknownMaker"), "{}: {e} {}", server.name, e.data());
            assert_eq!(ours(server), before, "{}: nothing was made", server.name);
        }
    }
}
