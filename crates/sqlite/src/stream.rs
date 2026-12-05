//! Streaming one statement's rows (`Connection::stream`): stepped on the blocking
//! thread, each full batch handed to the reader with a blocking send, so a reader that is behind
//! keeps the next step from running.
//!
//! What each existing protection became: the run's row and byte caps per result became the
//! per-row cap of [`Batcher`] ([`STREAM_ROW_BYTES`], checked from the row's lengths before its
//! text is built: the value itself is already in SQLite's memory, within its own length limit)
//! and the batches' bounds; text with a NUL, a statement with parameters, and names that are not
//! UTF-8 are refused as in a run; the interrupt stops it as it stops a run, also while it waits
//! for the reader.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dbee_driver::DbError;
use dbee_driver::transfer::{Batcher, RowsMsg, RowsOut, STREAM_ROW_BYTES, StreamEnd, row_cost};
use dbee_sql::Dialect;

use crate::connect::{Running, Session, SqliteConnection};
use crate::errors::{self, PARAMETERS};
use crate::query::{Columns, NUL, Reals, cell, describe, interrupted_or, literal};
use crate::values::CellText;

const ONE_STATEMENT: &str = "exactly one statement can be streamed";

const ONLY_READS: &str = "only a statement that reads and returns rows can be streamed";

impl SqliteConnection {
    /// Steps `sql`, exactly one statement that reads (SQLite's own `readonly` test; one that
    /// writes, or returns no rows, is refused before its first step), and streams it into `out`:
    /// its columns, typed as a run types them, then its rows in batches. Runs in the session's
    /// transaction when one is open.
    ///
    /// What it leaves: an error, a cancel (also while it waits for the reader), a reader that went
    /// away ([`DbError::Cancelled`]) and a row over the cap end the statement, and the connection
    /// goes on. A stream dropped half-way stops at its next row or send, and the connection goes
    /// on once it has.
    pub async fn stream(&self, sql: &str, out: RowsOut) -> Result<StreamEnd, DbError> {
        self.stream_capped(sql, out, STREAM_ROW_BYTES).await
    }

    /// [`SqliteConnection::stream`], with each row capped at `row_cap` bytes as [`row_cost`]
    /// counts them; the tests set it low.
    pub async fn stream_capped(&self, sql: &str, out: RowsOut, row_cap: usize) -> Result<StreamEnd, DbError> {
        self.stream_as(sql, Sending { out, row_cap, values: Values::Text }).await
    }

    /// [`SqliteConnection::stream`], each value sent as the SQL literal of its own storage class,
    /// whatever its column declares (`query::literal`): what a file of `INSERT`s needs to load back
    /// the same types and values.
    pub async fn stream_literals(&self, sql: &str, out: RowsOut) -> Result<StreamEnd, DbError> {
        self.stream_as(sql, Sending { out, row_cap: STREAM_ROW_BYTES, values: Values::Literals }).await
    }

    async fn stream_as(&self, sql: &str, into: Sending) -> Result<StreamEnd, DbError> {
        let _turn = self.lock().await?;
        let gone: Arc<AtomicBool> = Arc::default();
        let abandoned = Abandoned(Some(Arc::clone(&gone)));
        let sql = sql.to_owned();
        let streamed = self.blocking(move |s, running| stream_text(s, running, &sql, &into, &gone)).await;
        abandoned.disarm();
        streamed
    }
}

/// How a stream sends each value.
#[derive(Clone, Copy)]
enum Values {
    /// As a run shows it.
    Text,
    /// As the SQL literal of its own storage class.
    Literals,
}

/// Where a stream's rows go, each row's cap, and how its values are sent.
struct Sending {
    out: RowsOut,
    row_cap: usize,
    values: Values,
}

/// Set when the stream's future is dropped before its call ended: the call, which runs on, stops
/// at its next row or send.
struct Abandoned(Option<Arc<AtomicBool>>);

impl Abandoned {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for Abandoned {
    fn drop(&mut self) {
        if let Some(gone) = &self.0 {
            gone.store(true, Ordering::Release);
        }
    }
}

/// [`SqliteConnection::stream`]'s work, on the blocking thread.
fn stream_text(s: &mut Session, running: &Running, sql: &str, into: &Sending, gone: &AtomicBool) -> Result<StreamEnd, DbError> {
    if sql.contains('\0') {
        return Err(DbError::Other(NUL.into()));
    }
    let ranges = dbee_sql::lexer::statements(Dialect::Sqlite, sql);
    let [range] = ranges.as_slice() else { return Err(DbError::Other(ONE_STATEMENT.into())) };
    s.refused.store(0, Ordering::Relaxed);
    let stopped = || running.interrupted() || gone.load(Ordering::Acquire);
    stream_statement(s, running, sql, range.clone(), into, &stopped)
        .map_err(|e| interrupted_or(running, errors::refused(e, s.refused.load(Ordering::Relaxed))))
}

fn stream_statement(
    s: &mut Session,
    running: &Running,
    sql: &str,
    range: Range<usize>,
    into: &Sending,
    stopped: &dyn Fn() -> bool,
) -> Result<StreamEnd, DbError> {
    let Sending { out, row_cap, values } = into;
    let failed = |e: rusqlite::Error| errors::in_text(e, sql, range.start);
    let text = sql.get(range.clone()).ok_or_else(|| DbError::Other("the statement is not in the text".into()))?;
    let c = &s.conn;
    let mut st = c.prepare(text).map_err(failed)?;
    if st.parameter_count() > 0 {
        return Err(DbError::Other(PARAMETERS.into()));
    }
    if !st.readonly() || st.column_count() == 0 {
        return Err(DbError::Other(ONLY_READS.into()));
    }
    s.names.check(c)?;
    // SQLite drops an interrupt that comes before the first step, as no statement runs yet.
    if running.interrupted() {
        return Err(DbError::Cancelled);
    }
    let mut reals = Reals { conn: c, cast: None };
    let mut batcher = Batcher::with_row_cap(*row_cap);
    let mut width: Option<usize> = None;
    let mut rows = st.raw_query();
    while let Some(row) = rows.next().map_err(failed)? {
        if stopped() {
            return Err(DbError::Cancelled);
        }
        // Described after the first step, which prepares the statement again if the schema
        // changed, as a run does.
        let n = match width {
            Some(n) => n,
            None => {
                let columns = describe(row.as_ref(), Columns::Typed)?;
                let n = columns.len();
                out.blocking_send(RowsMsg::Columns(columns), stopped)?;
                *width.insert(n)
            }
        };
        let mut cells = Vec::with_capacity(n);
        for i in 0..n {
            let v = row.get_ref(i).map_err(errors::from_sqlite)?;
            cells.push(match values {
                Values::Text => cell(v, &mut reals).map_err(failed)?,
                Values::Literals => literal(v),
            });
        }
        let cost = row_cost(cells.iter().map(|cell| cell.as_ref().map(CellText::len)));
        batcher.admit(cost)?;
        let built = cells.into_iter().map(|cell| cell.map(CellText::into_string)).collect();
        if let Some(full) = batcher.push(built, cost) {
            out.blocking_send(RowsMsg::Batch(full), stopped)?;
        }
    }
    drop(rows);
    if width.is_none() {
        out.blocking_send(RowsMsg::Columns(describe(&st, Columns::Typed)?), stopped)?;
    }
    if let Some(rest) = batcher.rest() {
        out.blocking_send(RowsMsg::Batch(rest), stopped)?;
    }
    Ok(StreamEnd { rows: batcher.rows() })
}
