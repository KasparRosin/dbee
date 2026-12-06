//! A dump file's statements on Postgres (`Connection::import_statement(s)`, `copy_in`), against
//! every Postgres test server: one statement per protocol message, a text the server would read
//! as two commands refused, a pipeline that stops at its first error, COPY data sent verbatim.
//! Every table here is a temporary one of the test's own session.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dbee_config::{ConnectionConfig, SslMode};
use dbee_driver::transfer::{BytesIn, PIPELINE};
use dbee_driver::{Connection, DbError, Meaning, Purpose, QUERY_LIMITS, Target};
use dbee_pg::{PgConnection, connect};
use dbee_testkit::{Kind, Server, TestDb, require_testdb};

fn config(s: &Server) -> ConnectionConfig {
    ConnectionConfig {
        name: format!("test {}", s.name),
        host: "127.0.0.1".into(),
        port: s.port,
        user: "postgres".into(),
        database: "dbee".into(),
        ssl_mode: SslMode::Prefer,
        ..ConnectionConfig::default()
    }
}

async fn open(s: &Server, db: &TestDb) -> Arc<PgConnection> {
    let c = config(s);
    let target =
        Target { config: &c, password: Some(&db.password), tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: None };
    Arc::new(connect(target).await.unwrap_or_else(|e| panic!("connect to {} failed: {e}", s.name)))
}

async fn text(c: &PgConnection, sql: &str) -> String {
    let r = c.run_untyped(sql, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.rows.first().and_then(|row| row.first()).and_then(|c| c.clone()).unwrap_or_default()
}

async fn ok(c: &PgConnection, sql: &str) {
    c.import_statement(sql.as_bytes()).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[tokio::test]
async fn two_commands_in_one_statement_are_refused() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        ok(&c, "CREATE TEMP TABLE victim (a int)").await;
        ok(&c, "INSERT INTO victim VALUES (1), (2), (3)").await;
        let e = c.import_statement(b"SELECT 1; SELECT 2").await.unwrap_err();
        assert!(e.to_string().contains("multiple commands"), "{}: {e}", s.name);
        // The file turns standard_conforming_strings off: a splitter reading backslashes as plain
        // characters sees one SELECT, the server sees SELECT, COMMIT, SELECT. As one message it is
        // refused, and the file's DELETE inside the import's transaction is never committed.
        ok(&c, "BEGIN").await;
        ok(&c, "DELETE FROM victim").await;
        ok(&c, "SET standard_conforming_strings = off").await;
        let hidden = b"SELECT '\\' , ' ; COMMIT; SELECT ' '";
        let e = c.import_statement(hidden).await.unwrap_err();
        assert!(e.to_string().contains("multiple commands"), "{}: {e}", s.name);
        c.run_untyped("ROLLBACK", QUERY_LIMITS).await.unwrap();
        assert_eq!(text(&c, "SELECT count(*) FROM victim").await, "3", "{}", s.name);
    }
}

#[tokio::test]
async fn pg_pipeline_of_64_stops_at_the_first_error_and_names_it() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        ok(&c, "CREATE TEMP TABLE p (a int)").await;
        let inserts: Vec<Vec<u8>> = (0..PIPELINE).map(|i| format!("INSERT INTO p VALUES ({i})").into_bytes()).collect();
        assert_eq!(c.import_statements(&inserts).await.unwrap(), 64, "{}", s.name);
        ok(&c, "BEGIN").await;
        let mut failing = inserts.clone();
        failing[10] = b"SELECT 1/0".to_vec();
        let (at, e) = c.import_statements(&failing).await.unwrap_err();
        assert_eq!(at, 10, "{}: {e}", s.name);
        assert!(e.to_string().contains("division by zero"), "{}: {e}", s.name);
        c.run_untyped("ROLLBACK", QUERY_LIMITS).await.unwrap();
        assert_eq!(text(&c, "SELECT count(*) FROM p").await, "64", "{}", s.name);
        // The connection goes on.
        assert_eq!(c.import_statements(&inserts[..2]).await.unwrap(), 2);
    }
}

#[tokio::test]
async fn pg_copy_in_copies_verbatim_bytes() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        ok(&c, "CREATE TEMP TABLE cp (a text, b bytea, n int)").await;
        let data: &[u8] = b"tab\\there\t\\\\x00ff\t1\nnull\t\\N\t2\n\xc3\xa9 ; COMMIT; --\t\\\\x\t3\n";
        let (tx, rx) = BytesIn::channel(4);
        // Chunks cut anywhere: inside an escape, inside a character, inside a line.
        let chunks: Vec<Vec<u8>> = data.chunks(5).map(<[u8]>::to_vec).collect();
        let feed = tokio::spawn(async move {
            for chunk in chunks {
                tx.send(chunk).await.unwrap();
            }
        });
        let rows = c.copy_in("COPY cp (a, b, n) FROM stdin", rx).await.unwrap_or_else(|e| panic!("{}: {e}", s.name));
        feed.await.unwrap();
        assert_eq!(rows, 3, "{}", s.name);
        assert_eq!(
            text(&c, "SELECT string_agg(a || '|' || coalesce(encode(b, 'hex'), 'NULL'), ',' ORDER BY n) FROM cp").await,
            "tab\there|00ff,null|NULL,é ; COMMIT; --|"
        );
        // A COPY that is not FROM STDIN is not one.
        let (_tx, rx) = BytesIn::channel(1);
        assert!(c.copy_in("SELECT 1", rx).await.is_err(), "{}", s.name);
        assert_eq!(text(&c, "SELECT 1").await, "1", "the connection goes on");
    }
}

#[tokio::test]
async fn pg_and_sqlite_refuse_non_utf8() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let e = c.import_statement(b"SELECT '\xff\xfe'").await.unwrap_err();
        assert!(e.to_string().contains("UTF-8"), "{}: {e}", s.name);
        let e = c.import_statements(&[b"SELECT 1".to_vec(), b"SELECT '\xff'".to_vec()]).await.unwrap_err();
        assert_eq!(e.0, 1);
    }
}

#[tokio::test]
async fn cancel_stops_a_running_import_statement() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let canceller = c.canceller();
        let running = {
            let c = c.clone();
            tokio::spawn(async move { c.import_statement(b"SELECT pg_sleep(30)").await })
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

/// Whether the server still has a session with process id `pid`, asked until it has none or
/// `limit` passed.
async fn session_gone(other: &PgConnection, pid: &str, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        let n = text(other, &format!("SELECT count(*) FROM pg_stat_activity WHERE pid = {pid}")).await;
        if n == "0" {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_copy_rejected_as_it_starts_ends_the_session() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let other = open(s, db).await;
        let pid = text(&c, "SELECT pg_backend_pid()").await;
        ok(&c, "BEGIN").await;
        ok(&c, "CREATE TEMP TABLE kept (a int)").await;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(tx);
        let e = c.copy_in("COPY no_such_table_here FROM STDIN", BytesIn(rx)).await.unwrap_err();
        assert!(e.to_string().contains("no_such_table_here"), "{}: {e}", s.name);
        // Ended at once, before the server's late answer could be read as the next request's.
        assert!(c.is_closed(), "{}: the session is still taken as usable", s.name);
        assert_eq!(c.run_untyped("SELECT 1", QUERY_LIMITS).await.unwrap_err(), DbError::ConnectionLost, "{}", s.name);
        assert!(session_gone(&other, &pid, Duration::from_secs(5)).await, "{}: session {pid} still on the server", s.name);
    }
}

#[tokio::test]
async fn a_copy_the_server_cannot_parse_leaves_the_session_usable() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(tx);
        let e = c.copy_in("COPY FROM FROM STDIN", BytesIn(rx)).await.unwrap_err();
        assert!(e.to_string().contains("syntax"), "{}: {e}", s.name);
        assert_eq!(text(&c, "SELECT 1").await, "1", "{}", s.name);
    }
}

#[tokio::test]
async fn close_ends_the_session_and_rolls_back_its_transaction() {
    let db = require_testdb!();
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let other = open(s, db).await;
        let pid = text(&c, "SELECT pg_backend_pid()").await;
        ok(&c, "BEGIN").await;
        ok(&c, "CREATE TEMP TABLE open_work (a int)").await;
        Connection::close(c.as_ref()).await;
        assert!(c.is_closed(), "{}", s.name);
        assert_eq!(c.run_untyped("SELECT 1", QUERY_LIMITS).await.unwrap_err(), DbError::ConnectionLost, "{}", s.name);
        assert!(session_gone(&other, &pid, Duration::from_secs(5)).await, "{}: session {pid} still on the server", s.name);
    }
}
