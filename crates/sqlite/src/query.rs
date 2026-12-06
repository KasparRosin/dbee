//! Running SQL text: each statement prepared and stepped in turn, within the row and byte caps,
//! with values as text by fixed rules ([`crate::values`]).

use dbee_core::{Column, ResultSet};
use dbee_driver::transfer::StatementDone;
use dbee_driver::{DbError, HeldLiterals, Limits, QUERY_LIMITS, ROW_COST, Stored, TransactionState, cell_cost, column_cost};
use dbee_sql::Dialect;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Statement};

use crate::connect::{Running, Session, SqliteConnection, real_literal};
use crate::errors::{self, PARAMETERS};
use crate::values::{self, CellText};

/// SQLite ends a statement at a NUL outside a string literal, and runs the part before it.
pub(crate) const NUL: &str = "the statement holds a NUL character (U+0000), which SQLite would take as its end";

/// What a result's columns carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Columns {
    /// Names, declared types and classes.
    Typed,
    /// Names.
    Untyped,
    /// Nothing but their number, for callers that read the values only.
    Unnamed,
}

impl SqliteConnection {
    /// Run `sql`, one statement after another, holding the connection's turn.
    ///
    /// The result holds the last row-returning statement's columns, typed from their declared
    /// types (an expression has none), and rows; `rows_affected` is the last statement's that gave
    /// one: the rows an `INSERT`, `UPDATE` or `DELETE` changed (SQLite's `changes()`), 0 for any
    /// other statement without rows, none for a query. The first error ends the run. Rows past
    /// `limits` are still stepped and counted in `rows_seen`, but not kept, and `complete`
    /// becomes false. The byte cap counts what the columns and the rows kept hold
    /// ([`dbee_driver::cell_cost`]). Text with a NUL is refused before anything runs.
    pub async fn run(&self, sql: &str, limits: Limits) -> Result<ResultSet, DbError> {
        self.run_as(sql, limits, Columns::Typed).await
    }

    /// [`SqliteConnection::run`], with the columns untyped (table pages take them from the
    /// catalog).
    pub async fn run_untyped(&self, sql: &str, limits: Limits) -> Result<ResultSet, DbError> {
        self.run_as(sql, limits, Columns::Untyped).await
    }

    /// [`SqliteConnection::run`], with each kept value's storage class and, where its shown text
    /// cannot give it, its literal ([`HeldLiterals`]), counted against `limits.max_bytes`.
    pub async fn run_holding_literals(&self, sql: &str, limits: Limits) -> Result<(ResultSet, Option<HeldLiterals>), DbError> {
        let _turn = self.lock().await?;
        let sql = sql.to_owned();
        self.blocking(move |s, running| run_text_holding(s, running, &sql, limits, Columns::Typed, true)).await
    }

    /// The first cell of the first row as an unsigned integer (a count).
    pub async fn scalar_u64(&self, sql: &str) -> Result<u64, DbError> {
        let result = self.run_as(sql, Limits { max_rows: 1, ..QUERY_LIMITS }, Columns::Unnamed).await?;
        let cell = result.rows.first().and_then(|row| row.first()).and_then(|c| c.as_deref());
        cell.and_then(|text| text.trim().parse::<u64>().ok()).ok_or_else(|| DbError::Other("the query did not return a count".into()))
    }

    /// Whether the connection is in a transaction: SQLite's autocommit flag is off inside one.
    /// `Unknown` on a closed connection.
    pub async fn transaction(&self) -> TransactionState {
        let Ok(_turn) = self.lock().await else { return TransactionState::Unknown };
        match self.blocking(|s, _| Ok(s.conn.is_autocommit())).await {
            Ok(true) => TransactionState::Idle,
            Ok(false) => TransactionState::Open,
            Err(_) => TransactionState::Unknown,
        }
    }

    /// Run `sql`, one statement of a dump file, as one prepare: a text with a statement after
    /// the first is refused before anything of it runs (space, comments and a `;` after it are
    /// none). Its rows are stepped and dropped. Text that is not UTF-8, or holds a NUL, is refused.
    pub async fn import_statement(&self, sql: &[u8]) -> Result<StatementDone, DbError> {
        let text = std::str::from_utf8(sql).map_err(|_| DbError::Other("the statement is not UTF-8, which SQLite text must be here".into()))?;
        if text.contains('\0') {
            return Err(DbError::Other(NUL.into()));
        }
        let text = text.to_owned();
        let _turn = self.lock().await?;
        self.blocking(move |s, running| {
            s.refused.store(0, std::sync::atomic::Ordering::Relaxed);
            let limits = Limits { max_rows: 0, ..QUERY_LIMITS };
            let (r, _) = statement(s, running, &text, 0, text.len(), limits, Columns::Unnamed, false)
                .map_err(|e| interrupted_or(running, errors::refused(e, s.refused.load(std::sync::atomic::Ordering::Relaxed))))?;
            Ok(StatementDone { rows_affected: r.rows_affected, no_backslash_escapes: None })
        })
        .await
    }

    async fn run_as(&self, sql: &str, limits: Limits, columns: Columns) -> Result<ResultSet, DbError> {
        let _turn = self.lock().await?;
        let sql = sql.to_owned();
        self.blocking(move |s, running| run_text(s, running, &sql, limits, columns)).await
    }
}

/// Run every statement of `sql` on `s` in turn, as [`SqliteConnection::run`] describes.
pub(crate) fn run_text(s: &mut Session, running: &Running, sql: &str, limits: Limits, columns: Columns) -> Result<ResultSet, DbError> {
    run_text_holding(s, running, sql, limits, columns, false).map(|(result, _)| result)
}

/// [`run_text`], with the kept result's [`HeldLiterals`] when `hold`.
fn run_text_holding(
    s: &mut Session,
    running: &Running,
    sql: &str,
    limits: Limits,
    columns: Columns,
    hold: bool,
) -> Result<(ResultSet, Option<HeldLiterals>), DbError> {
    if sql.contains('\0') {
        return Err(DbError::Other(NUL.into()));
    }
    let mut kept: Option<(ResultSet, Option<HeldLiterals>)> = None;
    let mut affected = None;
    for range in dbee_sql::lexer::statements(Dialect::Sqlite, sql) {
        if running.interrupted() {
            return Err(DbError::Cancelled);
        }
        s.refused.store(0, std::sync::atomic::Ordering::Relaxed);
        let (result, held) = statement(s, running, sql, range.start, range.end, limits, columns, hold)
            .map_err(|e| interrupted_or(running, errors::refused(e, s.refused.load(std::sync::atomic::Ordering::Relaxed))))?;
        affected = result.rows_affected.or(affected);
        if !result.columns.is_empty() || kept.as_ref().is_none_or(|(k, _)| k.columns.is_empty()) {
            // A result with rows outranks one without.
            kept = Some((result, held));
        }
    }
    let (mut result, held) = kept.unwrap_or((ResultSet { complete: true, ..ResultSet::default() }, hold.then(|| HeldLiterals::new(0))));
    result.rows_affected = affected;
    Ok((result, held))
}

/// `e`, or [`DbError::Cancelled`] when dbee interrupted the call: SQLite does not always say so
/// with SQLITE_INTERRUPT. An interrupt that lands in dbee's own reads before the step (the schema
/// names' check reads `pragma_database_list`, a virtual table) comes back as SQLITE_ERROR
/// `interrupted`.
pub(crate) fn interrupted_or(running: &Running, e: DbError) -> DbError {
    if running.interrupted() { DbError::Cancelled } else { e }
}

/// Prepare and step the statement at bytes `start..end` of `sql`; with `hold`, also the kept
/// values' [`HeldLiterals`].
#[allow(clippy::too_many_arguments)]
fn statement(
    s: &mut Session,
    running: &Running,
    sql: &str,
    start: usize,
    end: usize,
    limits: Limits,
    columns: Columns,
    hold: bool,
) -> Result<(ResultSet, Option<HeldLiterals>), DbError> {
    let failed = |e: rusqlite::Error| errors::in_text(e, sql, start);
    let text = sql.get(start..end).ok_or_else(|| DbError::Other("the statement is not in the text".into()))?;
    let c = &s.conn;
    let mut st = c.prepare(text).map_err(failed)?;
    if st.parameter_count() > 0 {
        return Err(DbError::Other(PARAMETERS.into()));
    }
    if columns != Columns::Unnamed && st.column_count() > 0 {
        s.names.check(c)?;
    }
    // SQLite drops an interrupt that comes before the first step, as no statement runs yet.
    if running.interrupted() {
        return Err(DbError::Cancelled);
    }
    let changes_before = c.total_changes();
    let mut reals = Reals { conn: c, cast: None };
    let mut set = ResultSet { complete: true, ..ResultSet::default() };
    let mut described: Option<Vec<Column>> = None;
    let mut held: Option<HeldLiterals> = None;
    let mut bytes: usize = 0;
    let mut rows = st.raw_query();
    while let Some(row) = rows.next().map_err(failed)? {
        // Read after the first step, which prepares the statement again if the schema changed.
        if described.is_none() {
            let named = describe(row.as_ref(), columns)?;
            bytes = named.iter().map(column_cost).fold(0, usize::saturating_add);
            if bytes > limits.max_bytes {
                return Err(DbError::TooLarge { left: limits.max_bytes });
            }
            if hold {
                held = Some(HeldLiterals::new(named.len()));
            }
            described = Some(named);
        }
        let width = described.as_ref().map_or(0, Vec::len);
        set.rows_seen = set.rows_seen.saturating_add(1);
        if !set.complete {
            continue;
        }
        if set.rows.len() >= limits.max_rows {
            set.complete = false;
            continue;
        }
        let mut cells = Vec::with_capacity(width);
        let mut stored = Vec::with_capacity(if held.is_some() { width } else { 0 });
        for i in 0..width {
            let v = row.get_ref(i).map_err(errors::from_sqlite)?;
            let c = cell(v, &mut reals).map_err(failed)?;
            if held.is_some() {
                stored.push(stored_of(v, c.as_ref()));
            }
            cells.push(c);
        }
        let row_bytes = cells.iter().fold(ROW_COST, |sum, cell| sum.saturating_add(cell_cost(cell.as_ref().map(CellText::len))));
        let row_bytes = stored.iter().fold(row_bytes, |sum, (_, exact)| sum.saturating_add(HeldLiterals::cell_cost(exact.as_deref())));
        if bytes.saturating_add(row_bytes) > limits.max_bytes {
            set.complete = false;
            continue;
        }
        bytes = bytes.saturating_add(row_bytes);
        if let Some(held) = held.as_mut() {
            held.push_row(stored);
        }
        set.rows.push(cells.into_iter().map(|cell| cell.map(CellText::into_string)).collect());
    }
    drop(rows);
    // A write may change a schema without a new schema version (`writable_schema`).
    if !st.readonly() {
        s.names.forget();
    }
    set.columns = match described {
        Some(named) => named,
        None => describe(&st, columns)?,
    };
    let held = if hold { Some(held.unwrap_or_else(|| HeldLiterals::new(set.columns.len()))) } else { None };
    set.rows_affected = if c.total_changes() != changes_before {
        Some(c.changes())
    } else if set.columns.is_empty() {
        Some(0)
    } else {
        None
    };
    Ok((set, held))
}

/// `v`'s storage class, and its literal when its shown text `shown` cannot give it: a real whose
/// shown digits are not its literal ([`real_literal`]), text that is not UTF-8 or holds a NUL.
fn stored_of(v: ValueRef<'_>, shown: Option<&CellText<'_>>) -> (Stored, Option<String>) {
    match v {
        ValueRef::Null => (Stored::Null, None),
        ValueRef::Integer(_) => (Stored::Integer, None),
        ValueRef::Real(x) => {
            let exact = real_literal(x);
            let same = matches!(shown, Some(CellText::Number(text)) if *text == exact);
            (Stored::Real, (!same).then_some(exact))
        }
        ValueRef::Text(_) => match literal(v) {
            Some(CellText::Quoted(_)) | None => (Stored::Text, None),
            Some(other) => (Stored::Text, Some(other.into_string())),
        },
        ValueRef::Blob(_) => (Stored::Blob, None),
    }
}

/// The statement's result columns, as `columns` asks.
pub(crate) fn describe(st: &Statement<'_>, columns: Columns) -> Result<Vec<Column>, DbError> {
    match columns {
        Columns::Unnamed => Ok(vec![Column::default(); st.column_count()]),
        Columns::Untyped => (0..st.column_count()).map(|i| st.column_name(i).map(Column::untyped).map_err(errors::from_sqlite)).collect(),
        Columns::Typed => Ok(st.columns().iter().map(|col| values::column(col.name(), col.decl_type())).collect()),
    }
}

/// The databases whose schemas were last found to hold only UTF-8 names and types: each one's
/// name, file and schema version. A result's column names and declared types come from those
/// schemas (the rest from the statement's own text); SQLite keeps them as bytes, unchecked, and
/// rusqlite panics on one that is not UTF-8.
#[derive(Debug, Default)]
pub(crate) struct NamesChecked(Option<Vec<(String, String, i64)>>);

impl NamesChecked {
    /// Refuse a result while a schema holds a name or a type that is not UTF-8, naming its table.
    /// The schemas are read again only when a database or its schema version changed.
    pub(crate) fn check(&mut self, c: &Connection) -> Result<(), DbError> {
        let databases = databases(c)?;
        if self.0.as_ref() == Some(&databases) {
            return Ok(());
        }
        for (database, _, _) in &databases {
            if let Some(table) = not_utf8(c, database)? {
                let table = if database == "main" { table } else { format!("{database}.{table}") };
                return Err(DbError::Other(format!(
                    "the table {table} has a name or a type that is not valid UTF-8, so dbee cannot show this result"
                )));
            }
        }
        self.0 = Some(databases);
        Ok(())
    }

    fn forget(&mut self) {
        self.0 = None;
    }
}

/// Each database on the connection: its name, its file and its schema version.
fn databases(c: &Connection) -> Result<Vec<(String, String, i64)>, DbError> {
    let mut listed = Vec::new();
    for_each_row(c, "SELECT name, file FROM pragma_database_list", |row| {
        listed.push((lossy(row.get_ref(0)?), lossy(row.get_ref(1)?)));
        Ok(true)
    })?;
    let mut out = Vec::with_capacity(listed.len());
    for (name, file) in listed {
        let schema = Dialect::Sqlite.ident(&name).map_err(|e| DbError::Other(format!("a database name cannot be used: {e}")))?;
        let version = c.query_row(&format!("PRAGMA {schema}.schema_version"), [], |row| row.get::<_, i64>(0)).map_err(errors::from_sqlite)?;
        out.push((name, file, version));
    }
    Ok(out)
}

/// The table of the first entry of `database`'s schema with a name or text that is not UTF-8.
fn not_utf8(c: &Connection, database: &str) -> Result<Option<String>, DbError> {
    let schema = Dialect::Sqlite.ident(database).map_err(|e| DbError::Other(format!("a database name cannot be used: {e}")))?;
    let mut found = None;
    for_each_row(c, &format!("SELECT name, tbl_name, sql FROM {schema}.sqlite_schema"), |row| {
        for i in 0..3 {
            if let ValueRef::Text(bytes) = row.get_ref(i)?
                && std::str::from_utf8(bytes).is_err()
            {
                found = Some(lossy(row.get_ref(1)?));
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    Ok(found)
}

/// A text value with each invalid sequence replaced; any other value as nothing.
fn lossy(v: ValueRef<'_>) -> String {
    String::from_utf8_lossy(v.as_bytes().unwrap_or_default()).into_owned()
}

/// Run `sql` and call `f` on each row until it returns false; false when it did.
fn for_each_row(c: &Connection, sql: &str, mut f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<bool>) -> Result<bool, DbError> {
    let mut st = c.prepare(sql).map_err(errors::from_sqlite)?;
    let mut rows = st.raw_query();
    while let Some(row) = rows.next().map_err(errors::from_sqlite)? {
        if !f(row).map_err(errors::from_sqlite)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The value `v` before its text is built; NULL is `None`.
pub(crate) fn cell<'v>(v: ValueRef<'v>, reals: &mut Reals<'_>) -> rusqlite::Result<Option<CellText<'v>>> {
    Ok(match v {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(CellText::Number(i.to_string())),
        ValueRef::Real(x) => Some(CellText::Number(reals.text(x)?)),
        ValueRef::Text(bytes) => Some(CellText::Text(bytes)),
        ValueRef::Blob(bytes) => Some(CellText::Blob(bytes)),
    })
}

/// `v` as the SQL literal of its own storage class, whatever its column declares, which reads
/// back as the same type and value: an integer in decimal, a real to the last bit
/// ([`real_literal`]), text as `'…'` (or `CAST(X'…' AS TEXT)` when it is not UTF-8 or holds a NUL),
/// a blob as `X'…'`; NULL as `None`.
pub(crate) fn literal(v: ValueRef<'_>) -> Option<CellText<'_>> {
    Some(match v {
        ValueRef::Null => return None,
        ValueRef::Integer(i) => CellText::Number(i.to_string()),
        ValueRef::Real(x) => CellText::Number(real_literal(x)),
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => CellText::Quoted(text),
            _ => CellText::CastText(bytes),
        },
        ValueRef::Blob(bytes) => CellText::Blob(bytes),
    })
}

/// Reals as `CAST(x AS TEXT)` prints them, by SQLite itself: its rule is its own, neither the
/// shortest form nor a fixed number of digits.
pub(crate) struct Reals<'c> {
    pub(crate) conn: &'c Connection,
    pub(crate) cast: Option<Statement<'c>>,
}

impl Reals<'_> {
    fn text(&mut self, x: f64) -> rusqlite::Result<String> {
        let cast = match &mut self.cast {
            Some(cast) => cast,
            None => self.cast.insert(self.conn.prepare("SELECT CAST(?1 AS TEXT)")?),
        };
        cast.query_row([x], |row| Ok(lossy(row.get_ref(0)?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupt_before_the_first_step_runs_nothing() {
        let mut s = Session::new(Connection::open_in_memory().unwrap());
        let running = Running::new(s.conn.get_interrupt_handle());
        let _call = running.start();
        assert!(running.interrupt());
        let sql = "CREATE TABLE never (a INTEGER)";
        assert_eq!(statement(&mut s, &running, sql, 0, sql.len(), QUERY_LIMITS, Columns::Typed, false).err(), Some(DbError::Cancelled));
        // SQLite cleared its own interrupt at the prepare: only dbee's mark kept the step from running.
        let made = s.conn.query_row("SELECT count(*) FROM sqlite_schema WHERE name = 'never'", [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(made, 0);
    }

    /// Whatever error a call dbee interrupted ends with is the cancel: an interrupt inside a virtual
    /// table's read comes back as SQLITE_ERROR `interrupted`; without the interrupt it stays.
    #[test]
    fn an_error_after_dbees_interrupt_is_the_cancel() {
        let s = Session::new(Connection::open_in_memory().unwrap());
        let running = Running::new(s.conn.get_interrupt_handle());
        let error = || {
            errors::from_sqlite(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR), Some("interrupted".into())))
        };
        let _call = running.start();
        assert_eq!(interrupted_or(&running, error()), error(), "not interrupted: the error stands");
        assert!(running.interrupt());
        assert_eq!(interrupted_or(&running, error()), DbError::Cancelled);
    }

    /// An interrupt sent at any moment of a call ends it as cancelled or lets it finish, never in
    /// another error: many short runs, each with the interrupt sent over and over from another
    /// thread from its start.
    #[test]
    fn an_interrupt_at_any_moment_is_a_cancel_or_nothing() {
        for _ in 0..300 {
            let mut s = Session::new(Connection::open_in_memory().unwrap());
            let running = Running::new(s.conn.get_interrupt_handle());
            let done = std::sync::atomic::AtomicBool::new(false);
            let got = std::thread::scope(|scope| {
                let _call = running.start();
                scope.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        running.interrupt();
                        std::thread::yield_now();
                    }
                });
                let got = run_text(&mut s, &running, "SELECT 1 AS a; SELECT 2 AS b", QUERY_LIMITS, Columns::Typed);
                done.store(true, std::sync::atomic::Ordering::Relaxed);
                got
            });
            assert!(matches!(got, Ok(_) | Err(DbError::Cancelled)), "{got:?}");
        }
    }
}
