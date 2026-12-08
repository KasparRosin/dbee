//! The statements a file import runs, in the dialect of the engine it writes to: the batch's
//! multi-row `INSERT`, the pre-select of the file's keys that the table holds already, the one
//! `UPDATE` of a batch's existing rows, and the preview's temporary table.
//!
//! No value reaches the statement text but as the literal [`Dialect::value`] writes for its column
//! (NULL as `NULL`, typed on Postgres), and no name but through [`Dialect::ident`].

use crate::filter::Op;
use crate::{Dialect, SqlError};
use dbee_core::{ColumnInfo, Generated, TableRef};

/// The most rows one batch of an import holds.
pub const BATCH_ROWS: usize = 1000;
/// About the most bytes of SQL one batch's `INSERT` holds: a batch ends once its next row would
/// pass this (a larger row is a batch of its own).
pub const BATCH_BYTES: usize = 1024 * 1024;
/// The name of the preview's temporary table.
pub const PREVIEW_TABLE: &str = "dbee_preview";
/// The preview table's column that keeps the file's order, unless a column has that name
/// ([`seq_name`]).
pub const PREVIEW_SEQ: &str = "dbee_seq";

/// The name of the preview table's order column: [`PREVIEW_SEQ`], or it with `_1`, `_2`, … after
/// it, the first that none of `names` is as the engine compares names.
pub fn seq_name(d: Dialect, names: &[&str]) -> String {
    let taken = |candidate: &str| names.iter().any(|n| crate::ddl::name_key(d, n) == crate::ddl::name_key(d, candidate));
    let mut candidate = PREVIEW_SEQ.to_owned();
    let mut n = 0u32;
    while taken(&candidate) {
        n = n.saturating_add(1);
        candidate = format!("{PREVIEW_SEQ}_{n}");
    }
    candidate
}

/// One row's values, one per column, `None` for NULL.
pub type Row = Vec<Option<String>>;

/// Why a statement could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportSqlError {
    /// A name has no quoted form (a NUL).
    Name(SqlError),
    /// The value of row `row` (0-based, within the rows given) for column `column` has no literal
    /// in the dialect: a NUL where the statement cannot hold one, binary text that is not hex.
    Cell { row: usize, column: String, error: SqlError },
    /// A column the engine computes was given a value.
    Generated(String),
    /// A row has another number of values than there are columns.
    Width { row: usize },
    /// No columns, or no rows.
    Empty,
    /// A type that is not one a new table's column may be given.
    Type(String),
}

impl std::fmt::Display for ImportSqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportSqlError::Name(e) => write!(f, "a name cannot be written as SQL: {e}"),
            ImportSqlError::Cell { column, error, .. } => write!(f, "a value of column {column} cannot be written as SQL: {error}"),
            ImportSqlError::Generated(c) => write!(f, "column {c} is computed by the database and takes no value"),
            ImportSqlError::Width { .. } => f.write_str("a row has another number of values than there are columns"),
            ImportSqlError::Empty => f.write_str("there is nothing to write"),
            ImportSqlError::Type(t) => write!(f, "{t:?} is not a type a new column can be given"),
        }
    }
}

impl std::error::Error for ImportSqlError {}

impl From<SqlError> for ImportSqlError {
    fn from(e: SqlError) -> ImportSqlError {
        ImportSqlError::Name(e)
    }
}

/// The literal of one value for `column`.
fn cell(d: Dialect, column: &ColumnInfo, value: Option<&str>, row: usize) -> Result<String, ImportSqlError> {
    match value {
        None => Ok(d.null_value(column)),
        Some(text) => d.value(column, text).map_err(|error| ImportSqlError::Cell { row, column: column.name.clone(), error }),
    }
}

fn names(d: Dialect, columns: &[&ColumnInfo]) -> Result<Vec<String>, ImportSqlError> {
    Ok(columns.iter().map(|c| d.ident(&c.name)).collect::<Result<Vec<_>, _>>()?)
}

/// `(v1, v2, …)` of one row.
fn tuple(d: Dialect, columns: &[&ColumnInfo], row: &[Option<String>], at: usize) -> Result<String, ImportSqlError> {
    if row.len() != columns.len() {
        return Err(ImportSqlError::Width { row: at });
    }
    let values = columns.iter().zip(row).map(|(c, v)| cell(d, c, v.as_deref(), at)).collect::<Result<Vec<_>, _>>()?;
    Ok(format!("({})", values.join(", ")))
}

/// `INSERT INTO table (columns) VALUES (…), (…)` of `rows`, each with one value per column. A
/// Postgres identity column `GENERATED ALWAYS` takes the file's values with `OVERRIDING SYSTEM
/// VALUE`; a column the engine computes from an expression is refused.
pub fn insert_rows(d: Dialect, table: &TableRef, columns: &[&ColumnInfo], rows: &[Row]) -> Result<String, ImportSqlError> {
    if columns.is_empty() || rows.is_empty() {
        return Err(ImportSqlError::Empty);
    }
    if let Some(c) = columns.iter().find(|c| c.generated == Generated::Expression) {
        return Err(ImportSqlError::Generated(c.name.clone()));
    }
    let overriding =
        if d == Dialect::Postgres && columns.iter().any(|c| c.generated == Generated::Identity) { " OVERRIDING SYSTEM VALUE" } else { "" };
    let tuples = rows.iter().enumerate().map(|(i, r)| tuple(d, columns, r, i)).collect::<Result<Vec<_>, _>>()?;
    Ok(format!("INSERT INTO {} ({}){overriding} VALUES {}", d.table(table)?, names(d, columns)?.join(", "), tuples.join(", ")))
}

/// The alias of the target table in the statements that join it with a batch's rows.
const TARGET: &str = "dbee_t";
/// The alias of a batch's rows.
const ROWS: &str = "dbee_v";
/// The column of a batch's rows that numbers them.
const ROW_NUMBER: &str = "dbee_n";

/// A batch's rows as a derived table named [`ROWS`] whose columns are `names`: Postgres's
/// `(VALUES …) AS v(names)`, SQLite's `VALUES` renamed by a `SELECT` (it takes no column list
/// after the alias), MySQL's `SELECT … UNION ALL SELECT …` (MariaDB has no `VALUES` table).
fn derived(d: Dialect, names: &[String], tuples: &[Vec<String>]) -> String {
    match d {
        Dialect::Postgres => {
            let rows: Vec<String> = tuples.iter().map(|t| format!("({})", t.join(", "))).collect();
            format!("(VALUES {}) AS {ROWS} ({})", rows.join(", "), names.join(", "))
        }
        Dialect::Sqlite => {
            let rows: Vec<String> = tuples.iter().map(|t| format!("({})", t.join(", "))).collect();
            let renamed: Vec<String> = names.iter().enumerate().map(|(i, n)| format!("column{} AS {n}", i + 1)).collect();
            format!("(SELECT {} FROM (VALUES {})) AS {ROWS}", renamed.join(", "), rows.join(", "))
        }
        Dialect::MySql => {
            let selects: Vec<String> = tuples
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    if i == 0 {
                        format!("SELECT {}", t.iter().zip(names).map(|(v, n)| format!("{v} AS {n}")).collect::<Vec<_>>().join(", "))
                    } else {
                        format!("SELECT {}", t.join(", "))
                    }
                })
                .collect();
            format!("({}) AS {ROWS}", selects.join(" UNION ALL "))
        }
    }
}

/// The most digits a key's exact number is written with: MySQL reads a longer number literal as
/// a double, and no integer or DECIMAL column holds more.
const KEY_DIGITS: usize = 65;

/// `text`, a number column's value, as a plain decimal (`-12`, `1500`, `2.5`): a sign, digits, an
/// optional point and an exponent written out. `None` for a word (`NaN`, `inf`), anything that
/// is not a number, or more than [`KEY_DIGITS`] digits.
fn exact_number(text: &str) -> Option<String> {
    let t = text.trim();
    let (negative, t) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (mantissa, exponent) = match t.find(['e', 'E']) {
        Some(at) => (t.get(..at)?, t.get(at + 1..)?.parse::<i64>().ok()?),
        None => (t, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !digits(whole) || !digits(fraction) {
        return None;
    }
    let all = format!("{whole}{fraction}");
    let all = all.trim_start_matches('0');
    if all.is_empty() {
        return Some("0".to_owned());
    }
    // How many of `all`'s digits stand after the point; below zero, zeros follow `all`.
    let after = i64::try_from(fraction.len()).ok()?.checked_sub(exponent)?;
    let len = i64::try_from(all.len()).ok()?;
    let written = if after <= 0 { len.checked_sub(after)? } else { len.max(after) };
    if written > i64::try_from(KEY_DIGITS).ok()? {
        return None;
    }
    let mut out = String::from(if negative { "-" } else { "" });
    if after <= 0 {
        out.push_str(all);
        out.push_str(&"0".repeat(usize::try_from(-after).ok()?));
    } else if after >= len {
        out.push_str("0.");
        out.push_str(&"0".repeat(usize::try_from(after - len).ok()?));
        out.push_str(all);
    } else {
        let point = usize::try_from(len - after).ok()?;
        out.push_str(all.get(..point)?);
        out.push('.');
        out.push_str(all.get(point..)?);
    }
    Some(out)
}

/// A float column (`float`, `double`, `real`): its values compare as doubles whatever the other
/// side is.
fn is_float(column: &ColumnInfo) -> bool {
    let t = column.type_sql.to_ascii_lowercase();
    ["float", "double", "real"].iter().any(|f| t.starts_with(f))
}

/// The literal of one key value in a batch's rows, which the statement compares with the table's
/// key. MySQL and MariaDB compare a number column with a string as two doubles, which calls keys
/// equal that differ past the 53rd bit (1400000000000000001 and …002): there a number column's
/// key goes in as an exact number literal; a value of an integer or decimal column that is not one
/// is refused. A float column compares as a double anyway, and every other engine compares the
/// typed value exactly.
fn key_cell(d: Dialect, column: &ColumnInfo, value: Option<&str>, row: usize) -> Result<String, ImportSqlError> {
    match value {
        Some(text) if d == Dialect::MySql && column.class == dbee_core::TypeClass::Number && !is_float(column) => {
            exact_number(text).ok_or_else(|| ImportSqlError::Cell { row, column: column.name.clone(), error: SqlError::InexactKey })
        }
        _ => cell(d, column, value, row),
    }
}

/// The cells of each row, one literal per column, the first `key` of them key values
/// ([`key_cell`]).
fn key_literals(d: Dialect, columns: &[&ColumnInfo], key: usize, rows: &[Row]) -> Result<Vec<Vec<String>>, ImportSqlError> {
    rows.iter()
        .enumerate()
        .map(|(at, row)| {
            if row.len() != columns.len() {
                return Err(ImportSqlError::Width { row: at });
            }
            columns
                .iter()
                .zip(row)
                .enumerate()
                .map(|(i, (c, v))| if i < key { key_cell(d, c, v.as_deref(), at) } else { cell(d, c, v.as_deref(), at) })
                .collect()
        })
        .collect()
}

/// `dbee_t.k = dbee_v.k AND …` over the key's columns, by each column's `=`.
fn key_join(d: Dialect, key: &[&ColumnInfo]) -> Result<String, ImportSqlError> {
    let parts = key
        .iter()
        .map(|c| {
            let name = d.ident(&c.name)?;
            d.compare(c, &format!("{TARGET}.{name}"), Op::Eq, &format!("{ROWS}.{name}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(parts.join(" AND "))
}

/// The numbers (0-based, as `keys` gives them) of the rows whose key the table holds already,
/// each with that key as the table stores it, locked for the rest of the transaction where the
/// engine locks rows (`FOR UPDATE`; SQLite's `BEGIN IMMEDIATE` holds the whole database). One row
/// per match: `SELECT dbee_v.dbee_n, dbee_t.<key> … ORDER BY dbee_v.dbee_n`. `keys` holds each
/// row's key values, one per key column.
pub fn preselect_keys(d: Dialect, table: &TableRef, key: &[&ColumnInfo], keys: &[Row]) -> Result<String, ImportSqlError> {
    if key.is_empty() || keys.is_empty() {
        return Err(ImportSqlError::Empty);
    }
    let mut names = vec![d.ident(ROW_NUMBER)?];
    names.extend(self::names(d, key)?);
    let tuples = key_literals(d, key, key.len(), keys)?
        .into_iter()
        .enumerate()
        .map(|(i, mut t)| {
            t.insert(0, i.to_string());
            t
        })
        .collect::<Vec<_>>();
    let lock = match d {
        Dialect::Postgres => format!(" FOR UPDATE OF {TARGET}"),
        Dialect::MySql => " FOR UPDATE".to_string(),
        Dialect::Sqlite => String::new(),
    };
    let stored: String = names.iter().skip(1).map(|n| format!(", {TARGET}.{n}")).collect();
    Ok(format!(
        "SELECT {ROWS}.{}{stored} FROM {} JOIN {} AS {TARGET} ON {} ORDER BY {ROWS}.{}{lock}",
        names[0],
        derived(d, &names, &tuples),
        d.table(table)?,
        key_join(d, key)?,
        names[0]
    ))
}

/// The one `UPDATE` that writes `rows` over the table's rows with the same key: `key` and `set`
/// are the columns, `rows` holds the key's values and then the set's, in that order. `None` when
/// no column but the key has a source: an existing row then has nothing to change.
/// Postgres and SQLite: `UPDATE … FROM (rows) WHERE key`; MySQL: `UPDATE … JOIN (rows) ON key SET`.
pub fn update_rows(d: Dialect, table: &TableRef, key: &[&ColumnInfo], set: &[&ColumnInfo], rows: &[Row]) -> Result<Option<String>, ImportSqlError> {
    if key.is_empty() || rows.is_empty() {
        return Err(ImportSqlError::Empty);
    }
    if set.is_empty() {
        return Ok(None);
    }
    if let Some(c) = set.iter().find(|c| c.generated != Generated::No) {
        return Err(ImportSqlError::Generated(c.name.clone()));
    }
    let all: Vec<&ColumnInfo> = key.iter().chain(set).copied().collect();
    let names = names(d, &all)?;
    let tuples = key_literals(d, &all, key.len(), rows)?;
    let target = d.table(table)?;
    let source = derived(d, &names, &tuples);
    let join = key_join(d, key)?;
    let set_names = names.get(key.len()..).unwrap_or_default();
    Ok(Some(match d {
        Dialect::Postgres | Dialect::Sqlite => {
            let sets: Vec<String> = set_names.iter().map(|n| format!("{n} = {ROWS}.{n}")).collect();
            format!("UPDATE {target} AS {TARGET} SET {} FROM {source} WHERE {join}", sets.join(", "))
        }
        Dialect::MySql => {
            let sets: Vec<String> = set_names.iter().map(|n| format!("{TARGET}.{n} = {ROWS}.{n}")).collect();
            format!("UPDATE {target} AS {TARGET} JOIN {source} ON {join} SET {}", sets.join(", "))
        }
    }))
}

/// The preview's temporary table as the engine names it in statements.
pub fn preview_table(d: Dialect, schema: &str) -> Result<String, ImportSqlError> {
    let name = d.ident(PREVIEW_TABLE)?;
    Ok(match d {
        Dialect::Postgres => format!("pg_temp.{name}"),
        Dialect::Sqlite => format!("temp.{name}"),
        // A temporary table lives in a database of its own name; it hides a table of that name.
        Dialect::MySql => format!("{}.{name}", d.ident(schema)?),
    })
}

/// The statements that make the preview's temporary table: the target's `columns` with their
/// types and no default, constraint, identity or sequence (so filling it takes no sequence
/// value), and the order column `seq` ([`seq_name`]) first; any left from before is dropped first.
pub fn preview_create(d: Dialect, table: &TableRef, columns: &[&ColumnInfo], seq: &str) -> Result<Vec<String>, ImportSqlError> {
    if columns.is_empty() {
        return Err(ImportSqlError::Empty);
    }
    let names = names(d, columns)?;
    let temp = preview_table(d, &table.schema)?;
    let create = match d {
        Dialect::Postgres => format!("CREATE TEMPORARY TABLE {} AS", d.ident(PREVIEW_TABLE)?),
        Dialect::Sqlite => format!("CREATE TEMP TABLE {} AS", d.ident(PREVIEW_TABLE)?),
        Dialect::MySql => format!("CREATE TEMPORARY TABLE {temp} AS"),
    };
    // MySQL copies a column's NOT NULL into a table made from a SELECT (MySQL 5.7 also from the
    // inner side of a LEFT JOIN that is always false); a column of a UNION with a row of NULLs
    // takes NULL. A cell tried alone must not fail on the others.
    let nulls = match d {
        Dialect::MySql => format!(" UNION ALL SELECT NULL{} FROM DUAL WHERE 1 = 0", ", NULL".repeat(names.len())),
        Dialect::Postgres | Dialect::Sqlite => String::new(),
    };
    let selected: Vec<String> = names.iter().map(|n| format!("{TARGET}.{n}")).collect();
    Ok(vec![
        preview_drop(d, &table.schema)?,
        format!("{create} SELECT 0 AS {}, {} FROM {} AS {TARGET} WHERE 1 = 0{nulls}", d.ident(seq)?, selected.join(", "), d.table(table)?),
    ])
}

/// One row into the preview's table: its number `n` in the order column `seq` and the row's values
/// for `columns` (a subset of the table's, so one cell can be tried alone).
pub fn preview_insert(
    d: Dialect,
    schema: &str,
    seq: &str,
    n: u64,
    columns: &[&ColumnInfo],
    row: &[Option<String>],
) -> Result<String, ImportSqlError> {
    preview_insert_rows(d, schema, seq, columns, &[(n, row)])
}

/// Rows into the preview's table in one statement, each with its number in the order column
/// `seq` and its values for `columns`.
pub fn preview_insert_rows(
    d: Dialect,
    schema: &str,
    seq: &str,
    columns: &[&ColumnInfo],
    rows: &[(u64, &[Option<String>])],
) -> Result<String, ImportSqlError> {
    if rows.is_empty() {
        return Err(ImportSqlError::Empty);
    }
    let mut names = vec![d.ident(seq)?];
    names.extend(self::names(d, columns)?);
    let mut tuples = Vec::with_capacity(rows.len());
    for (at, (n, row)) in rows.iter().enumerate() {
        if row.len() != columns.len() {
            return Err(ImportSqlError::Width { row: at });
        }
        let mut values = vec![n.to_string()];
        for (c, v) in columns.iter().zip(row.iter()) {
            values.push(cell(d, c, v.as_deref(), at)?);
        }
        tuples.push(format!("({})", values.join(", ")));
    }
    Ok(format!("INSERT INTO {} ({}) VALUES {}", preview_table(d, schema)?, names.join(", "), tuples.join(", ")))
}

/// The preview's rows as the server stored them, in the file's order (the order column `seq`).
pub fn preview_select(d: Dialect, schema: &str, seq: &str, columns: &[&ColumnInfo]) -> Result<String, ImportSqlError> {
    if columns.is_empty() {
        return Err(ImportSqlError::Empty);
    }
    Ok(format!("SELECT {} FROM {} ORDER BY {}", names(d, columns)?.join(", "), preview_table(d, schema)?, d.ident(seq)?))
}

/// Drops the preview's table if it is there.
pub fn preview_drop(d: Dialect, schema: &str) -> Result<String, ImportSqlError> {
    let temp = preview_table(d, schema)?;
    Ok(match d {
        Dialect::MySql => format!("DROP TEMPORARY TABLE IF EXISTS {temp}"),
        Dialect::Postgres | Dialect::Sqlite => format!("DROP TABLE IF EXISTS {temp}"),
    })
}

/// Postgres: moves the sequence that `column` of `table` owns (its identity or `serial`) up to the
/// column's largest value, when that passed the sequence; nothing when it owns none or the
/// sequence is ahead already (a sequence never used stands just before its start value). Other
/// engines move their counters themselves.
pub fn sequence_catch_up(d: Dialect, table: &TableRef, column: &ColumnInfo) -> Result<Option<String>, ImportSqlError> {
    if d != Dialect::Postgres {
        return Ok(None);
    }
    let table_sql = d.table(table)?;
    let name = d.ident(&column.name)?;
    Ok(Some(format!(
        "SELECT pg_catalog.setval(CAST(s.seq AS pg_catalog.regclass), CAST(m.top AS bigint)) \
         FROM (SELECT pg_catalog.pg_get_serial_sequence({}, {}) AS seq) AS s, (SELECT pg_catalog.max({name}) AS top FROM {table_sql}) AS m \
         WHERE s.seq IS NOT NULL AND m.top IS NOT NULL AND m.top > (SELECT COALESCE(q.last_value, q.start_value - 1) FROM pg_catalog.pg_sequences AS q \
         WHERE pg_catalog.format('%I.%I', q.schemaname, q.sequencename) = s.seq)",
        d.literal(&table_sql)?,
        d.literal(&column.name)?,
    )))
}

/// Postgres: one row, two booleans. First, whether the session may move the sequence `column`
/// owns and read where it stands (`true` when it owns none). Without the right to read it,
/// `pg_sequences` shows its `last_value` as NULL, as for a sequence never used: the catch-up could
/// then move a sequence that is ahead back to the imported values, so it is left alone and the
/// import warns. Second, whether `column` owns no sequence and its default takes values from one
/// (`nextval` of a sequence made apart from it): the catch-up finds no sequence to move, and the
/// import warns.
pub fn sequence_privilege(d: Dialect, table: &TableRef, column: &ColumnInfo) -> Result<Option<String>, ImportSqlError> {
    if d != Dialect::Postgres {
        return Ok(None);
    }
    let (table, column) = (d.literal(&d.table(table)?)?, d.literal(&column.name)?);
    Ok(Some(format!(
        "SELECT COALESCE(pg_catalog.has_sequence_privilege(s.seq, 'UPDATE') AND pg_catalog.has_sequence_privilege(s.seq, 'SELECT, USAGE'), true), \
         s.seq IS NULL AND EXISTS (SELECT 1 FROM pg_catalog.pg_attrdef AS ad \
         JOIN pg_catalog.pg_attribute AS a ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum \
         JOIN pg_catalog.pg_depend AS dep ON dep.classid = CAST('pg_catalog.pg_attrdef' AS pg_catalog.regclass) AND dep.objid = ad.oid \
         AND dep.refclassid = CAST('pg_catalog.pg_class' AS pg_catalog.regclass) \
         JOIN pg_catalog.pg_class AS q ON q.oid = dep.refobjid AND q.relkind = 'S' \
         WHERE ad.adrelid = CAST({table} AS pg_catalog.regclass) AND a.attname = {column}) \
         FROM (SELECT pg_catalog.pg_get_serial_sequence({table}, {column}) AS seq) AS s"
    )))
}
