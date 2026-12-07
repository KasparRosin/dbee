//! A SQLite database as plain SQL, in the shape of the `sqlite3` shell's `.dump`, made by dbee
//! alone: no tool to install.
//!
//! Read through the driver ([`Connection::run`] and [`Connection::stream`]) in one read
//! transaction, so the file is one consistent moment of the database. Written as:
//!
//! ```text
//! PRAGMA foreign_keys=OFF;
//! BEGIN TRANSACTION;
//! CREATE TABLE "t"(…);                          each table as sqlite_schema holds it, then its rows:
//! INSERT INTO "t"("rowid","a","b") VALUES(…);   one row a statement, columns named
//! DELETE FROM sqlite_sequence;                  AUTOINCREMENT counters, as the shell writes them,
//! INSERT INTO sqlite_sequence VALUES('t',42);   when a table written has AUTOINCREMENT
//! ANALYZE sqlite_schema;                        sqlite_stat1, when the database has one
//! INSERT INTO sqlite_stat1 VALUES(…);
//! CREATE INDEX …; CREATE TRIGGER …; CREATE VIEW …;   in the order they were made
//! PRAGMA user_version=7; PRAGMA application_id=9;    when not 0
//! COMMIT;
//! -- dbee SQLite dump complete
//! ```
//!
//! **Values are exact.** The driver writes a REAL as SQLite's `CAST(x AS TEXT)`, which does not
//! round-trip, so the export's own `SELECT` gives each value's type and an exact text of it: a
//! real through the driver's `dbee_real_text` (the shortest text of the same double, `-0.0`
//! kept, ±Inf as `1e999`, `-1e999`), an integer as it is, text and blobs as hex. Text becomes
//! `'…'` when it is UTF-8 without NUL, else `CAST(X'…' AS TEXT)`; a blob `X'…'`. A database that
//! stores text as UTF-16 has it decoded, so the file is UTF-8 and so is the database it makes; a
//! text that is no UTF-16 keeps its stored bytes.
//!
//! **Kept:** rowids (named in each `INSERT` where no `INTEGER PRIMARY KEY` holds them; not for
//! `WITHOUT ROWID` tables), `sqlite_sequence`, `sqlite_stat1`, `user_version` and
//! `application_id`; `sqlite_sequence` only where the file makes it: SQLite creates it with the
//! first table that has AUTOINCREMENT, so a file without one holds no counter, also when the
//! database still has that table (its AUTOINCREMENT tables dropped, or not picked). **Left
//! out:** generated columns' values (SQLite computes them), the shadow
//! tables of virtual tables (their `CREATE VIRTUAL TABLE` makes them), and SQLite's other
//! internal tables (`sqlite_stat4`). **Virtual tables:** their `CREATE VIRTUAL TABLE`, then their
//! rows written through the table, as any table's (never the shell's `PRAGMA writable_schema`
//! insert, which the import refuses). A contentless FTS5 table (`content=''`) cannot give its rows
//! back: its `CREATE` only, and the warning `contentlessFullText` names it.
//!
//! **Picked tables** ([`export_picked`]): only those tables, their rows, their indexes and
//! triggers, and their `sqlite_sequence` and `sqlite_stat1` rows. No other table, no view, and
//! neither `user_version` nor `application_id`, which belong to the whole database. A picked
//! shadow table stands for the virtual table it belongs to.

use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_core::Cell;
use dbee_driver::transfer::{Progress, RowsMsg, RowsOut};
use dbee_driver::{CATALOG_LIMITS, Connection, DbError, SchemaEntry};
use dbee_sql::Dialect;
use dbee_sql::lexer::{TokenKind, tokenize};

/// The file's last line: the import reads it before anything runs, as the sign that the file is
/// whole.
pub const TRAILER: &str = "-- dbee SQLite dump complete";

/// What an export wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dumped {
    /// Tables whose `CREATE` was written, virtual ones included.
    pub tables: u64,
    pub rows: u64,
    pub bytes: u64,
    pub warnings: Vec<DumpWarning>,
}

/// What the file does not hold that the database did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DumpWarning {
    /// A contentless FTS5 table: created empty, its rows cannot be read back.
    ContentlessFullText { table: String },
}

impl DumpWarning {
    /// The code the export's result names it by in its `warnings`.
    pub fn code(&self) -> &'static str {
        match self {
            DumpWarning::ContentlessFullText { .. } => "contentlessFullText",
        }
    }

    /// The object it names.
    pub fn object(&self) -> &str {
        match self {
            DumpWarning::ContentlessFullText { table } => table,
        }
    }
}

/// Why an export stopped. The file is then incomplete: the caller drops it.
#[derive(Debug)]
pub enum DumpError {
    /// The database's error.
    Db(DbError),
    /// The file's.
    Io(std::io::Error),
    /// `stopped` said so.
    Stopped,
    /// What the database gave is not what the export asked for.
    Invalid(String),
    /// A picked table the database does not have: its name.
    NoTable(String),
}

impl std::fmt::Display for DumpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DumpError::Db(e) => e.fmt(f),
            DumpError::Io(e) => e.fmt(f),
            DumpError::Stopped => f.write_str("the export was stopped"),
            DumpError::Invalid(m) => f.write_str(m),
            DumpError::NoTable(name) => write!(f, "the database has no table {name}"),
        }
    }
}

impl std::error::Error for DumpError {}

impl From<DbError> for DumpError {
    fn from(e: DbError) -> Self {
        DumpError::Db(e)
    }
}

/// The SQL function dbee's SQLite driver registers on every connection: a REAL as the shortest
/// text that reads back as the same double, the sign of zero included (`printf` drops it), ±Inf
/// as `1e999` and `-1e999`.
const REAL_TEXT: &str = "dbee_real_text";

/// A stop request, asked between tables and before each batch.
pub type Stopped = Arc<dyn Fn() -> bool + Send + Sync>;

/// Writes the SQLite database `conn` is open on to `out`, as the module says. The rows are
/// streamed and written as they come on a blocking thread, a batch at a time, counted into
/// `progress` (its object is the table being written). `out` comes back unless a blocking write
/// panicked; after an error what it holds is incomplete, for the caller to drop. Opens a read
/// transaction and ends it: `conn` must be in none (a transfer's own connection).
pub async fn export<W: Write + Send + 'static>(
    conn: &Arc<dyn Connection>,
    out: W,
    progress: Arc<Progress>,
    stopped: Stopped,
) -> (Option<W>, Result<Dumped, DumpError>) {
    export_picked(conn, out, None, progress, stopped).await
}

/// [`export`] of the tables `picked` names (SQLite's own names, matched as SQLite matches them,
/// ASCII letters in either case), or of the whole database when it is `None`; a name the database
/// has no table of is [`DumpError::NoTable`], before anything is written.
pub async fn export_picked<W: Write + Send + 'static>(
    conn: &Arc<dyn Connection>,
    out: W,
    picked: Option<&[String]>,
    progress: Arc<Progress>,
    stopped: Stopped,
) -> (Option<W>, Result<Dumped, DumpError>) {
    let mut d = Dump {
        conn: Arc::clone(conn),
        out: Some(out),
        text: String::new(),
        dumped: Dumped::default(),
        progress,
        stopped,
        encoding: Encoding::Utf8,
        alone: HashSet::new(),
    };
    let result = match conn.run("BEGIN", CATALOG_LIMITS).await {
        Ok(_) => {
            let r = d.all(picked).await;
            // A read transaction: nothing to keep.
            let ended = conn.run("ROLLBACK", CATALOG_LIMITS).await;
            r.and_then(|()| ended.map(drop).map_err(DumpError::Db))
        }
        Err(e) => Err(DumpError::Db(e)),
    };
    let dumped = std::mem::take(&mut d.dumped);
    (d.out.take(), result.map(|()| dumped))
}

struct Dump<W> {
    conn: Arc<dyn Connection>,
    /// `None` only while a blocking task has it.
    out: Option<W>,
    /// Text not yet written.
    text: String,
    dumped: Dumped,
    progress: Arc<Progress>,
    stopped: Stopped,
    /// How the database stores text, which `hex()` of a text gives.
    encoding: Encoding,
    /// The schema entries (name, SQL) that SQLite reads as one statement making that one object.
    alone: HashSet<(String, String)>,
}

/// How a database stores text (`PRAGMA encoding`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// A table of the schema.
struct Table {
    name: String,
    sql: String,
    virtual_table: bool,
    without_rowid: bool,
}

impl<W: Write + Send + 'static> Dump<W> {
    async fn all(&mut self, picked: Option<&[String]>) -> Result<(), DumpError> {
        let encoding = self.rows("SELECT encoding FROM pragma_encoding").await?;
        self.encoding = match encoding.first().and_then(|r| r.first()).cloned().flatten().as_deref() {
            Some("UTF-16le") => Encoding::Utf16Le,
            Some("UTF-16be") => Encoding::Utf16Be,
            _ => Encoding::Utf8,
        };
        // SQLite decides what it reads as one statement: every entry is judged by its own parser,
        // built in the dump's order (tables first) into a scratch database.
        let schema = self.rows("SELECT type, name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type <> 'table', rowid").await?;
        let entries: Vec<SchemaEntry> = schema
            .into_iter()
            .filter_map(|row| match <[Cell; 3]>::try_from(row) {
                Ok([Some(kind), Some(name), Some(sql)]) => Some(SchemaEntry { kind, name, sql }),
                _ => None,
            })
            .collect();
        let alone = self.conn.schema_entries_alone(&entries).await?;
        self.alone = entries.into_iter().zip(alone).filter(|(_, one)| *one).map(|(e, _)| (e.name, e.sql)).collect();
        let tables = self
            .rows(
                "SELECT s.name, s.sql, l.type, l.wr FROM sqlite_schema AS s, pragma_table_list AS l \
             WHERE s.type = 'table' AND s.sql IS NOT NULL AND l.schema = 'main' AND l.name = s.name ORDER BY s.rowid",
            )
            .await?;
        // The tables written, by their names in the schema: every one, or the picked ones. A name
        // that refers to one is matched as SQLite matches names, ASCII letters in either case: a
        // trigger's `tbl_name` is its `ON` as written, a counter's or a statistic's row is a name
        // anyone can write.
        let chosen = match picked {
            None => None,
            Some(names) => Some(picked_tables(&tables, names)?),
        };
        let written = |name: &str| chosen.as_ref().is_none_or(|c| c.iter().any(|n| n.eq_ignore_ascii_case(name)));
        self.text.push_str("PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n");
        let mut sequence = false;
        let mut makes_sequence = false;
        let mut stat1 = false;
        for row in &tables {
            let [name, sql, kind, wr] = row.as_slice() else { return Err(DumpError::Invalid("the schema's rows have four columns".into())) };
            let (Some(name), Some(sql), Some(kind)) = (name, sql, kind) else { continue };
            match name.as_str() {
                "sqlite_sequence" => sequence = true,
                "sqlite_stat1" => stat1 = true,
                _ if kind == "shadow" || name.starts_with("sqlite_") || !written(name.as_str()) => {}
                _ => {
                    let table =
                        Table { name: name.clone(), sql: sql.clone(), virtual_table: kind == "virtual", without_rowid: wr.as_deref() == Some("1") };
                    makes_sequence |= !table.virtual_table && autoincrement(&table.sql);
                    self.table(&table).await?;
                }
            }
        }
        // Loaded into a new database, the file has `sqlite_sequence` only when one of its tables
        // made it; without, `DELETE FROM sqlite_sequence` stops the load.
        if sequence && makes_sequence {
            self.text.push_str("DELETE FROM sqlite_sequence;\n");
            for row in self.rows("SELECT name, seq FROM sqlite_sequence").await? {
                let (name, seq) = (row.first().cloned().flatten(), row.get(1).cloned().flatten());
                if chosen.is_some() && !name.as_deref().is_some_and(written) {
                    continue;
                }
                let name = name.map_or_else(|| "NULL".to_owned(), |n| text_literal(n.as_bytes()));
                let seq = seq.as_deref().map_or(Ok("NULL".to_owned()), integer)?;
                self.text.push_str(&format!("INSERT INTO sqlite_sequence VALUES({name},{seq});\n"));
            }
        }
        if stat1 {
            self.text.push_str("ANALYZE sqlite_schema;\n");
            for row in self.rows("SELECT tbl, idx, stat FROM sqlite_stat1").await? {
                if chosen.is_some() && !row.first().cloned().flatten().as_deref().is_some_and(written) {
                    continue;
                }
                let values: Vec<String> =
                    row.iter().map(|c| c.as_deref().map_or_else(|| "NULL".to_owned(), |v| text_literal(v.as_bytes()))).collect();
                self.text.push_str(&format!("INSERT INTO sqlite_stat1 VALUES({});\n", values.join(",")));
            }
        }
        let others = self
            .rows(
                "SELECT name, sql, type, tbl_name FROM sqlite_schema WHERE sql IS NOT NULL AND type IN ('index', 'trigger', 'view') \
                 AND tbl_name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid",
            )
            .await?;
        for row in others {
            if let [Some(name), Some(sql), Some(kind), Some(table)] = row.as_slice() {
                // Of picked tables: their indexes and triggers, no view.
                if chosen.is_none() || (kind != "view" && written(table.as_str())) {
                    self.statement(name, sql)?;
                }
            }
        }
        let pragmas = self.rows("SELECT (SELECT user_version FROM pragma_user_version), (SELECT application_id FROM pragma_application_id)").await?;
        if let Some(row) = pragmas.first().filter(|_| chosen.is_none()) {
            for (name, value) in ["user_version", "application_id"].iter().zip(row) {
                let value = value.as_deref().map_or(Ok("0".to_owned()), integer)?;
                if value != "0" {
                    self.text.push_str(&format!("PRAGMA {name}={value};\n"));
                }
            }
        }
        self.text.push_str("COMMIT;\n");
        self.text.push_str(TRAILER);
        self.text.push('\n');
        self.flush().await
    }

    /// One table: its `CREATE`, then its rows.
    async fn table(&mut self, t: &Table) -> Result<(), DumpError> {
        if (self.stopped)() {
            return Err(DumpError::Stopped);
        }
        self.progress.set_object(Some(t.name.clone()));
        self.statement(&t.name, &t.sql)?;
        self.dumped.tables = self.dumped.tables.saturating_add(1);
        if t.virtual_table && contentless_fts5(&t.sql) {
            self.dumped.warnings.push(DumpWarning::ContentlessFullText { table: t.name.clone() });
            return Ok(());
        }
        let quoted = Dialect::Sqlite.ident(&t.name).map_err(|e| DumpError::Invalid(format!("table {}: {e}", t.name)))?;
        let info = self.rows(&format!("SELECT name, hidden, pk, type FROM pragma_table_xinfo({})", text_literal(t.name.as_bytes()))).await?;
        // Columns that take a value: not generated (hidden 2 and 3) nor a virtual table's hidden ones (1).
        let columns: Vec<&str> =
            info.iter().filter(|r| r.get(1).cloned().flatten().as_deref() == Some("0")).filter_map(|r| r.first()?.as_deref()).collect();
        if columns.is_empty() {
            return Ok(());
        }
        let keys: Vec<&Vec<Cell>> = info.iter().filter(|r| r.get(2).cloned().flatten().is_some_and(|pk| pk != "0")).collect();
        let alias = keys.len() == 1 && keys.first().and_then(|r| r.get(3).cloned().flatten()).is_some_and(|ty| ty.eq_ignore_ascii_case("integer"));
        let has_rowid = if t.virtual_table { fts(&t.sql) } else { !t.without_rowid && !alias };
        let rowid = if has_rowid {
            ["rowid", "_rowid_", "oid"]
                .into_iter()
                .find(|r| !info.iter().any(|c| c.first().cloned().flatten().is_some_and(|n| n.eq_ignore_ascii_case(r))))
        } else {
            None
        };
        let mut names = Vec::with_capacity(columns.len().saturating_add(1));
        let mut select = Vec::with_capacity(columns.len().saturating_add(1));
        if let Some(r) = rowid {
            names.push(format!("\"{r}\""));
            select.push(format!("'integer', {r}"));
        }
        for c in &columns {
            let q = Dialect::Sqlite.ident(c).map_err(|e| DumpError::Invalid(format!("column {c}: {e}")))?;
            select.push(format!(
                "typeof({q}), CASE typeof({q}) WHEN 'real' THEN {REAL_TEXT}({q}) WHEN 'integer' THEN {q} WHEN 'null' THEN NULL ELSE hex({q}) END"
            ));
            names.push(q);
        }
        let sql = format!("SELECT {} FROM {quoted}", select.join(", "));
        let head = format!("INSERT INTO {quoted}({}) VALUES(", names.join(","));
        self.stream_rows(sql, head).await
    }

    /// `sql`'s rows, each written as `head` + its values + `);`, on a blocking thread while the
    /// driver streams them.
    async fn stream_rows(&mut self, sql: String, head: String) -> Result<(), DumpError> {
        let Some(mut out) = self.out.take() else { return Err(DumpError::Invalid("the file is gone".into())) };
        let pending = std::mem::take(&mut self.text);
        let (tx, mut rx) = RowsOut::channel();
        let (progress, stopped, encoding) = (Arc::clone(&self.progress), Arc::clone(&self.stopped), self.encoding);
        let writer = tokio::task::spawn_blocking(move || {
            let written = write_inserts(&mut out, &pending, &head, encoding, &mut rx, &progress, &*stopped);
            drop(rx);
            (out, written)
        });
        let streamed = self.conn.stream(&sql, tx).await;
        let (out, written) = match writer.await {
            Ok(back) => back,
            Err(e) => return Err(DumpError::Invalid(format!("the writer stopped: {e}"))),
        };
        self.out = Some(out);
        let (rows, bytes) = written?;
        self.dumped.rows = self.dumped.rows.saturating_add(rows);
        self.dumped.bytes = self.dumped.bytes.saturating_add(bytes);
        if (self.stopped)() {
            return Err(DumpError::Stopped);
        }
        let end = streamed?;
        if end.rows != rows {
            return Err(DumpError::Invalid(format!("the database sent {} rows, but {rows} were written", end.rows)));
        }
        Ok(())
    }

    /// The text not yet written, on a blocking thread.
    async fn flush(&mut self) -> Result<(), DumpError> {
        let Some(mut out) = self.out.take() else { return Err(DumpError::Invalid("the file is gone".into())) };
        let pending = std::mem::take(&mut self.text);
        let progress = Arc::clone(&self.progress);
        let back = tokio::task::spawn_blocking(move || {
            let r = out.write_all(pending.as_bytes()).and_then(|()| out.flush());
            progress.bytes.fetch_add(pending.len() as u64, Ordering::Release);
            (out, r.map(|()| pending.len() as u64))
        })
        .await;
        let (out, written) = back.map_err(|e| DumpError::Invalid(format!("the writer stopped: {e}")))?;
        self.out = Some(out);
        self.dumped.bytes = self.dumped.bytes.saturating_add(written.map_err(DumpError::Io)?);
        Ok(())
    }

    /// A schema object's SQL as a statement: a line comment at its end gets a line break first.
    fn statement(&mut self, name: &str, sql: &str) -> Result<(), DumpError> {
        let one = self.alone.contains(&(name.to_owned(), sql.to_owned()));
        let written = schema_statement(sql).filter(|_| one).ok_or_else(|| {
            DumpError::Invalid(format!(
                "the schema entry of {name} is not one CREATE statement alone, so a load of the file could run more than it: \
                 dbee did not export the database"
            ))
        })?;
        self.text.push_str(&written);
        Ok(())
    }

    /// A small read's rows (the schema, pragmas, counters), within the catalog's caps.
    async fn rows(&self, sql: &str) -> Result<Vec<Vec<Cell>>, DumpError> {
        let set = self.conn.run(sql, CATALOG_LIMITS).await?;
        if !set.complete {
            return Err(DumpError::Invalid(format!("more than the catalog's limits from: {sql}")));
        }
        Ok(set.rows)
    }
}

/// The schema's names of the tables `names` picks, from `tables` (rows of name, SQL, kind, …): a
/// name as SQLite matches it, ASCII letters in either case; a shadow table as the virtual table
/// whose name is its own up to its last `_`, as SQLite tells a shadow table's owner.
fn picked_tables(tables: &[Vec<Cell>], names: &[String]) -> Result<HashSet<String>, DumpError> {
    let kinds: Vec<(&str, &str)> =
        tables.iter().filter_map(|r| Some((r.first()?.as_deref()?, r.get(2)?.as_deref()?))).filter(|(n, _)| !n.starts_with("sqlite_")).collect();
    let find = |name: &str| kinds.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).copied();
    let mut out = HashSet::new();
    for name in names {
        let (found, kind) = find(name).ok_or_else(|| DumpError::NoTable(name.clone()))?;
        let owner = (kind == "shadow").then(|| found.rsplit_once('_').and_then(|(owner, _)| find(owner))).flatten();
        match owner {
            Some((owner, "virtual")) => out.insert(owner.to_owned()),
            _ if kind == "shadow" => return Err(DumpError::NoTable(name.clone())),
            _ => out.insert(found.to_owned()),
        };
    }
    Ok(out)
}

/// A schema object's SQL as the file holds it, ended by `;`: a line comment at its end gets a
/// line break first. `None` for SQL that a load could read as more than the object: SQLite reads
/// only the first statement of a `sqlite_schema` row and ignores what follows it, so a file made
/// by hand can hold more there (another statement, a comment or string left open into the next
/// lines). Accepted is one statement by dbee's splitter that starts with `CREATE` at its first
/// byte and ends at dbee's `;`, and in which no line starts with `.`: the `sqlite3` shell reads
/// such a line as a command of its own (`.shell` runs a program) wherever it takes no statement
/// to be open, so even a statement end the shell would see earlier than dbee's splitter leaves
/// no line it could run as one. SQLite itself stores every schema entry from `CREATE` on.
fn schema_statement(sql: &str) -> Option<String> {
    let starts_create =
        sql.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("create")) && sql.as_bytes().get(6).is_some_and(u8::is_ascii_whitespace);
    let dot_line = sql.lines().skip(1).any(|line| line.trim_start_matches([' ', '\t', '\r', '\x0c', '\x0b']).starts_with('.'));
    // The shell also ends a statement at a line that is only `/` or `go`.
    let end_line = sql.lines().any(|line| {
        let word = line.trim_matches([' ', '\t', '\r', '\x0c', '\x0b']);
        word == "/" || word.eq_ignore_ascii_case("go")
    });
    // SQLite's parser stops at a NUL; the shell drops the rest of that line and reads on.
    if !starts_create || dot_line || end_line || sql.contains('\0') {
        return None;
    }
    let mut written = sql.to_owned();
    let comment_last = tokenize(Dialect::Sqlite, sql)
        .last()
        .is_some_and(|t| t.kind == TokenKind::Comment && sql.get(t.range.clone()).is_some_and(|c| c.starts_with("--")));
    if comment_last {
        written.push('\n');
    }
    written.push_str(";\n");
    // What follows the `;` must read as a statement of its own.
    let probe = format!("{written}SELECT 1;");
    let ranges = dbee_sql::lexer::statements(Dialect::Sqlite, &probe);
    let next = ranges.get(1).and_then(|r| probe.get(r.clone()));
    (ranges.len() == 2 && ranges.first().is_some_and(|r| r.start == 0) && next == Some("SELECT 1")).then_some(written)
}

/// Writes `pending`, then each row `rx` brings as an `INSERT`, until the stream ends; the rows and
/// bytes written.
fn write_inserts<W: Write>(
    out: &mut W,
    pending: &str,
    head: &str,
    encoding: Encoding,
    rx: &mut dbee_driver::transfer::RowsIn,
    progress: &Progress,
    stopped: &dyn Fn() -> bool,
) -> Result<(u64, u64), DumpError> {
    out.write_all(pending.as_bytes()).map_err(DumpError::Io)?;
    let mut bytes = pending.len() as u64;
    progress.bytes.fetch_add(bytes, Ordering::Release);
    let mut rows = 0u64;
    let mut line = String::new();
    loop {
        if stopped() {
            return Err(DumpError::Stopped);
        }
        let Some(msg) = rx.blocking_recv() else { break };
        let RowsMsg::Batch(batch) = msg else { continue };
        let before = bytes;
        for row in &batch {
            line.clear();
            line.push_str(head);
            // Each value is two cells: its type, and its exact text.
            for (i, pair) in row.chunks(2).enumerate() {
                if i > 0 {
                    line.push(',');
                }
                let kind = pair.first().and_then(Option::as_deref).unwrap_or("null");
                push_literal(&mut line, kind, pair.get(1).and_then(Option::as_deref), encoding)?;
            }
            line.push_str(");\n");
            out.write_all(line.as_bytes()).map_err(DumpError::Io)?;
            bytes = bytes.saturating_add(line.len() as u64);
            // A large row's text is not kept for the next.
            if line.capacity() > 1 << 20 {
                line = String::new();
            }
        }
        let n = batch.len() as u64;
        rows = rows.saturating_add(n);
        progress.bytes.fetch_add(bytes.saturating_sub(before), Ordering::Release);
        progress.rows.fetch_add(n, Ordering::Release);
    }
    out.flush().map_err(DumpError::Io)?;
    Ok((rows, bytes))
}

/// The SQL literal of a value of type `kind` (`typeof`), from the export's exact text of it,
/// added to `out` without another copy of a large value. A text's hex is its bytes as `encoding`
/// stores them.
fn push_literal(out: &mut String, kind: &str, value: Option<&str>, encoding: Encoding) -> Result<(), DumpError> {
    let Some(v) = value else {
        out.push_str("NULL");
        return Ok(());
    };
    match kind {
        "null" => out.push_str("NULL"),
        "integer" => out.push_str(&integer(v)?),
        "real" => out.push_str(&real(v)?),
        "text" => {
            let bytes = unhex(v)?;
            match encoding {
                Encoding::Utf8 => push_text(out, &bytes),
                Encoding::Utf16Le | Encoding::Utf16Be => match utf16(&bytes, encoding == Encoding::Utf16Le) {
                    Some(text) => push_text(out, text.as_bytes()),
                    // No characters: the stored bytes as they are.
                    None => push_cast(out, &bytes),
                },
            }
        }
        "blob" => {
            if !v.bytes().all(|b| b.is_ascii_hexdigit()) || !v.len().is_multiple_of(2) {
                return Err(DumpError::Invalid("a blob whose hex is not hex".into()));
            }
            out.push_str("X'");
            out.push_str(v);
            out.push('\'');
        }
        other => return Err(DumpError::Invalid(format!("a value of type {other}"))),
    }
    Ok(())
}

#[cfg(test)]
fn literal(kind: &str, value: Option<&str>) -> Result<String, DumpError> {
    let mut out = String::new();
    push_literal(&mut out, kind, value, Encoding::Utf8).map(|()| out)
}

fn integer(v: &str) -> Result<String, DumpError> {
    v.parse::<i64>().map(|n| n.to_string()).map_err(|_| DumpError::Invalid(format!("an integer that is not one: {v}")))
}

/// A real's exact text as it is, but infinity, which has no literal, as a number too large for a
/// double.
fn real(v: &str) -> Result<String, DumpError> {
    match v.parse::<f64>() {
        Ok(x) if x.is_finite() => Ok(v.to_owned()),
        Ok(x) if x > 0.0 => Ok("1e999".into()),
        Ok(x) if x < 0.0 => Ok("-1e999".into()),
        _ => Err(DumpError::Invalid(format!("a real that is not one: {v}"))),
    }
}

fn unhex(v: &str) -> Result<Vec<u8>, DumpError> {
    let b = v.as_bytes();
    if !b.len().is_multiple_of(2) {
        return Err(DumpError::Invalid("hex of odd length".into()));
    }
    b.chunks(2)
        .map(|p| {
            let s = std::str::from_utf8(p).ok();
            s.and_then(|s| u8::from_str_radix(s, 16).ok()).ok_or_else(|| DumpError::Invalid("text that is not hex".into()))
        })
        .collect()
}

/// `'…'` for UTF-8 without NUL, else the bytes as text: `CAST(X'…' AS TEXT)`.
fn text_literal(bytes: &[u8]) -> String {
    let mut out = String::new();
    push_text(&mut out, bytes);
    out
}

fn push_text(out: &mut String, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(s) if !s.contains('\0') => {
            out.reserve(s.len().saturating_add(2));
            out.push('\'');
            for piece in s.split_inclusive('\'') {
                out.push_str(piece);
                if piece.ends_with('\'') {
                    out.push('\'');
                }
            }
            out.push('\'');
        }
        _ => push_cast(out, bytes),
    }
}

/// `CAST(X'…' AS TEXT)`: the bytes as text, whatever they are.
fn push_cast(out: &mut String, bytes: &[u8]) {
    out.push_str("CAST(X'");
    for b in bytes {
        for nibble in [b >> 4, b & 0x0f] {
            out.push(char::from(HEX.get(usize::from(nibble)).copied().unwrap_or(b'0')));
        }
    }
    out.push_str("' AS TEXT)");
}

/// UTF-16 text, little- or big-endian; `None` for an odd length or a lone surrogate.
fn utf16(bytes: &[u8], little: bool) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&p| if little { u16::from_le_bytes(p) } else { u16::from_be_bytes(p) }).collect();
    String::from_utf16(&units).ok()
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// A virtual table's `CREATE` names a full-text module (`fts3`, `fts4`, `fts5`): its rowid is
/// the document's id, kept.
fn fts(sql: &str) -> bool {
    module(sql).is_some_and(|m| m.starts_with("fts"))
}

/// An FTS5 table without content (`content=''`), whose rows cannot be read back.
fn contentless_fts5(sql: &str) -> bool {
    if module(sql).as_deref() != Some("fts5") {
        return false;
    }
    let squeezed: String = sql.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    squeezed.contains("content=''") || squeezed.contains("content=\"\"")
}

/// Whether a `CREATE TABLE` has AUTOINCREMENT, with which SQLite creates `sqlite_sequence`: the
/// keyword outside strings, quoted names and comments. Not for a virtual table, whose arguments
/// its module reads.
fn autoincrement(sql: &str) -> bool {
    tokenize(Dialect::Sqlite, sql).iter().any(|t| {
        matches!(t.kind, TokenKind::Keyword | TokenKind::Ident) && sql.get(t.range.clone()).is_some_and(|w| w.eq_ignore_ascii_case("autoincrement"))
    })
}

/// The module a `CREATE VIRTUAL TABLE … USING <module>` names, lower case.
fn module(sql: &str) -> Option<String> {
    let toks = tokenize(Dialect::Sqlite, sql);
    let mut words =
        toks.iter().filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment)).map(|t| sql.get(t.range.clone()).unwrap_or_default());
    words.find(|w| w.eq_ignore_ascii_case("using"))?;
    words.next().map(str::to_ascii_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals() {
        assert_eq!(literal("integer", Some("-9223372036854775808")).unwrap(), "-9223372036854775808");
        assert_eq!(literal("real", Some("Inf")).unwrap(), "1e999");
        assert_eq!(literal("real", Some("-Inf")).unwrap(), "-1e999");
        assert_eq!(literal("real", Some("-0.0")).unwrap(), "-0.0");
        assert_eq!(literal("real", Some("1e999")).unwrap(), "1e999");
        assert!(literal("real", Some("NaN")).is_err());
        assert_eq!(utf16(&[0x61, 0, 0x3D, 0xD8, 0x00, 0xDE], true).as_deref(), Some("a😀"));
        assert_eq!(utf16(&[0, 0x61], false).as_deref(), Some("a"));
        assert_eq!(utf16(&[0x00, 0xD8], true), None);
        assert_eq!(utf16(&[0x61], true), None);
        assert_eq!(literal("text", Some("6127")).unwrap(), "'a'''");
        assert_eq!(literal("text", Some("6100")).unwrap(), "CAST(X'6100' AS TEXT)");
        assert_eq!(literal("text", Some("FF")).unwrap(), "CAST(X'FF' AS TEXT)");
        assert_eq!(literal("blob", Some("")).unwrap(), "X''");
        assert_eq!(literal("null", None).unwrap(), "NULL");
        assert!(literal("integer", Some("1; DROP")).is_err());
        assert!(literal("blob", Some("'); DROP")).is_err());
        assert!(literal("real", Some("1); DROP")).is_err());
    }

    #[test]
    fn schema_sql_is_one_statement_or_refused() {
        assert_eq!(schema_statement("CREATE TABLE t(a)").unwrap(), "CREATE TABLE t(a);\n");
        assert_eq!(schema_statement("CREATE TABLE t(a,\n  b)").unwrap(), "CREATE TABLE t(a,\n  b);\n");
        assert_eq!(schema_statement("CREATE TABLE t(a) -- note").unwrap(), "CREATE TABLE t(a) -- note\n;\n");
        assert_eq!(
            schema_statement("CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM u; END").unwrap(),
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM u; END;\n"
        );
        for hostile in [
            "CREATE TABLE t(a); DROP TABLE u",
            "CREATE TABLE t(a) /* open",
            "CREATE TABLE t(a, 'open",
            "CREATE TABLE t(a, \"open",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM u;",
            "CREATE TABLE t(a);\n.shell touch x",
            "CREATE TABLE t(a, b CHECK (b <> '\n.shell touch x'))",
            "CREATE TABLE t(a /*\n  .system x */)",
            "\n.shell touch x\nCREATE TABLE t(a)",
            ".shell touch x",
            "SELECT 1",
            "CREATETABLE t(a)",
        ] {
            assert_eq!(schema_statement(hostile), None, "{hostile}");
        }
    }

    #[test]
    fn virtual_table_modules() {
        assert!(contentless_fts5("CREATE VIRTUAL TABLE t USING fts5(a, content = '')"));
        assert!(!contentless_fts5("CREATE VIRTUAL TABLE t USING fts5(a, content=other)"));
        assert!(fts("CREATE VIRTUAL TABLE \"x\" USING FTS4(a)"));
        assert!(!fts("CREATE VIRTUAL TABLE r USING rtree(id, a, b)"));
    }
}
