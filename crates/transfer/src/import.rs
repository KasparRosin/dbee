//! The file side of an import and its preview: a CSV, JSON or JSON Lines file read into its
//! column names, its first records and a count of the rest ([`read_file`]); the file's columns
//! matched with the table's ([`match_columns`]); and the preview on the server, which writes the
//! first rows into a temporary table shaped like the target and reads back what it stored
//! ([`preview_on`]), the target left as it was.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dbee_core::ColumnInfo;
use dbee_core::TableRef;
use dbee_core::formats::convert::{ReadAs, convert};
use dbee_core::formats::csv::CsvReader;
use dbee_core::formats::json::JsonReader;
use dbee_core::formats::jsonl::JsonLinesReader;
use dbee_core::formats::read::{RawValue, ReadError, ReadErrorKind, ReadLimits};
use dbee_core::formats::sniff::{Sniffed, sniff_csv, sniff_values};
use dbee_driver::{Connection, DbError, Limits};
use dbee_sql::Dialect;
use dbee_sql::insert::{PREVIEW_SEQ, preview_create, preview_drop, preview_insert, preview_select, preview_table};

/// The most of a file the preview's scan reads to count its records.
pub const SCAN_BYTES: u64 = 64 * 1024 * 1024;
/// The longest the preview's scan reads.
pub const SCAN_TIME: Duration = Duration::from_secs(5);
/// The bytes the sniffer reads from the file's start.
const SAMPLE_BYTES: usize = 64 * 1024;
/// The numbers past the rows' that a preview's single cells are tried under.
const PROBE: u64 = 1_000_000;
/// The most problems a preview lists.
pub const MAX_PROBLEMS: usize = 20;

/// The kinds of file an import reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Csv,
    Json,
    Jsonl,
}

impl FileKind {
    /// The kind a file's name says: `.json`, `.jsonl`/`.ndjson`, else CSV.
    pub fn of_path(path: &Path) -> FileKind {
        match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
            Some("json") => FileKind::Json,
            Some("jsonl" | "ndjson") => FileKind::Jsonl,
            _ => FileKind::Csv,
        }
    }
}

/// The next record of a JSON or JSON Lines file.
type NextRecord = Box<dyn FnMut() -> Result<Option<dbee_core::formats::json::JsonRecord>, ReadError>>;

/// What [`read_file`] found.
#[derive(Clone, Debug, PartialEq)]
pub struct FileRead {
    /// The file starts with a UTF-8 byte order mark.
    pub bom: bool,
    /// Its delimiter (CSV), decimal mark and date order, guessed from its start.
    pub sniffed: Sniffed,
    /// The column names: a CSV file's header; for JSON every key, in the order first seen.
    pub columns: Vec<String>,
    /// The first records, each with one value per column (a key a JSON record lacks is NULL),
    /// with its record number and line.
    pub rows: Vec<(u64, u64, Vec<RawValue>)>,
    /// The records read, and whether that is all of them.
    pub records: u64,
    pub complete: bool,
    /// Where the file could not be read further (a ragged row, a byte that is not UTF-8, a
    /// value over its cap): the records before it are kept.
    pub error: Option<ReadError>,
}

/// Counts the bytes read through it.
struct Counted<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
        Ok(n)
    }
}

fn io_error(e: &std::io::Error) -> ReadError {
    ReadError { row: None, line: 1, byte: 1, kind: ReadErrorKind::Io(e.to_string()) }
}

/// The start of the file as text, cut at its last whole character (and a byte order mark left out).
fn sample(path: &Path) -> Result<String, ReadError> {
    let mut f = File::open(path).map_err(|e| io_error(&e))?;
    let mut buf = vec![0u8; SAMPLE_BYTES];
    let mut filled = 0;
    while filled < buf.len() {
        let n = f.read(buf.get_mut(filled..).unwrap_or_default()).map_err(|e| io_error(&e))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    let text = buf.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buf);
    Ok(match std::str::from_utf8(text) {
        Ok(t) => t.to_owned(),
        Err(e) => String::from_utf8_lossy(text.get(..e.valid_up_to()).unwrap_or_default()).into_owned(),
    })
}

/// Reads `path` as `kind`: the column names, the first `keep` records, and a count of the records
/// up to [`SCAN_BYTES`] or [`SCAN_TIME`]. `delimiter` overrides the guessed one. A file that has no
/// header, cannot be opened, or is not UTF-8 before its header is an error; any later failure is
/// [`FileRead::error`].
pub fn read_file(path: &Path, kind: FileKind, delimiter: Option<u8>, keep: usize) -> Result<FileRead, ReadError> {
    let sample = sample(path)?;
    let file = File::open(path).map_err(|e| io_error(&e))?;
    let read = Arc::new(AtomicU64::new(0));
    let source = BufReader::new(Counted { inner: file, read: Arc::clone(&read) });
    let started = Instant::now();
    let more = || read.load(Ordering::Relaxed) < SCAN_BYTES && started.elapsed() < SCAN_TIME;
    let mut out =
        FileRead { bom: false, sniffed: Sniffed::default(), columns: Vec::new(), rows: Vec::new(), records: 0, complete: false, error: None };
    match kind {
        FileKind::Csv => {
            let sniffed = sniff_csv(&sample);
            let d = delimiter.unwrap_or(sniffed.delimiter.byte());
            let mut reader = match CsvReader::new(source, d, ReadLimits::FILE) {
                Ok(r) => r,
                Err(e) => return not_utf8(e, out),
            };
            out.bom = reader.bom();
            out.columns = reader.header().to_vec();
            out.sniffed = sniffed;
            loop {
                if !more() {
                    break;
                }
                match reader.next_record() {
                    Ok(Some(r)) => {
                        out.records += 1;
                        if out.rows.len() < keep {
                            out.rows.push((r.row, r.line, r.values));
                        }
                    }
                    Ok(None) => {
                        out.complete = true;
                        break;
                    }
                    Err(e) => {
                        out.error = Some(e);
                        break;
                    }
                }
            }
        }
        FileKind::Json | FileKind::Jsonl => {
            let mut next: NextRecord = if kind == FileKind::Json {
                let mut r = match JsonReader::new(source, ReadLimits::FILE) {
                    Ok(r) => r,
                    Err(e) => return not_utf8(e, out),
                };
                out.bom = r.bom();
                Box::new(move || r.next_record())
            } else {
                let mut r = match JsonLinesReader::new(source, ReadLimits::FILE) {
                    Ok(r) => r,
                    Err(e) => return not_utf8(e, out),
                };
                out.bom = r.bom();
                Box::new(move || r.next_record())
            };
            let mut kept: Vec<(u64, u64, Vec<(String, RawValue)>)> = Vec::new();
            loop {
                if !more() {
                    break;
                }
                match next() {
                    Ok(Some(r)) => {
                        out.records += 1;
                        for (k, _) in &r.fields {
                            if !out.columns.contains(k) {
                                if out.columns.len() >= ReadLimits::FILE.columns {
                                    out.error = Some(ReadError {
                                        row: Some(r.row),
                                        line: r.line,
                                        byte: 1,
                                        kind: ReadErrorKind::TooManyColumns { max: ReadLimits::FILE.columns },
                                    });
                                    break;
                                }
                                out.columns.push(k.clone());
                            }
                        }
                        if out.error.is_some() {
                            break;
                        }
                        if kept.len() < keep {
                            kept.push((r.row, r.line, r.fields));
                        }
                    }
                    Ok(None) => {
                        out.complete = true;
                        break;
                    }
                    Err(e) => {
                        out.error = Some(e);
                        break;
                    }
                }
            }
            out.rows = kept
                .into_iter()
                .map(|(row, line, mut fields)| {
                    let values = out
                        .columns
                        .iter()
                        .map(|c| fields.iter().position(|(k, _)| k == c).map_or(RawValue::Null, |at| fields.swap_remove(at).1))
                        .collect();
                    (row, line, values)
                })
                .collect();
            let texts: Vec<&str> = out.rows.iter().flat_map(|(_, _, v)| v.iter().filter_map(RawValue::text)).collect();
            out.sniffed = sniff_values(texts.into_iter());
        }
    }
    Ok(out)
}

/// A reader that could not start: a byte that is not UTF-8 is what the file holds, kept as
/// [`FileRead::error`] with no columns; any other failure is the file's error.
fn not_utf8(e: ReadError, mut out: FileRead) -> Result<FileRead, ReadError> {
    if e.kind != ReadErrorKind::NotUtf8 {
        return Err(e);
    }
    out.error = Some(e);
    Ok(out)
}

/// Why a matching was refused: the table column and the reason's code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadMapping {
    pub column: String,
    /// `noSuchColumn`, `twice`, `noSuchFileColumn`, `ambiguousFileColumn` or `generated`.
    pub why: &'static str,
}

/// Where a table column's values come from, as the caller names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The column's default.
    Default,
    /// The file column of this name.
    Name(String),
    /// The file column at this index.
    Index(usize),
}

/// The match of a file's columns with a table's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Matching {
    /// Every table column, in table order, with the file column of its name (`fold` ignores ASCII
    /// case), or `None`; a computed column takes none.
    pub by_name: Vec<(String, Option<usize>)>,
    /// `by_name` with each of the caller's entries applied.
    pub applied: Vec<(String, Option<usize>)>,
    /// File columns no table column takes.
    pub unused: Vec<usize>,
    /// NOT NULL columns without a default that are not computed and have no source.
    pub needs_value: Vec<String>,
}

/// A column the engine computes from an expression: it takes no value.
fn computed(c: &ColumnInfo) -> bool {
    c.generated == dbee_core::Generated::Expression
}

/// Matches `file` columns with the `table`'s: by name, then each of `given` (a table column
/// and where its values come from) in turn. One file column may feed several table columns.
pub fn match_columns(file: &[String], table: &[ColumnInfo], given: &[(String, Source)], fold: bool) -> Result<Matching, BadMapping> {
    let key = |s: &str| if fold { s.to_ascii_lowercase() } else { s.to_owned() };
    let by_name: Vec<(String, Option<usize>)> = table
        .iter()
        .map(|c| {
            let from = if computed(c) { None } else { file.iter().position(|f| key(f.as_str()) == key(c.name.as_str())) };
            (c.name.clone(), from)
        })
        .collect();
    let mut applied = by_name.clone();
    let mut named: Vec<&str> = Vec::new();
    for (column, from) in given {
        let bad = |why| BadMapping { column: column.clone(), why };
        if named.contains(&column.as_str()) {
            return Err(bad("twice"));
        }
        named.push(column);
        let at = table.iter().position(|c| &c.name == column).ok_or_else(|| bad("noSuchColumn"))?;
        let source = match from {
            Source::Default => None,
            Source::Name(name) => {
                let mut hits = file.iter().enumerate().filter(|(_, f)| *f == name);
                let (i, _) = hits.next().ok_or_else(|| bad("noSuchFileColumn"))?;
                if hits.next().is_some() {
                    return Err(bad("ambiguousFileColumn"));
                }
                Some(i)
            }
            Source::Index(i) if *i < file.len() => Some(*i),
            Source::Index(_) => return Err(bad("noSuchFileColumn")),
        };
        if source.is_some() && table.get(at).is_some_and(computed) {
            return Err(bad("generated"));
        }
        if let Some(slot) = applied.get_mut(at) {
            slot.1 = source;
        }
    }
    let unused = (0..file.len()).filter(|i| !applied.iter().any(|(_, f)| *f == Some(*i))).collect();
    let needs_value = table
        .iter()
        .zip(&applied)
        .filter(|(c, (_, f))| c.not_null && !c.has_default && !computed(c) && f.is_none())
        .map(|(c, _)| c.name.clone())
        .collect();
    Ok(Matching { by_name, applied, unused, needs_value })
}

/// A value of a preview that fails: its record, line, table column and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub row: u64,
    pub line: Option<u64>,
    pub column: String,
    pub message: String,
}

/// The values of `rows` (record, line, values in file order) for the `applied` columns that have
/// a source, each converted for its column ([`convert`]): the rows and the values that could not
/// be converted.
pub fn converted(rows: &[(u64, u64, Vec<RawValue>)], columns: &[(&ColumnInfo, usize)], read_as: ReadAs) -> (Vec<Vec<Option<String>>>, Vec<Problem>) {
    let mut problems = Vec::new();
    let out = rows
        .iter()
        .map(|(row, line, values)| {
            columns
                .iter()
                .map(|(c, from)| match convert(values.get(*from).unwrap_or(&RawValue::Null), c.class, read_as) {
                    Ok(v) => v,
                    Err(e) => {
                        if problems.len() < MAX_PROBLEMS {
                            problems.push(Problem { row: *row, line: Some(*line), column: c.name.clone(), message: e.0 });
                        }
                        None
                    }
                })
                .collect()
        })
        .collect();
    (out, problems)
}

/// What the server stored of the preview's rows, and the values it refused.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Stored {
    /// One row per row given, in order, one value per column; a refused row is all `None`.
    pub rows: Vec<Vec<Option<String>>>,
    /// For each row given that the server refused: its index and the first column it refused,
    /// with the server's words (`None` when no single cell fails alone).
    pub refused: Vec<(usize, Option<String>, String)>,
}

fn words(e: &DbError) -> String {
    match e {
        DbError::Server(s) => s.message.clone(),
        other => other.to_string(),
    }
}

/// The preview on `conn`: in one transaction that is rolled back, a temporary table with the
/// target's `columns` and their types (no default, no constraint, no sequence) takes each row
/// (under a savepoint where a failed statement ends the transaction), each refused row's cells
/// are tried one at a time to name the column, and the stored rows are read back. The target is
/// never written. `rows` hold one value per column.
pub async fn preview_on(
    conn: &Arc<dyn Connection>,
    table: &TableRef,
    columns: &[&ColumnInfo],
    rows: &[Vec<Option<String>>],
) -> Result<Stored, DbError> {
    let d = conn.dialect();
    let sql = |e: dbee_sql::insert::ImportSqlError| DbError::Other(e.to_string());
    let limits = Limits { max_rows: 200, max_bytes: 64 * 1024 * 1024 };
    let run = |s: String| async move { conn.run(&s, limits).await };
    // SQLite: a plain BEGIN, not the import's BEGIN IMMEDIATE. The preview writes only to its
    // temporary table, which lives in the connection's own temporary database, so it takes no
    // write lock on the file and never waits for, or blocks, the user's own writes.
    let begin = if d == Dialect::Sqlite { "BEGIN" } else { d.begin_write() };
    run(begin.to_string()).await?;
    let result = async {
        for s in preview_create(d, table, columns).map_err(sql)? {
            run(s).await?;
        }
        let guarded = d == Dialect::Postgres;
        let mut stored = Stored::default();
        let mut refused_at = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let seq = u64::try_from(i).unwrap_or(u64::MAX);
            let insert = match preview_insert(d, &table.schema, seq, columns, row) {
                Ok(s) => s,
                Err(e) => {
                    stored.refused.push((i, None, e.to_string()));
                    refused_at.push(i);
                    continue;
                }
            };
            if let Err(e) = attempt(conn, guarded, insert, limits).await? {
                // The cells one at a time, each under a number of its own past the rows': the first
                // one refused names the column. They are deleted before the rows are read back.
                let mut column = None;
                for (c, v) in columns.iter().zip(row) {
                    let one = preview_insert(d, &table.schema, PROBE.saturating_add(seq), &[*c], std::slice::from_ref(v)).map_err(sql)?;
                    if attempt(conn, guarded, one, limits).await?.is_err() {
                        column = Some(c.name.clone());
                        break;
                    }
                }
                stored.refused.push((i, column, words(&e)));
                refused_at.push(i);
            }
        }
        let temp = preview_table(d, &table.schema).map_err(sql)?;
        let seq_name = d.ident(PREVIEW_SEQ).map_err(|e| DbError::Other(e.to_string()))?;
        run(format!("DELETE FROM {temp} WHERE {seq_name} >= {PROBE}")).await?;
        let read = run(preview_select(d, &table.schema, columns).map_err(sql)?).await?;
        let mut back = read.rows.into_iter();
        for i in 0..rows.len() {
            stored.rows.push(if refused_at.contains(&i) {
                vec![None; columns.len()]
            } else {
                back.next().unwrap_or_else(|| vec![None; columns.len()])
            });
        }
        Ok::<Stored, DbError>(stored)
    }
    .await;
    // The rollback ends the temporary table on Postgres and SQLite; MySQL keeps it until dropped.
    let rollback = run("ROLLBACK".to_string()).await;
    if d == Dialect::MySql {
        let _ = run(preview_drop(d, &table.schema).map_err(sql)?).await;
    }
    let stored = result?;
    rollback?;
    Ok(stored)
}

/// Runs `insert`, under a savepoint when `guarded`: the outer error is the connection's, the inner
/// the statement's refusal.
async fn attempt(conn: &Arc<dyn Connection>, guarded: bool, insert: String, limits: Limits) -> Result<Result<(), DbError>, DbError> {
    if guarded {
        conn.run("SAVEPOINT dbee_row", limits).await?;
    }
    match conn.run(&insert, limits).await {
        Ok(_) => {
            if guarded {
                conn.run("RELEASE SAVEPOINT dbee_row", limits).await?;
            }
            Ok(Ok(()))
        }
        Err(e @ DbError::Server(_)) => {
            if guarded {
                conn.run("ROLLBACK TO SAVEPOINT dbee_row", limits).await?;
            }
            Ok(Err(e))
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbee_core::{Generated, TypeClass};

    fn col(name: &str, not_null: bool, generated: Generated) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            type_sql: "text".into(),
            base_type: "text".into(),
            class: TypeClass::Text,
            not_null,
            has_default: false,
            generated,
            hidden: false,
            type_label: String::new(),
            operators: dbee_core::Operators::Unnamed,
        }
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn matching_by_name_then_by_hand() {
        let table = [col("Id", true, Generated::No), col("note", false, Generated::No), col("total", false, Generated::Expression)];
        let file = names(&["id", "note", "total", "extra"]);
        let m = match_columns(&file, &table, &[], true).unwrap();
        assert_eq!(m.by_name, vec![("Id".into(), Some(0)), ("note".into(), Some(1)), ("total".into(), None)]);
        assert_eq!((m.unused, m.needs_value), (vec![2, 3], Vec::<String>::new()));
        // Case counts where the engine's names keep it.
        let m = match_columns(&file, &table, &[], false).unwrap();
        assert_eq!(m.needs_value, vec!["Id".to_string()]);
        // One file column feeds two table columns; a column may take its default.
        let given = [("note".to_string(), Source::Name("extra".into())), ("Id".to_string(), Source::Index(3))];
        let m = match_columns(&file, &table, &given, true).unwrap();
        assert_eq!(m.applied, vec![("Id".into(), Some(3)), ("note".into(), Some(3)), ("total".into(), None)]);
        assert_eq!(m.unused, vec![0, 1, 2]);
        let m = match_columns(&file, &table, &[("Id".to_string(), Source::Default)], true).unwrap();
        assert_eq!(m.needs_value, vec!["Id".to_string()]);
    }

    #[test]
    fn each_refusal_names_its_column_and_why() {
        let table = [col("a", false, Generated::No), col("g", false, Generated::Expression)];
        let file = names(&["a", "b", "b"]);
        for (given, column, why) in [
            (vec![("x".to_string(), Source::Default)], "x", "noSuchColumn"),
            (vec![("a".to_string(), Source::Default), ("a".to_string(), Source::Index(0))], "a", "twice"),
            (vec![("a".to_string(), Source::Name("c".into()))], "a", "noSuchFileColumn"),
            (vec![("a".to_string(), Source::Index(3))], "a", "noSuchFileColumn"),
            (vec![("a".to_string(), Source::Name("b".into()))], "a", "ambiguousFileColumn"),
            (vec![("g".to_string(), Source::Index(0))], "g", "generated"),
        ] {
            assert_eq!(match_columns(&file, &table, &given, false), Err(BadMapping { column: column.into(), why }), "{why}");
        }
    }
}
