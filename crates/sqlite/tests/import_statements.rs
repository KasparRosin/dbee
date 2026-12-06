//! A dump file's statements on SQLite (`Connection::import_statement(s)`): one prepare per
//! statement, refused when text is left after it, so a text SQLite would read as two statements
//! never runs; text that is not UTF-8 refused; a long statement stopped by the interrupt. Each test
//! works in a new database file of its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dbee_config::{ConnectionConfig, DbKind};
use dbee_driver::{DbError, Purpose, QUERY_LIMITS, Target};
use dbee_sqlite::{SqliteConnection, connect};
use dbee_testkit::{repo_root, unique};

fn config(file: &Path) -> ConnectionConfig {
    ConnectionConfig { name: "test sqlite".into(), kind: DbKind::Sqlite, file: Some(file.to_path_buf()), ..ConnectionConfig::default() }
}

/// A new, empty database file under `target/`, removed when dropped.
struct Fresh(PathBuf);

impl Fresh {
    async fn new() -> (Fresh, Arc<SqliteConnection>) {
        let dir = repo_root().join("target").join("testkit").join("sqlite-driver");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{}.sqlite", unique("import")));
        let c = config(&file);
        let t = Target { config: &c, password: None, tunnel: None, purpose: Purpose::Transfer, create_file: true, allowed_dirs: None };
        let conn = Arc::new(connect(t).await.unwrap_or_else(|e| panic!("open {}: {e}", file.display())));
        (Fresh(file), conn)
    }
}

impl Drop for Fresh {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn text(c: &SqliteConnection, sql: &str) -> String {
    let r = c.run_untyped(sql, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.rows.first().and_then(|row| row.first()).and_then(|c| c.clone()).unwrap_or_default()
}

#[tokio::test]
async fn two_commands_in_one_statement_are_refused() {
    let (_f, c) = Fresh::new().await;
    c.import_statement(b"CREATE TABLE keep (a)").await.unwrap();
    c.import_statement(b"INSERT INTO keep VALUES (1)").await.unwrap();
    assert!(c.import_statement(b"SELECT 1; SELECT 2").await.is_err());
    // A reading that takes `\'` for an escaped quote sees one SELECT; SQLite sees a string `'x\'`,
    // then a DROP. It is refused before anything of it runs.
    let e = c.import_statement(b"SELECT 'x\\'; DROP TABLE keep; --'").await.unwrap_err();
    assert!(e.to_string().contains("one statement"), "{e}");
    assert_eq!(text(&c, "SELECT count(*) FROM keep").await, "1");
}

#[tokio::test]
async fn sqlite_prepare_refuses_a_tail() {
    let (_f, c) = Fresh::new().await;
    // Space, a comment or a terminator after the statement are no statement.
    for sql in [&b"CREATE TABLE t (a)"[..], b"INSERT INTO t VALUES (1);", b"INSERT INTO t VALUES (2);  \n", b"INSERT INTO t VALUES (3) -- three\n"] {
        c.import_statement(sql).await.unwrap_or_else(|e| panic!("{}: {e}", String::from_utf8_lossy(sql)));
    }
    for sql in
        [&b"INSERT INTO t VALUES (4); INSERT INTO t VALUES (5)"[..], b"INSERT INTO t VALUES (6);x", b"INSERT INTO t VALUES (7); /* */ DELETE FROM t"]
    {
        assert!(c.import_statement(sql).await.is_err(), "{}", String::from_utf8_lossy(sql));
    }
    assert_eq!(text(&c, "SELECT group_concat(a) FROM (SELECT a FROM t ORDER BY a)").await, "1,2,3");
    let done = c.import_statement(b"UPDATE t SET a = a + 10").await.unwrap();
    assert_eq!(done.rows_affected, Some(3));
}

#[tokio::test]
async fn pg_and_sqlite_refuse_non_utf8() {
    let (_f, c) = Fresh::new().await;
    let e = c.import_statement(b"SELECT '\xff\xfe'").await.unwrap_err();
    assert!(e.to_string().contains("UTF-8"), "{e}");
}

#[tokio::test]
async fn cancel_stops_a_running_import_statement() {
    let (_f, c) = Fresh::new().await;
    let canceller = c.canceller();
    let running = {
        let c = c.clone();
        tokio::spawn(
            async move { c.import_statement(b"WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT count(*) FROM n").await },
        )
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let at = Instant::now();
    canceller.cancel().await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(10), running).await.expect("the statement ended").unwrap();
    assert!(matches!(ended, Err(DbError::Cancelled)), "{ended:?}");
    assert!(at.elapsed() < Duration::from_secs(5));
    assert_eq!(text(&c, "SELECT 1").await, "1", "the connection goes on");
}

#[tokio::test]
async fn close_rolls_back_its_transaction_and_frees_the_file() {
    let (f, c) = Fresh::new().await;
    c.import_statement(b"CREATE TABLE kept (a)").await.unwrap();
    c.import_statement(b"BEGIN IMMEDIATE").await.unwrap();
    c.import_statement(b"INSERT INTO kept VALUES (1)").await.unwrap();
    c.close().await;
    assert!(c.is_closed());
    assert_eq!(c.run_untyped("SELECT 1", QUERY_LIMITS).await.unwrap_err(), DbError::ConnectionLost);
    // Another connection to the file sees no row and can write: no lock is left on it.
    let cfg = config(&f.0);
    let t = Target { config: &cfg, password: None, tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: None };
    let second = connect(t).await.unwrap();
    assert_eq!(text(&second, "SELECT count(*) FROM kept").await, "0");
    second.import_statement(b"INSERT INTO kept VALUES (2)").await.unwrap();
}
