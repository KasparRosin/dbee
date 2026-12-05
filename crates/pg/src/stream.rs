//! Streaming one statement's rows (`Connection::stream`, arch §2.1) through a cursor:
//! `DECLARE dbee_export NO SCROLL CURSOR FOR <statement>`, then `FETCH FORWARD` until the rows end,
//! each fetch read as the batches go out.
//!
//! The server works only inside a `FETCH`; between two it runs nothing. While the reader is
//! behind, the driver neither reads the socket (tokio-postgres hands a response on through a
//! channel of one, so its connection task stops reading too and TCP holds the server inside its
//! `FETCH`) nor sends the next `FETCH`. A cancel asked between two fetches, when no statement
//! runs that the server could interrupt, ends the stream before the next one
//! ([`Canceller::asked`](crate::Canceller)).
//!
//! What each existing protection became: the query runner's row and byte caps per result (a
//! stream has no end to cap) became the per-row cap of [`Batcher`] ([`STREAM_ROW_BYTES`], checked
//! from the row's lengths before its text is copied; the row itself is already in memory, as
//! tokio-postgres reads a message whole) and the batches' bounds; [`MAX_COLUMNS`] holds as in a
//! run; text that is not UTF-8 is refused as in a run; the read-only guard and the statements
//! dbee refuses run around it as around a run ([`guard`]).

use dbee_driver::transfer::{BATCH_BYTES, BATCH_ROWS, Batcher, RowsMsg, RowsOut, STREAM_ROW_BYTES, StreamEnd, row_cost};
use dbee_driver::{DbError, TransactionState};
use dbee_sql::Dialect;
use dbee_sql::lexer::{TokenKind, statements, tokenize};
use futures_util::StreamExt;
use tokio_postgres::SimpleQueryMessage;

use crate::query::{MAX_COLUMNS, describe_locked};
use crate::{PgConnection, guard};

/// The cursor's name. One stream runs on a connection at a time.
const CURSOR: &str = "dbee_export";

const ONE_STATEMENT: &str = "exactly one statement can be streamed";

const ONLY_READS: &str = "only a SELECT, VALUES, TABLE, or a WITH whose main statement is a SELECT, can be streamed";

/// Streams `sql`, exactly one statement that reads (`SELECT`, `VALUES`, `TABLE`, or `WITH` whose
/// main statement is one of them; anything else is refused before it is sent), into `out`: its
/// columns, typed as a run types them, then its rows in batches. Runs in the session's
/// transaction when one is open, which it leaves open with the cursor closed; otherwise in a
/// `BEGIN READ ONLY` transaction of its own, rolled back at the end, so a statement that would
/// write (a row lock, a writing function) is refused by the server.
///
/// What it leaves: a server error, a cancel, a reader that went away ([`DbError::Cancelled`]) and
/// a row over the cap all leave the connection usable: the rest of a fetch is read and dropped,
/// and the cursor is closed with its transaction (or on its own inside the user's, unless an
/// error failed that). A stream dropped half-way leaves its cursor and maybe its transaction
/// open: the connection is then closed ([`DbError::ConnectionLost`] from then on), and its
/// session ends on the server once the connection is dropped.
pub async fn stream(conn: &PgConnection, sql: &str, out: RowsOut) -> Result<StreamEnd, DbError> {
    stream_capped(conn, sql, out, STREAM_ROW_BYTES).await
}

/// [`stream`], with each row capped at `row_cap` bytes as [`row_cost`] counts them; the tests set
/// it low.
pub async fn stream_capped(conn: &PgConnection, sql: &str, out: RowsOut, row_cap: usize) -> Result<StreamEnd, DbError> {
    let statement = streamable(sql)?;
    let _guard = conn.lock().await?;
    guard::before(conn, sql).await?;
    let asked = conn.canceller().asked();
    let own = conn.transaction().await == TransactionState::Idle;
    let closes = Closes(Some(conn));
    let mut declared = false;
    let ran = fetch_all(conn, statement, &out, row_cap, asked, own, &mut declared).await;
    drop(out);
    let ended = end(conn, own, declared, ran).await;
    closes.disarm();
    guard::after(conn, ended).await
}

/// Marks the connection closed when dropped before [`Closes::disarm`]: a stream dropped half-way
/// leaves its cursor, and maybe its own transaction, open.
struct Closes<'a>(Option<&'a PgConnection>);

impl Closes<'_> {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for Closes<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.0 {
            conn.mark_closed();
        }
    }
}

/// The transaction's start, the cursor, and every fetch.
async fn fetch_all(
    conn: &PgConnection,
    statement: &str,
    out: &RowsOut,
    row_cap: usize,
    asked: u64,
    own: bool,
    declared: &mut bool,
) -> Result<StreamEnd, DbError> {
    let client = conn.client();
    if own {
        client.batch_execute("BEGIN READ ONLY").await.map_err(|e| conn.error(&e))?;
    }
    // Prepared first, so a syntax error points into the statement as the user wrote it.
    let mut columns = Some(describe_locked(conn, statement).await?);
    client.batch_execute(&format!("DECLARE {CURSOR} NO SCROLL CURSOR FOR {statement}")).await.map_err(|e| conn.error(&e))?;
    *declared = true;
    let mut batcher = Batcher::with_row_cap(row_cap);
    loop {
        if conn.canceller().asked() != asked {
            return Err(DbError::Cancelled);
        }
        let want = fetch_size(batcher.largest());
        let fetch = client.simple_query_raw(&format!("FETCH FORWARD {want} FROM {CURSOR}")).await.map_err(|e| conn.error(&e))?;
        let mut fetch = std::pin::pin!(fetch);
        let mut got: usize = 0;
        while let Some(message) = fetch.next().await {
            match message.map_err(|e| conn.error(&e))? {
                SimpleQueryMessage::RowDescription(described) => {
                    if described.len() > MAX_COLUMNS {
                        return Err(DbError::Other(format!("the server sent a result of {} columns, more than {MAX_COLUMNS}", described.len())));
                    }
                    if let Some(columns) = columns.take() {
                        if columns.len() != described.len() {
                            return Err(DbError::Other("the result's columns changed between its description and its rows".into()));
                        }
                        out.send(RowsMsg::Columns(columns)).await?;
                    }
                }
                SimpleQueryMessage::Row(row) => {
                    got = got.saturating_add(1);
                    let not_utf8 = |_| DbError::Other("the server sent a value that is not valid UTF-8".into());
                    let lens = (0..row.len()).map(|i| row.try_get(i).map(|v| v.map(str::len))).collect::<Result<Vec<_>, _>>().map_err(not_utf8)?;
                    let cost = row_cost(lens);
                    batcher.admit(cost)?;
                    let cells =
                        (0..row.len()).map(|i| row.try_get(i).map(|v| v.map(str::to_owned))).collect::<Result<Vec<_>, _>>().map_err(not_utf8)?;
                    if let Some(full) = batcher.push(cells, cost) {
                        out.send(RowsMsg::Batch(full)).await?;
                    }
                }
                _ => {}
            }
        }
        if got < want {
            break;
        }
    }
    if let Some(rest) = batcher.rest() {
        out.send(RowsMsg::Batch(rest)).await?;
    }
    Ok(StreamEnd { rows: batcher.rows() })
}

/// How many rows the next `FETCH` asks for: a batch's rows, or fewer once rows are large, so that
/// one fetch is about one batch's bytes and a stream that ends early leaves little to drop.
fn fetch_size(largest: usize) -> usize {
    (BATCH_BYTES / largest.max(1)).clamp(1, BATCH_ROWS)
}

/// Ends what the stream opened: its own transaction rolled back, or its cursor closed inside the
/// user's (one an error failed keeps it until the user's ROLLBACK). When that fails the
/// connection is closed. The stream's own error comes first.
async fn end(conn: &PgConnection, own: bool, declared: bool, ran: Result<StreamEnd, DbError>) -> Result<StreamEnd, DbError> {
    if ran.as_ref().err() == Some(&DbError::ConnectionLost) {
        return ran;
    }
    let close = if own {
        Some("ROLLBACK".to_owned())
    } else if declared && conn.transaction().await == TransactionState::Open {
        Some(format!("CLOSE {CURSOR}"))
    } else {
        None
    };
    let Some(close) = close else { return ran };
    match conn.client().batch_execute(&close).await {
        Ok(()) => ran,
        Err(e) => {
            let e = conn.error(&e);
            conn.mark_closed();
            ran.and(Err(e))
        }
    }
}

/// The one statement of `sql`, when it reads: `SELECT`, `VALUES`, `TABLE`, or `WITH` whose main
/// statement is one of them (arch §2.1, §3.6 Q3), each maybe in parentheses. Anything else is
/// refused; what the server would still let write (a row lock, a writing function) its read-only
/// transaction refuses, or, in the user's transaction, `DECLARE` (no writing `WITH` in a cursor).
fn streamable(sql: &str) -> Result<&str, DbError> {
    let d = Dialect::Postgres;
    let ranges = statements(d, sql);
    let [range] = ranges.as_slice() else { return Err(DbError::Other(ONE_STATEMENT.into())) };
    let text = sql.get(range.clone()).ok_or_else(|| DbError::Other(ONE_STATEMENT.into()))?;
    let tokens = tokenize(d, text);
    let mut words = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .map(|t| text.get(t.range.clone()).unwrap_or_default());
    let reads = |w: &str| ["SELECT", "VALUES", "TABLE"].iter().any(|r| r.eq_ignore_ascii_case(w));
    let mut depth = 0usize;
    let first = words.by_ref().find(|w| {
        let open = *w == "(";
        depth += usize::from(open);
        !open
    });
    let main = match first {
        Some(w) if w.eq_ignore_ascii_case("WITH") => {
            // The main statement: the first statement word at the WITH's own depth, past the
            // common table expressions, which sit in parentheses.
            let at = depth;
            words.find(|w| {
                match *w {
                    "(" => depth += 1,
                    ")" => depth = depth.saturating_sub(1),
                    _ => {}
                }
                depth == at && ["SELECT", "VALUES", "TABLE", "INSERT", "UPDATE", "DELETE", "MERGE"].iter().any(|s| s.eq_ignore_ascii_case(w))
            })
        }
        other => other,
    };
    if main.is_some_and(reads) { Ok(text) } else { Err(DbError::Other(ONLY_READS.into())) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reading_statements_stream() {
        for sql in [
            "SELECT 1",
            "select 1;",
            "  VALUES (1)",
            "TABLE t",
            "(SELECT 1) UNION (SELECT 2)",
            "((VALUES (1)))",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "with recursive t(n) as (select 1 union all select n + 1 from t where n < 3) search depth first by n set o select * from t",
            "WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a",
            "WITH a AS MATERIALIZED (SELECT 1), b AS NOT MATERIALIZED (SELECT 2) VALUES (1)",
            "/* c */ -- d\n SELECT 'INSERT'",
        ] {
            assert!(streamable(sql).is_ok(), "{sql}");
        }
        assert_eq!(streamable(" SELECT 1 ; "), Ok("SELECT 1"));
        for sql in [
            "INSERT INTO t VALUES (1) RETURNING *",
            "WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a",
            "WITH a AS (SELECT 1) UPDATE t SET x = 1",
            "WITH a AS (SELECT 1) DELETE FROM t",
            "WITH a AS (SELECT 1) MERGE INTO t USING a ON true WHEN MATCHED THEN DO NOTHING",
            "WITH a AS (SELECT 1)",
            "WITH",
            "SHOW x",
            "EXPLAIN SELECT 1",
            "FETCH ALL FROM c",
            "COPY (SELECT 1) TO STDOUT",
            "(",
            ")",
            "",
        ] {
            assert!(streamable(sql).is_err(), "{sql}");
        }
        assert_eq!(streamable("SELECT 1; SELECT 2"), Err(DbError::Other(ONE_STATEMENT.into())));
    }

    #[test]
    fn a_fetch_is_about_a_batch() {
        assert_eq!(fetch_size(0), BATCH_ROWS);
        assert_eq!(fetch_size(1_000), BATCH_ROWS);
        assert_eq!(fetch_size(100_000), BATCH_BYTES / 100_000);
        assert_eq!(fetch_size(BATCH_BYTES * 2), 1);
        assert_eq!(fetch_size(usize::MAX), 1);
    }
}
