//! A dump file's statements on MySQL and MariaDB (`Connection::import_statement(s)`), against every
//! MySQL-family test server: one `COM_QUERY` per statement on a connection without
//! `CLIENT_MULTI_STATEMENTS`, so a text the server would read as two statements is refused; the
//! session's `NO_BACKSLASH_ESCAPES` reported after each; raw bytes in literals sent as they are.
//! Every table here is a temporary one of the test's own session.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dbee_config::{ConnectionConfig, DbKind, SslMode};
use dbee_driver::{Connection, DbError, Meaning, Purpose, QUERY_LIMITS, Target};
use dbee_mysql::{MySqlConnection, connect};
use dbee_testkit::{Kind, Server, TestDb, require_testdb};

fn config(s: &Server) -> ConnectionConfig {
    ConnectionConfig {
        name: format!("test {}", s.name),
        kind: DbKind::from_id(s.kind.id()).unwrap(),
        host: "127.0.0.1".into(),
        port: s.port,
        user: "root".into(),
        database: "scratch".into(),
        ssl_mode: SslMode::Prefer,
        ..ConnectionConfig::default()
    }
}

async fn open(s: &Server, db: &TestDb) -> Arc<MySqlConnection> {
    let c = config(s);
    let target =
        Target { config: &c, password: Some(&db.password), tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: None };
    Arc::new(connect(target).await.unwrap_or_else(|e| panic!("connect to {} failed: {e}", s.name)))
}

async fn text(c: &MySqlConnection, sql: &str) -> String {
    let r = c.run_untyped(sql, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.rows.first().and_then(|row| row.first()).and_then(|c| c.clone()).unwrap_or_default()
}

async fn ok(c: &MySqlConnection, sql: &[u8]) {
    c.import_statement(sql).await.unwrap_or_else(|e| panic!("{}: {e}", String::from_utf8_lossy(sql)));
}

fn servers(db: &TestDb) -> impl Iterator<Item = &Server> {
    db.servers_of(&[Kind::MySql, Kind::MariaDb])
}

#[tokio::test]
async fn two_commands_in_one_statement_are_refused() {
    let db = require_testdb!();
    for s in servers(db) {
        let c = open(s, db).await;
        ok(&c, b"CREATE TEMPORARY TABLE keep (a INT)").await;
        ok(&c, b"INSERT INTO keep VALUES (1)").await;
        let e = c.import_statement(b"SELECT 1; SELECT 2").await.unwrap_err();
        assert!(matches!(e, DbError::Server(_)), "{}: {e}", s.name);
        // The file turns backslash escapes off: a splitter that still reads `\'` as an escaped
        // quote sees one INSERT; the server sees the INSERT, then a DROP. As one COM_QUERY the
        // server refuses the whole text.
        ok(&c, b"SET @m = 'NO_BACKSLASH_ESCAPES'").await;
        ok(&c, b"SET sql_mode = @m").await;
        let e = c.import_statement(b"INSERT INTO keep VALUES ('\\'); DROP TEMPORARY TABLE keep; -- ')").await.unwrap_err();
        assert!(matches!(e, DbError::Server(_)), "{}: {e}", s.name);
        assert_eq!(text(&c, "SELECT count(*) FROM keep").await, "1", "{}", s.name);
    }
}

#[tokio::test]
async fn mysql_connection_never_sets_multi_statements() {
    let db = require_testdb!();
    for s in servers(db) {
        let c = open(s, db).await;
        // Every path that sends SQL text: with multiple statements on, each of these would run
        // both and answer with two results.
        let e = c.run_untyped("SELECT 1; SELECT 2", QUERY_LIMITS).await.unwrap_err();
        assert!(matches!(e, DbError::Server(_)), "{}: {e}", s.name);
        let e = c.import_statements(&[b"SELECT 1; SELECT 2".to_vec()]).await.unwrap_err();
        assert_eq!(e.0, 0, "{}", s.name);
        assert_eq!(text(&c, "SELECT 7").await, "7", "the connection goes on");
    }
}

#[tokio::test]
async fn mysql_statement_done_reports_no_backslash_escapes() {
    let db = require_testdb!();
    for s in servers(db) {
        let c = open(s, db).await;
        let on = c.import_statement(b"SET sql_mode = 'NO_BACKSLASH_ESCAPES'").await.unwrap();
        assert_eq!(on.no_backslash_escapes, Some(true), "{}", s.name);
        let off = c.import_statement(b"/*!40101 SET sql_mode = '' */").await.unwrap();
        assert_eq!(off.no_backslash_escapes, Some(false), "{}", s.name);
        ok(&c, b"CREATE TEMPORARY TABLE n (a INT)").await;
        let done = c.import_statement(b"INSERT INTO n VALUES (1), (2)").await.unwrap();
        assert_eq!((done.rows_affected, done.no_backslash_escapes), (Some(2), Some(false)), "{}", s.name);
    }
}

#[tokio::test]
async fn mysql_accepts_raw_non_utf8_bytes_in_literals() {
    let db = require_testdb!();
    for s in servers(db) {
        let c = open(s, db).await;
        ok(&c, b"CREATE TEMPORARY TABLE raw_bytes (b BLOB)").await;
        // Bytes that are no UTF-8, as a dump without --hex-blob holds them; the session reads
        // its text as bytes.
        ok(&c, b"SET NAMES binary").await;
        let done = c.import_statement(b"INSERT INTO raw_bytes VALUES (_binary '\xff\xfe\x80')").await.unwrap();
        assert_eq!(done.rows_affected, Some(1), "{}", s.name);
        assert_eq!(text(&c, "SELECT HEX(b) = 'FFFE80' FROM raw_bytes").await, "1", "{}", s.name);
    }
}

#[tokio::test]
async fn cancel_stops_a_running_import_statement() {
    let db = require_testdb!();
    for s in servers(db) {
        let c = open(s, db).await;
        let canceller = c.canceller();
        let running = {
            let c = c.clone();
            tokio::spawn(async move { c.import_statement(b"SELECT SLEEP(30)").await })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        let at = Instant::now();
        canceller.cancel().await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(10), running).await.expect("the statement ended").unwrap();
        let stopped = match &ended {
            Err(DbError::Cancelled) => true,
            Err(DbError::Server(e)) => e.meaning == Some(Meaning::Interrupted),
            _ => false,
        };
        assert!(stopped, "{}: {ended:?}", s.name);
        assert!(at.elapsed() < Duration::from_secs(5));
        assert_eq!(text(&c, "SELECT 1").await, "1", "the connection goes on");
    }
}

#[tokio::test]
async fn close_ends_the_session_and_rolls_back_its_transaction() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::MySql, Kind::MariaDb]) {
        let c = open(s, db).await;
        let other = open(s, db).await;
        let id = text(&c, "SELECT CONNECTION_ID()").await;
        ok(&c, b"BEGIN").await;
        ok(&c, b"CREATE TEMPORARY TABLE open_work (a int)").await;
        c.close().await;
        assert!(c.is_closed(), "{}", s.name);
        assert_eq!(c.run_untyped("SELECT 1", QUERY_LIMITS).await.unwrap_err(), DbError::ConnectionLost, "{}", s.name);
        let start = Instant::now();
        loop {
            let n = text(&other, &format!("SELECT count(*) FROM information_schema.processlist WHERE id = {id}")).await;
            if n == "0" {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "{}: session {id} still on the server", s.name);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
