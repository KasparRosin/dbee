//! A dump file's statements: each sent through the extended protocol as one unnamed
//! Parse/Bind/Execute/Sync, which the server refuses when the text holds more than one command
//! ("cannot insert multiple commands into a prepared statement"), so a text the import's splitter
//! read as one statement and the server as two never runs. Never the simple-query protocol, which
//! runs every command a text holds. COPY data goes through the COPY sub-protocol as it is.

use std::io::Cursor;

use dbee_driver::DbError;
use dbee_driver::transfer::{BytesIn, PIPELINE, StatementDone};
use futures_util::future::join_all;
use futures_util::{SinkExt, StreamExt};
use tokio_postgres::types::{ToSql, Type};

use crate::PgConnection;

fn text(sql: &[u8]) -> Result<&str, DbError> {
    std::str::from_utf8(sql).map_err(|_| DbError::Other("the statement is not UTF-8, which PostgreSQL text must be here".into()))
}

fn writable(conn: &PgConnection) -> Result<(), DbError> {
    if conn.read_only { Err(DbError::Other("a read-only connection takes no import".into())) } else { Ok(()) }
}

/// One statement as one extended-protocol exchange; its rows read and dropped. A query's rows
/// (`SELECT pg_catalog.setval(…)` answers one) are not rows the import changed: its
/// `rows_affected` is `Some(0)`.
async fn one(conn: &PgConnection, sql: &str) -> Result<StatementDone, DbError> {
    let none: [(&(dyn ToSql + Sync), Type); 0] = [];
    let rows = conn.client().query_typed_raw(sql, none).await.map_err(|e| conn.error(&e))?;
    let mut rows = std::pin::pin!(rows);
    while let Some(row) = rows.next().await {
        row.map_err(|e| conn.error(&e))?;
    }
    let changed = if is_query(sql) { Some(0) } else { rows.rows_affected() };
    Ok(StatementDone { rows_affected: changed, no_backslash_escapes: None })
}

/// The statement only reads: its first word, after blanks, comments and opening parentheses, is
/// `SELECT`, `VALUES`, `TABLE` or `SHOW`, whose command tag counts the rows it answers.
fn is_query(sql: &str) -> bool {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, next)| next);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, next)| next);
        } else {
            break;
        }
    }
    let word: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
    ["SELECT", "VALUES", "TABLE", "SHOW"].iter().any(|w| word.eq_ignore_ascii_case(w))
}

/// `Connection::import_statement`.
pub async fn import_statement(conn: &PgConnection, sql: &[u8]) -> Result<StatementDone, DbError> {
    writable(conn)?;
    let sql = text(sql)?;
    let _guard = conn.lock().await?;
    one(conn, sql).await
}

/// `Connection::import_statements`: up to [`PIPELINE`] statements sent before their answers are
/// read, each with its own Sync. Inside a transaction an error aborts it, so the statements after
/// the first failing one fail too; outside one they would still run, which is why an import runs
/// inside its own transaction.
pub async fn import_statements(conn: &PgConnection, sql: &[Vec<u8>]) -> Result<u64, (usize, DbError)> {
    writable(conn).map_err(|e| (0, e))?;
    let _guard = conn.lock().await.map_err(|e| (0, e))?;
    let mut rows = 0u64;
    let mut base = 0usize;
    for chunk in sql.chunks(PIPELINE) {
        let mut texts = Vec::with_capacity(chunk.len());
        let mut bad = None;
        for (i, s) in chunk.iter().enumerate() {
            match text(s) {
                Ok(t) => texts.push(t),
                Err(e) => {
                    bad = Some((base.saturating_add(i), e));
                    break;
                }
            }
        }
        for (i, done) in join_all(texts.iter().map(|t| one(conn, t))).await.into_iter().enumerate() {
            let done = done.map_err(|e| (base.saturating_add(i), e))?;
            rows = rows.saturating_add(done.rows_affected.unwrap_or(0));
        }
        if let Some(bad) = bad {
            return Err(bad);
        }
        base = base.saturating_add(chunk.len());
    }
    Ok(rows)
}

/// `Connection::copy_in`: `sql`, a `COPY … FROM STDIN`, with `data` sent verbatim as its COPY data;
/// the rows copied. Anything that is not a COPY is refused before it is sent. A COPY the server
/// rejects as it starts ends the connection ([`PgConnection::close`]): its error is returned and
/// every later operation fails with `ConnectionLost`.
pub async fn copy_in(conn: &PgConnection, sql: &str, mut data: BytesIn) -> Result<u64, DbError> {
    writable(conn)?;
    let is_copy = sql.trim_start().get(..4).is_some_and(|w| w.eq_ignore_ascii_case("COPY"));
    if !is_copy {
        return Err(DbError::Other("copy_in runs a COPY … FROM STDIN only".into()));
    }
    let _guard = conn.lock().await?;
    // Prepared on its own, so a COPY the server refuses to parse is answered in step.
    let statement = conn.client().prepare(sql).await.map_err(|e| conn.error(&e))?;
    let sink = match conn.client().copy_in::<_, Cursor<Vec<u8>>>(&statement).await {
        Ok(sink) => sink,
        Err(e) => {
            // A COPY the server rejects as it starts (a missing table or column, a permission)
            // has its error and ReadyForQuery read here; tokio-postgres then still sends a
            // CopyFail and a Sync, whose second ReadyForQuery arrives with no request waiting
            // for it, or is read as the next request's answer. The session cannot be trusted
            // from here: it is ended, and the server rolls back what it left open.
            let error = conn.error(&e);
            conn.close();
            return Err(error);
        }
    };
    let mut sink = std::pin::pin!(sink);
    while let Some(chunk) = data.0.recv().await {
        sink.send(Cursor::new(chunk)).await.map_err(|e| conn.error(&e))?;
    }
    sink.as_mut().finish().await.map_err(|e| conn.error(&e))
}

#[cfg(test)]
mod tests {
    use super::is_query;

    /// A dump's `SELECT pg_catalog.setval(…)` and `set_config(…)` are queries, whose answered row is
    /// not a row stored; its INSERT, COPY and DML are not.
    #[test]
    fn a_dumps_selects_are_queries_and_its_inserts_are_not() {
        for sql in [
            "SELECT pg_catalog.setval('public.a_id_seq', 2, true);",
            "SELECT pg_catalog.set_config('search_path', '', false);",
            "  -- set\n/* c */ (select 1)",
            "values (1)",
        ] {
            assert!(is_query(sql), "{sql}");
        }
        for sql in [
            "INSERT INTO public.a VALUES (1);",
            "-- SELECT\nINSERT INTO a VALUES (1)",
            "UPDATE a SET x = 1",
            "CREATE TABLE selected (x int)",
            "SELECTX",
            "",
        ] {
            assert!(!is_query(sql), "{sql}");
        }
    }
}
