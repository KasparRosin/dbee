//! Streaming tests (`Connection::stream`) against every Postgres server in `db.servers`
//! (`cargo xtask testdb up`), one of them through the test sshd. The large results are generated
//! by the query itself; the one test that writes uses a `scratch` table of its own and drops it.
//!
//! Postgres streams through a cursor in a transaction: between two `FETCH`es the server runs
//! nothing, so where MySQL's tests watch the processlist's `COMMAND`, these watch
//! `pg_stat_activity`'s `state` and `query`.
//!
//! Safety: the tunnel is opened with an `SshEnv` over a throwaway home from `temp_home` and no
//! agent, so the real `~/.ssh` and SSH agent are never touched.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dbee_config::{ConnectionConfig, SshAuth, SshConfig, SslMode};
use dbee_core::{Cell, Column, ResultSet};
use dbee_driver::transfer::{BATCH_BYTES, BATCH_ROWS, BATCHES_IN_FLIGHT, RowsMsg, RowsOut, StreamEnd, row_cost};
use dbee_driver::{Connection, DbError, Purpose, QUERY_LIMITS, Target, TransactionState};
use dbee_pg::{PgConnection, connect};
use dbee_ssh::{AgentSource, SshEnv, SshSecrets, Tunnel};
use dbee_testkit::{Kind, Server, TestDb, require_testdb, temp_home, unique};
use tokio::sync::mpsc::Receiver;

fn postgres(db: &TestDb) -> impl Iterator<Item = &Server> {
    db.servers_of(&[Kind::Postgres])
}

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

async fn open_as(c: &ConnectionConfig, db: &TestDb, purpose: Purpose, tunnel: Option<Arc<Tunnel>>) -> Arc<PgConnection> {
    let target = Target { config: c, password: Some(&db.password), tunnel, purpose, create_file: false, allowed_dirs: None };
    Arc::new(connect(target).await.unwrap_or_else(|e| panic!("connect to {} failed: {e}", c.host)))
}

/// A transfer connection, as an export opens it.
async fn open(s: &Server, db: &TestDb) -> Arc<PgConnection> {
    open_as(&config(s), db, Purpose::Transfer, None).await
}

/// 100,000 rows of about 1 KB: 100 MB, far more than any socket buffer holds.
const HUNDRED_MEGABYTES: &str = "SELECT n, repeat('x', 1000) AS pad FROM generate_series(0, 99999) AS n";

/// Everything a stream sent, after it ended, with how it ended.
struct Got {
    columns: Option<Vec<Column>>,
    batches: Vec<Vec<Vec<Cell>>>,
    /// A message after the first that was columns, or a first that was not.
    out_of_order: bool,
    end: Result<StreamEnd, DbError>,
}

impl Got {
    fn new() -> Got {
        Got { columns: None, batches: Vec::new(), out_of_order: false, end: Err(DbError::Other("not ended".into())) }
    }

    fn rows(&self) -> Vec<Vec<Cell>> {
        self.batches.iter().flatten().cloned().collect()
    }
}

async fn drain(rx: &mut Receiver<RowsMsg>, got: &mut Got) {
    while let Some(msg) = rx.recv().await {
        match msg {
            RowsMsg::Columns(c) if got.columns.is_none() && got.batches.is_empty() => got.columns = Some(c),
            RowsMsg::Batch(b) if got.columns.is_some() => got.batches.push(b),
            _ => got.out_of_order = true,
        }
    }
}

/// Streams `sql` on `c` with a reader that takes everything as it comes.
async fn stream(c: &PgConnection, sql: &str) -> Got {
    let (out, mut rx) = RowsOut::channel();
    let mut got = Got::new();
    let (end, ()) = tokio::join!(Connection::stream(c, sql, out), drain(&mut rx, &mut got));
    got.end = end;
    got
}

async fn ok(c: &PgConnection, sql: &str) -> ResultSet {
    Connection::run(c, sql, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// What a batch holds, as the byte caps count it.
fn batch_cost(batch: &[Vec<Cell>]) -> usize {
    batch.iter().map(|row| row_cost(row.iter().map(|c| c.as_ref().map(String::len)))).sum()
}

/// The stream's columns and rows are the run's, for the same query.
async fn same_as_the_run(c: &PgConnection, sql: &str, name: &str) -> Got {
    let got = stream(c, sql).await;
    let run = ok(c, sql).await;
    assert!(run.complete, "{name}: the run kept every row");
    assert_eq!(got.end, Ok(StreamEnd { rows: run.rows.len() as u64 }), "{name}: {sql}");
    assert!(!got.out_of_order, "{name}: columns first, then batches");
    assert_eq!(got.columns.as_ref(), Some(&run.columns), "{name}: {sql}");
    assert!(got.rows() == run.rows, "{name}: the rows differ for {sql}");
    got
}

/// The connection is in step, has no transaction of the stream's left open, and goes on.
async fn goes_on(c: &PgConnection, name: &str) {
    assert!(!c.is_closed(), "{name}: closed");
    assert_eq!(Connection::transaction(c).await, TransactionState::Idle, "{name}: a transaction was left open");
    assert_eq!(c.scalar_u64_text("SELECT 7").await, 7, "{name}");
}

trait Scalar {
    async fn scalar_u64_text(&self, sql: &str) -> u64;
}

impl Scalar for PgConnection {
    async fn scalar_u64_text(&self, sql: &str) -> u64 {
        Connection::scalar_u64(self, sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"))
    }
}

#[tokio::test]
async fn stream_sends_columns_then_batches() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let got = same_as_the_run(&c, "SELECT id, payload FROM shop.big_rows ORDER BY id LIMIT 2500", &s.name).await;
        let names: Vec<&str> = got.columns.iter().flatten().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "payload"], "{}", s.name);
        let types: Vec<&str> = got.columns.iter().flatten().map(|c| c.base_type.as_str()).collect();
        assert_eq!(types, ["int4", "text"], "{}: typed as a run types them", s.name);
        let sizes: Vec<usize> = got.batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, [BATCH_ROWS, BATCH_ROWS, 500], "{}", s.name);
        // No rows: the columns, and no batch.
        let none = same_as_the_run(&c, "SELECT id, payload FROM shop.big_rows WHERE id < 0", &s.name).await;
        assert!(none.columns.is_some() && none.batches.is_empty(), "{}", s.name);
        // Exactly a batch's rows: one batch, and no empty one after it.
        let exact = same_as_the_run(&c, "SELECT n FROM generate_series(1, 1000) AS n", &s.name).await;
        assert_eq!(exact.batches.len(), 1, "{}", s.name);
        goes_on(&c, &s.name).await;
    }
}

#[tokio::test]
async fn stream_values_are_the_runs() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        same_as_the_run(&c, "SELECT * FROM shop.all_types ORDER BY id", &s.name).await;
        // NULLs, empty text and bytea, bytes, JSON, a large value, exact numbers.
        let sql = "SELECT NULL::text z, ''::text e, ''::bytea eb, '\\x00ff10'::bytea b, '{\"b\":1,\"a\":[1,2]}'::jsonb j, \
                   '{\"b\":1,  \"a\":2}'::json js, repeat('é', 300000) big, 1.50::numeric(10,2) d, 1e400::numeric huge, \
                   'NaN'::float8 nan, true t";
        same_as_the_run(&c, sql, &s.name).await;
        let wide: Vec<String> = (0..1600).map(|i| format!("{i} c{i}")).collect();
        same_as_the_run(&c, &format!("SELECT {}", wide.join(", ")), &s.name).await;
        let nulls: Vec<String> = (0..1000).map(|i| format!("NULL c{i}")).collect();
        same_as_the_run(&c, &format!("SELECT n, {} FROM generate_series(1, 1000) AS n", nulls.join(", ")), &s.name).await;
        goes_on(&c, &s.name).await;
    }
}

#[tokio::test]
async fn stream_batches_respect_rows_and_bytes() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        // Rows of 100 KB: a batch is full by its bytes long before its rows.
        let got = same_as_the_run(&c, "SELECT n, repeat('x', 100000) pad FROM generate_series(0, 299) AS n", &s.name).await;
        let rows = got.rows();
        assert_eq!(rows.len(), 300, "{}", s.name);
        let mut at = 0;
        for (i, batch) in got.batches.iter().enumerate() {
            assert!(batch.len() <= BATCH_ROWS && batch_cost(batch) <= BATCH_BYTES, "{}: batch {i}", s.name);
            at += batch.len();
            // Each batch but the last is full: the next row would not have fitted.
            if let Some(next) = rows.get(at) {
                assert!(batch_cost(batch) + batch_cost(std::slice::from_ref(next)) > BATCH_BYTES, "{}: batch {i} could hold more", s.name);
            }
        }
        // A row larger than a batch (3 MB of bytes, 6 MB as hex) is a batch of its own.
        let got = same_as_the_run(&c, "SELECT n, decode(repeat('79', 3000000), 'hex') b FROM generate_series(0, 2) AS n", &s.name).await;
        let sizes: Vec<usize> = got.batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, [1, 1, 1], "{}", s.name);
        assert!(got.batches.iter().all(|b| batch_cost(b) > BATCH_BYTES), "{}", s.name);
        goes_on(&c, &s.name).await;
    }
}

/// The per-row cap, set low: the rows before the large one come, then the stream ends in the
/// cap's error, and the connection goes on.
#[tokio::test]
async fn stream_refuses_a_row_over_the_cap() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let sql = "SELECT n, CASE WHEN n = 2500 THEN repeat('x', 20000) ELSE 'small' END v FROM generate_series(1, 3000) AS n";
        let (out, mut rx) = RowsOut::channel();
        let mut got = Got::new();
        let (end, ()) = tokio::join!(dbee_pg::stream::stream_capped(&c, sql, out, 10_000), drain(&mut rx, &mut got));
        let e = end.unwrap_err();
        assert!(matches!(&e, DbError::Other(m) if m.contains("more than 9 KiB")), "{}: {e:?}", s.name);
        assert_eq!(got.rows().len(), 2000, "{}: the full batches before the large row came", s.name);
        goes_on(&c, &s.name).await;
    }
}

/// The backend `pid`'s state and the start of its statement, as `watcher` sees them:
/// `active FETCH` while a fetch runs, `idle in transaction FETCH` between two, `idle …` once the
/// stream's transaction ended; `None` once the connection is gone.
async fn activity_of(watcher: &PgConnection, pid: u64) -> Option<String> {
    let r = ok(watcher, &format!("SELECT state || ' ' || left(query, 5) FROM pg_stat_activity WHERE pid = {pid}")).await;
    r.rows.first().and_then(|row| row.first().cloned().flatten())
}

/// Waits until the reader `rx` holds every message the channel takes: the driver can send no more.
async fn until_full(rx: &Receiver<RowsMsg>, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while rx.len() < BATCHES_IN_FLIGHT {
        assert!(Instant::now() < deadline, "{name}: the stream never filled the channel");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// While the reader is behind, the server is inside the stream's cursor: running a `FETCH`
/// (blocked on its socket) or between two, the transaction open; never past the result's end.
fn held_back(activity: Option<&str>) -> bool {
    matches!(activity, Some("active FETCH" | "idle in transaction FETCH"))
}

#[tokio::test]
async fn stream_waits_while_the_reader_is_behind() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let watcher = open_as(&config(s), db, Purpose::Browse, None).await;
        let pid = c.scalar_u64_text("SELECT pg_backend_pid()").await;
        let (out, mut rx) = RowsOut::channel();
        let streaming = tokio::spawn({
            let c = Arc::clone(&c);
            async move { Connection::stream(&*c, HUNDRED_MEGABYTES, out).await }
        });
        // The reader takes nothing: the channel fills, then the driver neither reads the socket
        // nor sends the next FETCH, so the cursor stays where it is.
        until_full(&rx, &s.name).await;
        let activity = activity_of(&watcher, pid).await;
        assert!(held_back(activity.as_deref()), "{}: the server was not held back: {activity:?}", s.name);
        assert_eq!(rx.len(), BATCHES_IN_FLIGHT, "{}", s.name);
        assert!(!streaming.is_finished(), "{}", s.name);
        // The reader catches up: every row comes, in order.
        let mut got = Got::new();
        drain(&mut rx, &mut got).await;
        assert_eq!(streaming.await.unwrap(), Ok(StreamEnd { rows: 100_000 }), "{}", s.name);
        let rows = got.rows();
        assert!(!got.out_of_order && rows.len() == 100_000, "{}", s.name);
        let ns: Vec<u64> = rows.iter().map(|r| r[0].as_deref().unwrap().parse().unwrap()).collect();
        assert!(ns.iter().copied().eq(0..100_000), "{}: rows lost, doubled or out of order", s.name);
        assert!(activity_of(&watcher, pid).await.is_some_and(|a| a.starts_with("idle ")), "{}", s.name);
        goes_on(&c, &s.name).await;
    }
}

#[tokio::test]
async fn stream_cancel_stops_the_statement() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let watcher = open_as(&config(s), db, Purpose::Browse, None).await;
        let pid = c.scalar_u64_text("SELECT pg_backend_pid()").await;
        let (out, mut rx) = RowsOut::channel();
        let streaming = tokio::spawn({
            let c = Arc::clone(&c);
            async move { Connection::stream(&*c, HUNDRED_MEGABYTES, out).await }
        });
        until_full(&rx, &s.name).await;
        // The cancel comes while the driver waits for the reader, maybe between two FETCHes, when
        // no statement runs on the server: the stream still stops, before its next FETCH.
        Connection::canceller(&*c).cancel().await.unwrap();
        let mut got = Got::new();
        drain(&mut rx, &mut got).await;
        let e = tokio::time::timeout(Duration::from_secs(30), streaming).await.expect("the stream did not stop").unwrap().unwrap_err();
        assert!(e.is_interrupted() || e == DbError::Cancelled, "{}: {e:?}", s.name);
        assert!(got.rows().len() < 100_000, "{}: every row came", s.name);
        assert!(activity_of(&watcher, pid).await.is_some_and(|a| a.starts_with("idle ")), "{}", s.name);
        goes_on(&c, &s.name).await;
        // A later stream is not stopped by that cancel.
        let again = stream(&c, "SELECT n FROM generate_series(1, 3000) AS n").await;
        assert_eq!(again.end, Ok(StreamEnd { rows: 3000 }), "{}", s.name);
    }
}

#[tokio::test]
async fn stream_ends_when_the_reader_goes_away() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let watcher = open_as(&config(s), db, Purpose::Browse, None).await;
        let pid = c.scalar_u64_text("SELECT pg_backend_pid()").await;
        let (out, rx) = RowsOut::channel();
        let streaming = tokio::spawn({
            let c = Arc::clone(&c);
            async move { Connection::stream(&*c, HUNDRED_MEGABYTES, out).await }
        });
        until_full(&rx, &s.name).await;
        drop(rx);
        let end = tokio::time::timeout(Duration::from_secs(30), streaming).await.expect("the stream went on").unwrap();
        assert_eq!(end, Err(DbError::Cancelled), "{}", s.name);
        // Unlike MySQL's, the rest of the result is not on the wire: the cursor is closed with its
        // transaction, and the connection goes on.
        assert!(activity_of(&watcher, pid).await.is_some_and(|a| a.starts_with("idle ")), "{}", s.name);
        goes_on(&c, &s.name).await;
    }
}

/// A stream whose future is dropped half-way leaves its cursor and transaction open: the
/// connection says it is closed, and dropping it ends the session on the server.
#[tokio::test]
async fn a_dropped_stream_closes_the_connection() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let watcher = open_as(&config(s), db, Purpose::Browse, None).await;
        let pid = c.scalar_u64_text("SELECT pg_backend_pid()").await;
        let (out, rx) = RowsOut::channel();
        let streaming = tokio::spawn({
            let c = Arc::clone(&c);
            async move { Connection::stream(&*c, HUNDRED_MEGABYTES, out).await }
        });
        until_full(&rx, &s.name).await;
        streaming.abort();
        assert!(streaming.await.unwrap_err().is_cancelled());
        assert!(c.is_closed(), "{}", s.name);
        assert_eq!(Connection::run(&*c, "SELECT 1", QUERY_LIMITS).await.unwrap_err(), DbError::ConnectionLost, "{}", s.name);
        drop(rx);
        drop(c);
        let deadline = Instant::now() + Duration::from_secs(30);
        while activity_of(&watcher, pid).await.is_some() {
            assert!(Instant::now() < deadline, "{}: the server kept the session", s.name);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn stream_refuses_two_statements() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        for sql in ["SELECT 1; SELECT 2", "", "  ;  ", "-- nothing"] {
            let got = stream(&c, sql).await;
            assert!(matches!(&got.end, Err(DbError::Other(_))), "{}: {sql:?}: {:?}", s.name, got.end);
            assert!(got.columns.is_none() && got.batches.is_empty(), "{}: {sql:?}", s.name);
        }
        // One statement with its own `;` and comments is one.
        let one = stream(&c, "/* first */ SELECT 1 AS a; -- done").await;
        assert_eq!(one.end, Ok(StreamEnd { rows: 1 }), "{}", s.name);
        goes_on(&c, &s.name).await;
    }
}

#[tokio::test]
async fn stream_error_in_the_middle_of_a_result() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        // Row 5000 divides by zero: the server fails after the result began, in a later FETCH.
        let sql = "SELECT n, CASE WHEN n = 5000 THEN 1 / (n - 5000) ELSE n END v FROM generate_series(1, 10000) AS n";
        let got = stream(&c, sql).await;
        let run = Connection::run(&*c, sql, QUERY_LIMITS).await;
        let (Err(DbError::Server(streamed)), Err(DbError::Server(ran))) = (&got.end, &run) else { panic!("{}: {:?} {run:?}", s.name, got.end) };
        assert_eq!(streamed.code, ran.code, "{}", s.name);
        assert!(got.columns.is_some() && got.rows().len() >= 1000, "{}: the error came before the result began", s.name);
        goes_on(&c, &s.name).await;
    }
}

#[tokio::test]
async fn stream_through_the_sshd() {
    let db = require_testdb!();
    let home = temp_home(None, Some(&db.sshd.known_hosts_line));
    let ssh = SshConfig {
        host: "127.0.0.1".into(),
        port: db.sshd.port,
        user: db.sshd.user.clone(),
        auth: SshAuth::Key { path: Some(db.keys.plain.clone()) },
        ..SshConfig::default()
    };
    let env = SshEnv { ssh_dir: Some(home.ssh_dir()), agent: AgentSource::None };
    let t = Arc::new(Tunnel::open(&ssh, &env, &SshSecrets::default(), None).await.unwrap());
    let s = postgres(db).find(|s| s.name == "pgnew").expect("pgnew");
    let c = ConnectionConfig { host: s.name.clone(), port: s.service_port, ssh: Some(ssh.clone()), ..config(s) };
    let conn = open_as(&c, db, Purpose::Transfer, Some(Arc::clone(&t))).await;
    let got = same_as_the_run(&conn, "SELECT id, payload FROM shop.big_rows ORDER BY id LIMIT 5000", &s.name).await;
    assert_eq!(got.batches.len(), 5);
    // Backpressure holds the server through the tunnel too.
    let watcher = open_as(&config(s), db, Purpose::Browse, None).await;
    let pid = conn.scalar_u64_text("SELECT pg_backend_pid()").await;
    let (out, mut rx) = RowsOut::channel();
    let streaming = tokio::spawn({
        let conn = Arc::clone(&conn);
        async move { Connection::stream(&*conn, HUNDRED_MEGABYTES, out).await }
    });
    until_full(&rx, &s.name).await;
    let activity = activity_of(&watcher, pid).await;
    assert!(held_back(activity.as_deref()), "the server was not held back through the tunnel: {activity:?}");
    let mut got = Got::new();
    drain(&mut rx, &mut got).await;
    assert_eq!(streaming.await.unwrap(), Ok(StreamEnd { rows: 100_000 }));
    // A cancel through the tunnel stops a stream too.
    let (out, mut rx) = RowsOut::channel();
    let streaming = tokio::spawn({
        let conn = Arc::clone(&conn);
        async move { Connection::stream(&*conn, HUNDRED_MEGABYTES, out).await }
    });
    until_full(&rx, &s.name).await;
    Connection::canceller(&*conn).cancel().await.unwrap();
    let mut got = Got::new();
    drain(&mut rx, &mut got).await;
    let e = streaming.await.unwrap().unwrap_err();
    assert!(e.is_interrupted() || e == DbError::Cancelled, "{e:?}");
    goes_on(&conn, &s.name).await;
    drop(conn);
    t.close().await;
}

/// The stream runs in the session's transaction when one is open, sees its uncommitted rows, and
/// leaves it open (its cursor closed); it opens and ends a transaction of its own otherwise.
#[tokio::test]
async fn pg_stream_inside_an_open_transaction() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        ok(&c, "BEGIN").await;
        ok(&c, "CREATE TEMP TABLE stream_seen AS SELECT n FROM generate_series(1, 1500) AS n").await;
        let got = same_as_the_run(&c, "SELECT n FROM stream_seen ORDER BY n", &s.name).await;
        assert_eq!(got.rows().len(), 1500, "{}", s.name);
        assert_eq!(Connection::transaction(&*c).await, TransactionState::Open, "{}: the user's transaction stays open", s.name);
        assert_eq!(c.scalar_u64_text("SELECT count(*) FROM pg_cursors").await, 0, "{}: the cursor was closed", s.name);
        assert_eq!(c.scalar_u64_text("SELECT count(*) FROM stream_seen").await, 1500, "{}", s.name);
        // A reader that goes away inside the user's transaction: the cursor closes, the
        // transaction stays.
        let (out, rx) = RowsOut::channel();
        drop(rx);
        assert_eq!(Connection::stream(&*c, "SELECT n FROM stream_seen", out).await, Err(DbError::Cancelled), "{}", s.name);
        assert_eq!(Connection::transaction(&*c).await, TransactionState::Open, "{}", s.name);
        assert_eq!(c.scalar_u64_text("SELECT count(*) FROM pg_cursors").await, 0, "{}", s.name);
        // An error in it fails the user's transaction, as any statement's would.
        assert!(stream(&c, "SELECT 1 / 0").await.end.is_err(), "{}", s.name);
        assert_eq!(Connection::transaction(&*c).await, TransactionState::Failed, "{}", s.name);
        ok(&c, "ROLLBACK").await;
        // With none open, the stream's own transaction is read-only and ended at the end.
        let got = stream(&c, "SELECT current_setting('transaction_read_only') AS ro").await;
        assert_eq!(got.rows(), [[Some("on".to_owned())]], "{}", s.name);
        goes_on(&c, &s.name).await;
    }
}

/// A `WITH` whose main statement writes, or that holds a writing statement, is never streamed,
/// and nothing is written; a row lock is refused by the stream's read-only transaction.
/// Drops table `.1` on server `.0` when the test ends, also when it fails.
struct Dropped<'a>(&'a Server, String);

impl Drop for Dropped<'_> {
    fn drop(&mut self) {
        let _ = dbee_testkit::sql(self.0, &format!("DROP TABLE IF EXISTS {}", self.1));
    }
}

#[tokio::test]
async fn pg_stream_refuses_a_writing_with() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let table = format!("scratch.{}", unique("stream_w"));
        let _drop = Dropped(s, table.clone());
        ok(&c, &format!("DROP TABLE IF EXISTS {table}; CREATE TABLE {table} (n int); INSERT INTO {table} VALUES (1), (2), (3)")).await;
        for sql in [
            format!("WITH gone AS (DELETE FROM {table} RETURNING n) SELECT n FROM gone"),
            format!("WITH x AS (SELECT 4 AS n) INSERT INTO {table} SELECT n FROM x RETURNING n"),
            format!("WITH x AS (SELECT 1) UPDATE {table} SET n = n + 10 RETURNING n"),
            format!("SELECT n FROM {table} FOR UPDATE"),
        ] {
            let got = stream(&c, &sql).await;
            assert!(got.end.is_err() && got.columns.is_none(), "{}: {sql}: {:?}", s.name, got.end);
            goes_on(&c, &s.name).await;
        }
        assert_eq!(ok(&c, &format!("SELECT n FROM {table} ORDER BY n")).await.rows, [[Some("1".to_owned())], [Some("2".into())], [Some("3".into())]]);
        ok(&c, &format!("DROP TABLE {table}")).await;
    }
}

/// Only `SELECT`, `VALUES`, `TABLE` and a `WITH` whose main statement is a `SELECT` are streamed;
/// anything else is refused before it is sent.
#[tokio::test]
async fn pg_streams_only_select_values_table_with_select() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        for (sql, rows) in [
            ("SELECT 1 AS a UNION ALL SELECT 2", 2),
            ("select 1", 1),
            ("VALUES (1, 'a'), (2, 'b')", 2),
            ("TABLE shop.big_rows", 1_000_000),
            ("WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 5) SELECT n FROM t", 5),
            ("WITH a AS MATERIALIZED (SELECT 1 AS x), b AS (SELECT 2 AS y) SELECT * FROM a, b", 1),
            ("(SELECT 1) UNION (SELECT 2)", 2),
            ("-- why\n/* note */ SELECT 3", 1),
        ] {
            let got = stream(&c, sql).await;
            assert_eq!(got.end, Ok(StreamEnd { rows }), "{}: {sql}", s.name);
        }
        for sql in [
            "SHOW server_version",
            "EXPLAIN SELECT 1",
            "SET work_mem = '8MB'",
            "INSERT INTO scratch.never_made VALUES (1) RETURNING 1",
            "CALL nothing()",
            "FETCH ALL FROM nothing",
            "DECLARE c CURSOR FOR SELECT 1",
            "COPY (SELECT 1) TO STDOUT",
        ] {
            let got = stream(&c, sql).await;
            assert!(matches!(&got.end, Err(DbError::Other(m)) if m.contains("SELECT")), "{}: {sql}: {:?}", s.name, got.end);
            assert!(got.columns.is_none(), "{}: {sql}", s.name);
            goes_on(&c, &s.name).await;
        }
    }
}

/// This process's resident memory now and its peak since the last reset, in KiB (Linux).
fn memory_kib() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let field = |name: &str| {
        let line = status.lines().find(|l| l.starts_with(name)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap()
    };
    (field("VmRSS:"), field("VmHWM:"))
}

/// Streams `shop.big_rows` (1,000,000 rows) to a reader that drops each batch, as a writer would
/// after writing it, and prints the rows per second and how far the process's peak memory rose
/// above where it stood (`VmHWM` reset through `clear_refs`). Run alone:
/// `cargo test --workspace --test stream -- --ignored --exact pg_stream_million_rows_rate_and_memory --nocapture`.
#[tokio::test]
#[ignore = "timing: a measurement, run by hand"]
async fn pg_stream_million_rows_rate_and_memory() {
    let db = require_testdb!();
    for s in postgres(db) {
        let c = open(s, db).await;
        let total = c.scalar_u64_text("SELECT count(*) FROM shop.big_rows").await;
        std::fs::write("/proc/self/clear_refs", "5").unwrap();
        let (before, _) = memory_kib();
        let (out, mut rx) = RowsOut::channel();
        let started = Instant::now();
        let reading = async {
            let mut rows = 0u64;
            while let Some(msg) = rx.recv().await {
                if let RowsMsg::Batch(b) = msg {
                    rows += b.len() as u64;
                }
            }
            rows
        };
        let (end, rows) = tokio::join!(Connection::stream(&*c, "SELECT id, payload FROM shop.big_rows", out), reading);
        let took = started.elapsed();
        let (after, peak) = memory_kib();
        assert_eq!((end, rows), (Ok(StreamEnd { rows: total }), total));
        println!(
            "{}: {rows} rows in {:.2} s, {:.0} rows/s; RSS {before} KiB before, {after} KiB after, peak {peak} KiB (+{} KiB)",
            s.name,
            took.as_secs_f64(),
            rows as f64 / took.as_secs_f64(),
            peak.saturating_sub(before),
        );
    }
}
