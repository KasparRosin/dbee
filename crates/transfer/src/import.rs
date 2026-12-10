//! The file side of an import and its preview: a CSV, JSON or JSON Lines file read into its
//! column names, its first records and a count of the rest ([`read_file`]); the file's columns
//! matched with the table's ([`match_columns`]); and the preview on the server, which writes the
//! first rows into a temporary table shaped like the target and reads back what it stored
//! ([`preview_on`]), the target left as it was; and the import itself ([`import_rows`]).

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dbee_core::ColumnInfo;
use dbee_core::TableRef;
use dbee_core::formats::convert::{ReadAs, convert_from};
use dbee_core::formats::csv::CsvReader;
use dbee_core::formats::encoding::{DETECT_BYTES, Decoded, Detected, Encoding, detect};
use dbee_core::formats::json::JsonReader;
use dbee_core::formats::jsonl::JsonLinesReader;
use dbee_core::formats::read::{RawValue, ReadError, ReadErrorKind, ReadLimits};
use dbee_core::formats::sniff::{Sniffed, sniff_csv, sniff_values};
use dbee_driver::ApplyGate;
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{Connection, DbError, Limits};
use dbee_sql::Dialect;
use dbee_sql::ddl::{NewColumn, name_key, preview_create_new};
use dbee_sql::insert::{
    BATCH_BYTES, BATCH_ROWS, ImportSqlError, Row, insert_rows, preselect_keys, preview_create, preview_drop, preview_insert, preview_insert_rows,
    preview_select, preview_table, seq_name, sequence_catch_up, sequence_privilege, update_rows,
};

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
    /// The encoding it was read in, and whether it starts with that encoding's byte order mark.
    pub encoding: Detected,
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

/// The encoding `path` is read in: `given`, or what its first bytes say ([`detect`]); and whether
/// it starts with that encoding's byte order mark. UTF-16 given without an order takes the one
/// its mark says, else little-endian.
pub fn file_encoding(path: &Path, given: Option<Encoding>) -> Result<Detected, ReadError> {
    let mut f = File::open(path).map_err(|e| io_error(&e))?;
    let mut head = vec![0u8; DETECT_BYTES];
    let mut filled = 0;
    while filled < head.len() {
        let n = f.read(head.get_mut(filled..).unwrap_or_default()).map_err(|e| io_error(&e))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    head.truncate(filled);
    let marked = |encoding: Encoding, mark: &[u8]| Detected { encoding, bom: head.starts_with(mark) };
    Ok(match given {
        None => detect(&head),
        Some(Encoding::Utf16) if head.starts_with(&[0xFE, 0xFF]) => Detected { encoding: Encoding::Utf16Be, bom: true },
        Some(Encoding::Utf16 | Encoding::Utf16Le) => marked(Encoding::Utf16Le, &[0xFF, 0xFE]),
        Some(Encoding::Utf16Be) => marked(Encoding::Utf16Be, &[0xFE, 0xFF]),
        Some(Encoding::Utf8) => marked(Encoding::Utf8, &[0xEF, 0xBB, 0xBF]),
        Some(other) => Detected { encoding: other, bom: false },
    })
}

/// `source`'s text as UTF-8: as it is in UTF-8 (the readers check it), else decoded.
fn text_of<R: Read + Send + 'static>(source: R, encoding: Encoding) -> Box<dyn Read + Send> {
    match encoding {
        Encoding::Utf8 => Box::new(source),
        other => Box::new(Decoded::new(source, other)),
    }
}

/// The start of the file as text, cut at its last whole character (and a byte order mark left out).
fn sample(path: &Path, encoding: Encoding) -> Result<String, ReadError> {
    let mut f = text_of(File::open(path).map_err(|e| io_error(&e))?, encoding);
    let mut buf = vec![0u8; SAMPLE_BYTES];
    let mut filled = 0;
    while filled < buf.len() {
        let n = match f.read(buf.get_mut(filled..).unwrap_or_default()) {
            Ok(n) => n,
            // The text up to a character the encoding does not hold: the readers name its place.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => 0,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_error(&e)),
        };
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
/// `encoding`: the one the user chose; `None` detects it ([`file_encoding`]).
pub fn read_file(path: &Path, kind: FileKind, delimiter: Option<u8>, keep: usize, encoding: Option<Encoding>) -> Result<FileRead, ReadError> {
    read_file_seeing(path, kind, delimiter, keep, encoding, SCAN_BYTES, None)
}

/// [`read_file`] up to `scan_bytes` in place of [`SCAN_BYTES`], with `seen` given each record the
/// scan reads: the column names so far and the record's values for them (a key a JSON record
/// lacks is NULL).
pub fn read_file_seeing(
    path: &Path,
    kind: FileKind,
    delimiter: Option<u8>,
    keep: usize,
    encoding: Option<Encoding>,
    scan_bytes: u64,
    mut seen: Option<&mut dyn FnMut(&[String], &[RawValue])>,
) -> Result<FileRead, ReadError> {
    let found = file_encoding(path, encoding)?;
    let sample = sample(path, found.encoding)?;
    let file = File::open(path).map_err(|e| io_error(&e))?;
    let read = Arc::new(AtomicU64::new(0));
    let source = text_of(BufReader::new(Counted { inner: file, read: Arc::clone(&read) }), found.encoding);
    let started = Instant::now();
    let more = || read.load(Ordering::Relaxed) < scan_bytes && started.elapsed() < SCAN_TIME;
    let mut out = FileRead {
        bom: false,
        encoding: found,
        sniffed: Sniffed::default(),
        columns: Vec::new(),
        rows: Vec::new(),
        records: 0,
        complete: false,
        error: None,
    };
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
                        if let Some(f) = seen.as_mut() {
                            f(&out.columns, &r.values);
                        }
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
                        if let Some(f) = seen.as_mut() {
                            let aligned: Vec<RawValue> = out
                                .columns
                                .iter()
                                .map(|c| r.fields.iter().find(|(k, _)| k == c).map_or(RawValue::Null, |(_, v)| v.clone()))
                                .collect();
                            f(&out.columns, &aligned);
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

/// A reader that could not start: a byte that is not UTF-8, or a UTF-8 character the file's end
/// cuts, is what the file holds, kept as [`FileRead::error`] with no columns; any other failure is
/// the file's error.
fn not_utf8(e: ReadError, mut out: FileRead) -> Result<FileRead, ReadError> {
    if !matches!(e.kind, ReadErrorKind::NotUtf8 | ReadErrorKind::Cut("UTF-8")) {
        return Err(e);
    }
    out.error = Some(e);
    Ok(out)
}

/// The most values of one column the scan for a new table remembers to find a key's value twice.
pub const KEY_VALUES: usize = 1_000_000;

/// What the scan for a new table found of a file column that may be the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCheck {
    /// No value twice and none empty in the records read (the first [`KEY_VALUES`] values are
    /// compared).
    Unique,
    /// Record `row` has a value an earlier record has.
    Twice { row: u64 },
    /// Record `row` has no value (NULL or empty).
    Empty { row: u64 },
}

/// What the scan of a file for a new table found, per file column in file order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewScan {
    /// What the column's values are.
    pub guesses: Vec<dbee_core::formats::infer::ColumnGuess>,
    /// For a column checked as a key: whether its values can be one.
    pub keys: Vec<Option<KeyCheck>>,
}

/// One column's values seen as a key, by a 128-bit hash of each (as the engine compares text:
/// MySQL ignores case and trailing spaces).
struct KeySeen {
    seen: std::collections::HashSet<u128>,
    check: KeyCheck,
}

fn hash128(v: &str) -> u128 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let half = |salt: u8| {
        let mut h = DefaultHasher::new();
        salt.hash(&mut h);
        v.hash(&mut h);
        h.finish()
    };
    (u128::from(half(0)) << 64) | u128::from(half(1))
}

/// The file columns whose values the scan for a new table checks as a key.
#[derive(Clone, Debug, Default)]
pub struct KeysToCheck {
    /// File columns by name.
    pub names: Vec<String>,
    /// Also each file column named `id`, as the engine compares names.
    pub id: bool,
}

/// [`read_file`] for an import into a new table: also what each column's values are, read as
/// `read_as` says, and for each column of `check` whether its values can be the table's key.
pub fn scan_for_new_table(
    path: &Path,
    kind: FileKind,
    delimiter: Option<u8>,
    keep: usize,
    encoding: Option<Encoding>,
    read_as: ReadAs,
    d: Dialect,
    check: &KeysToCheck,
    scan_bytes: u64,
) -> Result<(FileRead, NewScan), ReadError> {
    use dbee_core::formats::infer::Infer;
    let mut infer: Vec<Infer> = Vec::new();
    let mut seen: Vec<Option<KeySeen>> = Vec::new();
    let mut row = 0u64;
    let id_key = name_key(d, "id");
    let tracked = |name: &str| check.names.iter().any(|k| k == name) || (check.id && name_key(d, name) == id_key);
    let mut visit = |columns: &[String], values: &[RawValue]| {
        row = row.saturating_add(1);
        while infer.len() < columns.len() {
            let name = columns.get(infer.len()).map(String::as_str).unwrap_or_default();
            seen.push(tracked(name).then(|| KeySeen { seen: std::collections::HashSet::new(), check: KeyCheck::Unique }));
            infer.push(Infer::new(read_as));
        }
        for (i, v) in values.iter().enumerate() {
            if let Some(inf) = infer.get_mut(i) {
                inf.add(v);
            }
            let Some(Some(k)) = seen.get_mut(i) else { continue };
            if k.check != KeyCheck::Unique {
                continue;
            }
            let text = match v {
                RawValue::Null => None,
                RawValue::Text(t) | RawValue::Number(t) | RawValue::Json(t) => Some(t.clone()),
                RawValue::Bool(b) => Some(b.to_string()),
            };
            match text.filter(|t| !t.is_empty()) {
                None => k.check = KeyCheck::Empty { row },
                Some(t) => {
                    let t = if d == Dialect::MySql { t.trim_end_matches(' ').to_lowercase() } else { t };
                    let h = hash128(&t);
                    if k.seen.contains(&h) {
                        k.check = KeyCheck::Twice { row };
                    } else if k.seen.len() < KEY_VALUES {
                        k.seen.insert(h);
                    }
                }
            }
        }
    };
    let read = read_file_seeing(path, kind, delimiter, keep, encoding, scan_bytes, Some(&mut visit))?;
    let n = read.columns.len();
    let mut guesses: Vec<_> = infer.iter().map(Infer::guess).collect();
    guesses.resize(n, Infer::new(read_as).guess());
    let mut keys: Vec<Option<KeyCheck>> = seen.into_iter().map(|k| k.map(|k| k.check)).collect();
    // A column of which no record was read (the first record is larger than the scan's part)
    // stays `None`: the scan knows nothing of it, and the import checks every row's key value.
    keys.resize(n, None);
    Ok((read, NewScan { guesses, keys }))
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
    /// case), or `None`; a computed column takes none, and neither does a column whose name the
    /// file has more than once.
    pub by_name: Vec<(String, Option<usize>)>,
    /// `by_name` with each of the caller's entries applied.
    pub applied: Vec<(String, Option<usize>)>,
    /// File columns no table column takes.
    pub unused: Vec<usize>,
    /// NOT NULL columns without a default that are not computed and have no source.
    pub needs_value: Vec<String>,
    /// Table columns whose name the file has more than once and that `given` does not name.
    pub twice_in_file: Vec<String>,
}

/// A column the engine computes from an expression: it takes no value.
fn computed(c: &ColumnInfo) -> bool {
    c.generated == dbee_core::Generated::Expression
}

/// The `file` columns named as `c` is (`fold` ignores ASCII case); none for a computed column.
fn named_as(file: &[String], c: &ColumnInfo, fold: bool) -> Vec<usize> {
    if computed(c) {
        return Vec::new();
    }
    let key = |s: &str| if fold { s.to_ascii_lowercase() } else { s.to_owned() };
    file.iter().enumerate().filter(|(_, f)| key(f.as_str()) == key(c.name.as_str())).map(|(i, _)| i).collect()
}

/// Matches `file` columns with the `table`'s: by name, then each of `given` (a table column
/// and where its values come from) in turn. One file column may feed several table columns.
pub fn match_columns(file: &[String], table: &[ColumnInfo], given: &[(String, Source)], fold: bool) -> Result<Matching, BadMapping> {
    // A name the file has twice matches neither column: which one is the caller's choice.
    let by_name: Vec<(String, Option<usize>)> = table
        .iter()
        .map(|c| match named_as(file, c, fold).as_slice() {
            [i] => (c.name.clone(), Some(*i)),
            _ => (c.name.clone(), None),
        })
        .collect();
    let twice_in_file =
        table.iter().filter(|c| named_as(file, c, fold).len() > 1 && !given.iter().any(|(g, _)| *g == c.name)).map(|c| c.name.clone()).collect();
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
    Ok(Matching { by_name, applied, unused, needs_value, twice_in_file })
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
/// a source, each converted for its column ([`convert_from`]; `json_file` for a JSON or JSON
/// Lines file): the rows and the values that could not
/// be converted.
pub fn converted(
    rows: &[(u64, u64, Vec<RawValue>)],
    columns: &[(&ColumnInfo, usize)],
    read_as: ReadAs,
    json_file: bool,
) -> (Vec<Vec<Option<String>>>, Vec<Problem>) {
    let mut problems = Vec::new();
    let out = rows
        .iter()
        .map(|(row, line, values)| {
            columns
                .iter()
                .map(|(c, from)| match convert_from(values.get(*from).unwrap_or(&RawValue::Null), c.class, read_as, json_file) {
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
    let seq = seq_of(d, columns);
    let create = preview_create(d, table, columns, &seq).map_err(|e| DbError::Other(e.to_string()))?;
    preview_with(conn, &table.schema, create, &seq, columns, rows).await
}

/// The preview of a new table in `schema` on `conn`: as [`preview_on`], the temporary table made
/// with `new`'s names and chosen types (`columns` are the same columns as [`ddl::column_info`]
/// reads them).
///
/// [`ddl::column_info`]: dbee_sql::ddl::column_info
pub async fn preview_new_on(
    conn: &Arc<dyn Connection>,
    schema: &str,
    new: &[NewColumn],
    columns: &[&ColumnInfo],
    rows: &[Vec<Option<String>>],
) -> Result<Stored, DbError> {
    let d = conn.dialect();
    let seq = seq_of(d, columns);
    let create = preview_create_new(d, schema, new, &seq).map_err(|e| DbError::Other(e.to_string()))?;
    preview_with(conn, schema, create, &seq, columns, rows).await
}

/// The preview table's order column for `columns`: one no column is named.
fn seq_of(d: Dialect, columns: &[&ColumnInfo]) -> String {
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    seq_name(d, &names)
}

async fn preview_with(
    conn: &Arc<dyn Connection>,
    schema: &str,
    create: Vec<String>,
    seq_column: &str,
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
        for s in create {
            run(s).await?;
        }
        let guarded = d == Dialect::Postgres;
        let mut stored = Stored::default();
        let mut refused_at = Vec::new();
        // Each row's statement; a value no literal holds (a NUL on Postgres) refuses its row here.
        let mut ready = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            match preview_insert(d, schema, seq_column, u64::try_from(i).unwrap_or(u64::MAX), columns, row) {
                Ok(s) => ready.push((i, s)),
                Err(e) => {
                    stored.refused.push((i, None, e.to_string()));
                    refused_at.push(i);
                }
            }
        }
        // The rows in one statement; only when the server refuses it, a row at a time, to name
        // each row it refuses. A refused statement stored nothing (on MySQL the table is emptied
        // first all the same, in case its engine keeps the rows before the refused one).
        let all: Vec<(u64, &[Option<String>])> =
            ready.iter().filter_map(|(i, _)| Some((u64::try_from(*i).ok()?, rows.get(*i)?.as_slice()))).collect();
        let one_go =
            all.is_empty() || attempt(conn, guarded, preview_insert_rows(d, schema, seq_column, columns, &all).map_err(sql)?, limits).await?.is_ok();
        if !one_go && d == Dialect::MySql {
            run(format!("DELETE FROM {}", preview_table(d, schema).map_err(sql)?)).await?;
        }
        for (i, insert) in ready.into_iter().filter(|_| !one_go) {
            let seq = u64::try_from(i).unwrap_or(u64::MAX);
            let Some(row) = rows.get(i) else { continue };
            if let Err(e) = attempt(conn, guarded, insert, limits).await? {
                // The cells one at a time, each under a number of its own past the rows': the first
                // one refused names the column. They are deleted before the rows are read back.
                let mut column = None;
                for (c, v) in columns.iter().zip(row) {
                    let one = preview_insert(d, schema, seq_column, PROBE.saturating_add(seq), &[*c], std::slice::from_ref(v)).map_err(sql)?;
                    if attempt(conn, guarded, one, limits).await?.is_err() {
                        column = Some(c.name.clone());
                        break;
                    }
                }
                stored.refused.push((i, column, words(&e)));
                refused_at.push(i);
            }
        }
        stored.refused.sort_by_key(|r| r.0);
        let temp = preview_table(d, schema).map_err(sql)?;
        let order = d.ident(seq_column).map_err(|e| DbError::Other(e.to_string()))?;
        run(format!("DELETE FROM {temp} WHERE {order} >= {PROBE}")).await?;
        let read = run(preview_select(d, schema, seq_column, columns).map_err(sql)?).await?;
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
        let _ = run(preview_drop(d, schema).map_err(sql)?).await;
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

// ---- the import --------------------------------------------------------------------------------

/// What a row whose key the table holds already does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SameKey {
    /// The import fails at the first one.
    Stop,
    /// It is written over the table's row.
    Update,
    /// It is left out.
    Skip,
}

/// One import into an existing table, or into a new one that `create` makes.
#[derive(Clone, Debug)]
pub struct ImportPlan {
    /// The `CREATE TABLE` of a new table: run in the import's transaction where the engine undoes
    /// it on rollback, else (MySQL, MariaDB) on its own before it, and the table dropped again
    /// when the import fails or is stopped.
    pub create: Option<String>,
    pub path: std::path::PathBuf,
    pub kind: FileKind,
    pub delimiter: Option<u8>,
    /// The encoding the preview read the file in.
    pub encoding: Encoding,
    pub read_as: ReadAs,
    pub table: TableRef,
    /// The file's column names, as the preview read them (a JSON record's values are found by them).
    pub file_columns: Vec<String>,
    /// A value holding a NUL is refused before it is sent (the engine cannot store one).
    pub refuse_nul: bool,
    /// The table columns that take a value, each with the file column it comes from.
    pub columns: Vec<(ColumnInfo, usize)>,
    /// The key's columns, as indexes into `columns`, when every one of them takes a value;
    /// empty: rows are added.
    pub key: Vec<usize>,
    pub same_key: SameKey,
}

/// A sequence an import left where it stood, for the warning `sequenceNotAdvanced`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceLeft {
    /// The fed column the sequence gives values to.
    pub column: String,
    /// The column's default takes values from a sequence the column does not own; else the
    /// session may not move the sequence or read where it stands.
    pub not_owned: bool,
}

/// What an import did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub inserted: u64,
    pub updated: u64,
    pub skipped: u64,
}

/// Why an import failed. It wrote nothing, except [`ImportFailed::CommitUnknown`], which may
/// have stored every row.
#[derive(Clone, Debug, PartialEq)]
pub enum ImportFailed {
    /// The file could not be read at this point.
    Read(ReadError),
    /// A value the converter refuses.
    Value(Problem),
    /// A row with no value in a new table's key column.
    KeyMissing(Problem),
    /// `SameKey::Stop` met a key the table holds: its record, line and key values, and the record
    /// and line of the file's earlier row with that key when the file has one (then the table
    /// holds it from that row).
    SameKey { row: u64, line: u64, key: Vec<(String, Option<String>)>, first: Option<(u64, u64)> },
    /// The server refused a row: the record and line, the first column whose value fails alone
    /// (`None` when none does), and the server's error. `rows` is the batch's first and last record
    /// when no single row fails alone (a key twice across the batch).
    Server { row: Option<u64>, line: Option<u64>, rows: (u64, u64), column: Option<String>, error: Box<DbError> },
    /// The connection or the transaction failed.
    Db(DbError),
    /// The import failed as `first` says, and the new table it had made could not be dropped.
    NotDropped { first: Box<ImportFailed>, error: DbError },
    /// Stopped before COMMIT: rolled back.
    Cancelled,
    /// The COMMIT was sent and its answer did not come (the connection or the tunnel failed): the
    /// rows, and a new table, may or may not be stored.
    CommitUnknown(DbError),
}

/// One batch of the file: each record's number, line and values for the plan's columns.
struct Batch {
    rows: Vec<(u64, u64, Vec<Option<String>>)>,
}

/// The file reader's message to the import: a batch, or the end of the file.
enum ReaderMessage {
    Batch(Batch),
    End,
}

/// Reads the file on a thread of its own and sends it a batch at a time, at most [`BATCH_ROWS`]
/// rows and about [`BATCH_BYTES`] of values; the last message is [`ReaderMessage::End`], or a read or
/// conversion failure.
fn batches(plan: &ImportPlan) -> tokio::sync::mpsc::Receiver<Result<ReaderMessage, ImportFailed>> {
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let plan = plan.clone();
    std::thread::spawn(move || {
        let send = |m| tx.blocking_send(m).is_ok();
        let mut records = match records(&plan.path, plan.kind, plan.delimiter, plan.encoding, &plan.file_columns) {
            Ok(r) => r,
            Err(e) => {
                send(Err(ImportFailed::Read(e)));
                return;
            }
        };
        let mut batch = Batch { rows: Vec::new() };
        let mut bytes = 0usize;
        loop {
            match records.next() {
                Ok(None) => {
                    if batch.rows.is_empty() || send(Ok(ReaderMessage::Batch(batch))) {
                        send(Ok(ReaderMessage::End));
                    }
                    return;
                }
                Err(e) => {
                    send(Err(ImportFailed::Read(e)));
                    return;
                }
                Ok(Some((row, line, values))) => {
                    let mut out = Vec::with_capacity(plan.columns.len());
                    for (c, from) in &plan.columns {
                        match convert_from(values.get(*from).unwrap_or(&RawValue::Null), c.class, plan.read_as, plan.kind != FileKind::Csv) {
                            Ok(Some(v)) if plan.refuse_nul && v.contains('\0') => {
                                let message = "holds a NUL character, which an import into this database cannot write".to_string();
                                send(Err(ImportFailed::Value(Problem { row, line: Some(line), column: c.name.clone(), message })));
                                return;
                            }
                            Ok(v) => {
                                bytes = bytes.saturating_add(v.as_ref().map_or(4, String::len));
                                out.push(v);
                            }
                            Err(e) => {
                                send(Err(ImportFailed::Value(Problem { row, line: Some(line), column: c.name.clone(), message: e.0 })));
                                return;
                            }
                        }
                    }
                    // A new table's key needs a value in every row: checked here, before the row is
                    // sent, as the scan that planned the table may have stopped before this row.
                    if plan.create.is_some()
                        && let Some((c, _)) = plan.key.iter().find(|k| out.get(**k).is_none_or(Option::is_none)).and_then(|k| plan.columns.get(*k))
                    {
                        let message = "has no value, and the table's key needs one in every row".to_owned();
                        send(Err(ImportFailed::KeyMissing(Problem { row, line: Some(line), column: c.name.clone(), message })));
                        return;
                    }
                    batch.rows.push((row, line, out));
                    if batch.rows.len() >= BATCH_ROWS || bytes >= BATCH_BYTES {
                        if !send(Ok(ReaderMessage::Batch(std::mem::replace(&mut batch, Batch { rows: Vec::new() })))) {
                            return;
                        }
                        bytes = 0;
                    }
                }
            }
        }
    });
    rx
}

/// The reader's next batch of the file; `None` at the end of the file, which the reader says. A
/// reader that stopped without saying it (its thread died) fails the import.
async fn next_batch(rx: &mut tokio::sync::mpsc::Receiver<Result<ReaderMessage, ImportFailed>>) -> Result<Option<Batch>, ImportFailed> {
    match rx.recv().await {
        Some(Ok(ReaderMessage::Batch(b))) => Ok(Some(b)),
        Some(Ok(ReaderMessage::End)) => Ok(None),
        Some(Err(e)) => Err(e),
        None => Err(ImportFailed::Db(DbError::Other("the file was not read to its end: dbee's reader of it stopped".into()))),
    }
}

/// A file's records one at a time, each with its values in the order of `columns` (a CSV file's
/// header order; a JSON record's values by key, NULL for a key it lacks).
struct Records {
    next: Box<dyn FnMut() -> Result<Option<(u64, u64, Vec<RawValue>)>, ReadError> + Send>,
}

impl Records {
    fn next(&mut self) -> Result<Option<(u64, u64, Vec<RawValue>)>, ReadError> {
        (self.next)()
    }
}

fn records(path: &Path, kind: FileKind, delimiter: Option<u8>, encoding: Encoding, columns: &[String]) -> Result<Records, ReadError> {
    let source = text_of(BufReader::new(File::open(path).map_err(|e| io_error(&e))?), encoding);
    let next: Box<dyn FnMut() -> Result<Option<(u64, u64, Vec<RawValue>)>, ReadError> + Send> = match kind {
        FileKind::Csv => {
            let d = match delimiter {
                Some(d) => d,
                None => sniff_csv(&sample(path, encoding)?).delimiter.byte(),
            };
            let mut r = CsvReader::new(source, d, ReadLimits::FILE)?;
            Box::new(move || Ok(r.next_record()?.map(|rec| (rec.row, rec.line, rec.values))))
        }
        FileKind::Json | FileKind::Jsonl => {
            let columns = columns.to_vec();
            // A key outside `columns` (first met past the part of the file the columns were read
            // from) fails the import: its values are not dropped without a word.
            let align = move |rec: dbee_core::formats::json::JsonRecord| -> Result<(u64, u64, Vec<RawValue>), ReadError> {
                let mut fields = rec.fields;
                let values =
                    columns.iter().map(|c| fields.iter().position(|(k, _)| k == c).map_or(RawValue::Null, |at| fields.swap_remove(at).1)).collect();
                if let Some((key, _)) = fields.into_iter().next() {
                    let key = key.chars().take(200).collect();
                    return Err(ReadError { row: Some(rec.row), line: rec.line, byte: 1, kind: ReadErrorKind::UnknownKey(key) });
                }
                Ok((rec.row, rec.line, values))
            };
            if kind == FileKind::Json {
                let mut r = JsonReader::new(source, ReadLimits::FILE)?;
                Box::new(move || r.next_record()?.map(&align).transpose())
            } else {
                let mut r = JsonLinesReader::new(source, ReadLimits::FILE)?;
                Box::new(move || r.next_record()?.map(&align).transpose())
            }
        }
    };
    Ok(Records { next })
}

const RUN: Limits = Limits { max_rows: BATCH_ROWS + 1, max_bytes: 64 * 1024 * 1024 };

async fn exec(conn: &Arc<dyn Connection>, sql: &str) -> Result<dbee_core::ResultSet, DbError> {
    conn.run(sql, RUN).await
}

/// Rolls the import back once it stopped writing: from then on no stop's cancel is sent
/// ([`ApplyGate::end`]), so none reaches the `ROLLBACK`. True when the import was stopped.
async fn roll_back(conn: &Arc<dyn Connection>, gate: &ApplyGate) -> bool {
    let stopped = gate.end();
    let _ = exec(conn, "ROLLBACK").await;
    stopped
}

/// `e`, a statement's error, as the import ends with it: the stop when the import was stopped
/// (`stopped`), as its cancel ends the statement that runs with the server's interrupt.
fn stopped_or(stopped: bool, e: DbError) -> ImportFailed {
    if stopped { ImportFailed::Cancelled } else { ImportFailed::Db(e) }
}

fn sql_failed(e: ImportSqlError) -> ImportFailed {
    ImportFailed::Db(DbError::Other(e.to_string()))
}

/// The import of `plan` on `conn`, in one transaction: each batch's keys pre-selected (`FOR
/// UPDATE`) when the key takes values from the file, then one multi-row `INSERT` of the new rows
/// and one `UPDATE` of the existing ones (`SameKey::Update`). A batch with a key runs under a
/// savepoint, and when the server refuses it, it runs again a row at a time ([`row_by_row`]),
/// which names a row the server refuses alone. A batch without a key that the server refuses
/// rolls everything back, and is replayed row by row in a new transaction, which is rolled back
/// too, to name the row and its column. Postgres sequences the
/// columns own are moved past the imported values before the COMMIT (a warning when the session
/// may not). A stop marks `gate` cancelled and the caller cancels the statement that runs; once `gate` commits the COMMIT runs to its end
/// with the step `Committing`.
pub async fn import_rows(
    conn: &Arc<dyn Connection>,
    plan: &ImportPlan,
    gate: &ApplyGate,
    progress: &Progress,
) -> Result<(Counts, Vec<SequenceLeft>), ImportFailed> {
    let d = conn.dialect();
    let Some(create) = plan.create.as_deref().filter(|_| !d.transactional_ddl()) else {
        return import_into(conn, plan, gate, progress).await;
    };
    // The CREATE commits on its own: a table the import made and could not fill is dropped. A
    // CREATE the server refused made nothing, so nothing is dropped (a table of that name is not
    // ours). Only the stop's own interrupt ends it as stopped: a CREATE whose answer was lost may
    // have made the table, and stays a failure.
    exec(conn, create).await.map_err(|e| stopped_or(gate.end() && e.is_interrupted(), e))?;
    let outcome = import_into(conn, plan, gate, progress).await;
    let Err(first) = outcome else { return outcome };
    // A COMMIT whose answer was lost may have stored the rows: the table stays.
    if matches!(first, ImportFailed::CommitUnknown(_)) {
        return Err(first);
    }
    let drop = format!("DROP TABLE {}", d.table(&plan.table).map_err(|e| ImportFailed::Db(DbError::Other(e.to_string())))?);
    // No cancel is sent once the import stopped writing; one sent before may still reach the
    // DROP: it is tried again.
    gate.end();
    let mut last = None;
    for _ in 0..3 {
        match exec(conn, &drop).await {
            Ok(_) => return Err(first),
            Err(e) => last = Some(e),
        }
    }
    Err(ImportFailed::NotDropped { first: Box::new(first), error: last.unwrap_or_else(|| DbError::Other(String::new())) })
}

/// The import itself, in one transaction; a new table's `create` first in it where the engine
/// undoes it on rollback.
async fn import_into(
    conn: &Arc<dyn Connection>,
    plan: &ImportPlan,
    gate: &ApplyGate,
    progress: &Progress,
) -> Result<(Counts, Vec<SequenceLeft>), ImportFailed> {
    let d = conn.dialect();
    let mut warnings = Vec::new();
    let columns: Vec<&ColumnInfo> = plan.columns.iter().map(|(c, _)| c).collect();
    let key: Vec<&ColumnInfo> = plan.key.iter().filter_map(|i| columns.get(*i).copied()).collect();
    let set: Vec<&ColumnInfo> = (0..columns.len()).filter(|i| !plan.key.contains(i)).filter_map(|i| columns.get(i).copied()).collect();
    // Sequences: checked before anything is written, moved before the COMMIT.
    let mut sequences: Vec<&ColumnInfo> = Vec::new();
    // A new table's columns own no sequence: only its added id does, which takes no value.
    for c in columns.iter().filter(|c| c.class == dbee_core::TypeClass::Number && plan.create.is_none()) {
        if let Some(check) = sequence_privilege(d, &plan.table, c).map_err(sql_failed)? {
            let found = exec(conn, &check).await.map_err(|e| stopped_or(gate.end(), e))?;
            let fact = |i: usize| found.rows.first().and_then(|r| r.get(i)).and_then(Clone::clone).map(|v| v == "t" || v == "true");
            let (may, not_owned) = (fact(0).unwrap_or(true), fact(1).unwrap_or(false));
            if not_owned || !may {
                warnings.push(SequenceLeft { column: c.name.clone(), not_owned });
            } else {
                sequences.push(*c);
            }
        }
    }
    exec(conn, d.begin_write()).await.map_err(|e| stopped_or(gate.end(), e))?;
    if let Some(create) = plan.create.as_deref().filter(|_| d.transactional_ddl())
        && let Err(e) = exec(conn, create).await
    {
        return Err(stopped_or(roll_back(conn, gate).await, e));
    }
    let mut counts = Counts::default();
    let mut rx = batches(plan);
    let outcome: Result<(), ImportFailed> = async {
        loop {
            let batch = next_batch(&mut rx).await;
            if gate.cancelled() {
                return Err(ImportFailed::Cancelled);
            }
            let Some(batch) = batch? else { break };
            let rows: Vec<Row> = batch.rows.iter().map(|(_, _, v)| v.clone()).collect();
            let split = if key.is_empty() {
                Split { existing: Vec::new(), new: (0..rows.len()).collect(), updating: Vec::new() }
            } else {
                let keys: Vec<Row> = rows.iter().map(|r| plan.key.iter().map(|i| r.get(*i).cloned().flatten()).collect()).collect();
                let found = exec(conn, &preselect_keys(d, &plan.table, &key, &keys).map_err(sql_failed)?).await;
                let found =
                    found.map_err(|e| ImportFailed::Server { row: None, line: None, rows: span(&batch), column: None, error: Box::new(e) })?;
                let found: Vec<(usize, Row)> =
                    found.rows.iter().filter_map(|r| Some((r.first()?.as_deref()?.parse::<usize>().ok()?, r.get(1..)?.to_vec()))).collect();
                split(&keys, &found, plan.same_key == SameKey::Update)
            };
            let existing = &split.existing;
            if plan.same_key == SameKey::Stop
                && let Some(first) = existing.first().and_then(|i| batch.rows.get(*i))
            {
                let values = &first.2;
                let key = plan.key.iter().filter_map(|i| Some((columns.get(*i)?.name.clone(), values.get(*i).cloned().flatten()))).collect();
                return Err(ImportFailed::SameKey { row: first.0, line: first.1, key, first: None });
            }
            let new: Vec<Row> = split.new.iter().filter_map(|i| rows.get(*i).cloned()).collect();
            let mut statements = Vec::new();
            // An UPDATE of one row per key, the file's last: the rows before it are written over.
            let updating = &split.updating;
            if !new.is_empty() {
                statements.push(insert_rows(d, &plan.table, &columns, &new).map_err(sql_failed)?);
            }
            if plan.same_key == SameKey::Update && !updating.is_empty() {
                let old: Vec<Row> = updating
                    .iter()
                    .filter_map(|i| rows.get(*i))
                    .map(|r| {
                        plan.key
                            .iter()
                            .chain((0..columns.len()).filter(|i| !plan.key.contains(i)).collect::<Vec<_>>().iter())
                            .map(|i| r.get(*i).cloned().flatten())
                            .collect()
                    })
                    .collect();
                if let Some(update) = update_rows(d, &plan.table, &key, &set, &old).map_err(sql_failed)? {
                    statements.push(update);
                }
            }
            // A batch with a key runs under a savepoint: when the server refuses it, the batch is
            // undone alone and run again a row at a time, each row's key looked up first, so that
            // keys the server calls equal although the file writes them differently (`1`, `01`;
            // on MySQL `a` and `A `) meet as one key wherever the batches end.
            let guarded = !key.is_empty() && !statements.is_empty();
            // A stop is looked at before each statement: a cancel request that came between two
            // statements found none to stop.
            if gate.cancelled() {
                return Err(ImportFailed::Cancelled);
            }
            if guarded {
                exec(conn, "SAVEPOINT dbee_batch").await.map_err(ImportFailed::Db)?;
            }
            let mut refused = None;
            for s in &statements {
                if gate.cancelled() {
                    return Err(ImportFailed::Cancelled);
                }
                if let Err(e) = exec(conn, s).await {
                    refused = Some(e);
                    break;
                }
            }
            if let Some(e) = refused {
                // A stop cancels the statement that runs: the import ends as stopped.
                if gate.cancelled() {
                    return Err(ImportFailed::Cancelled);
                }
                if !matches!(e, DbError::Server(_)) || ends_the_transaction(&e) {
                    return Err(ImportFailed::Server { row: None, line: None, rows: span(&batch), column: None, error: Box::new(e) });
                }
                if !guarded {
                    let _ = exec(conn, "ROLLBACK").await;
                    return Err(replay(conn, plan, &batch, existing, e).await);
                }
                exec(conn, "ROLLBACK TO SAVEPOINT dbee_batch").await.map_err(ImportFailed::Db)?;
                let one = row_by_row(conn, plan, &batch, gate).await?;
                counts.inserted = counts.inserted.saturating_add(one.inserted);
                counts.updated = counts.updated.saturating_add(one.updated);
                counts.skipped = counts.skipped.saturating_add(one.skipped);
                let _ = exec(conn, "RELEASE SAVEPOINT dbee_batch").await;
                progress.rows.fetch_add(u64::try_from(rows.len()).unwrap_or(u64::MAX), Ordering::Relaxed);
                continue;
            }
            if guarded {
                exec(conn, "RELEASE SAVEPOINT dbee_batch").await.map_err(ImportFailed::Db)?;
            }
            let n = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            let e = u64::try_from(existing.len()).unwrap_or(u64::MAX);
            counts.inserted = counts.inserted.saturating_add(n.saturating_sub(e));
            match plan.same_key {
                // Each held row counts as written, as it would be a row at a time.
                SameKey::Update => counts.updated = counts.updated.saturating_add(e),
                SameKey::Skip | SameKey::Stop => counts.skipped = counts.skipped.saturating_add(e),
            }
            progress.rows.fetch_add(n, Ordering::Relaxed);
        }
        Ok(())
    }
    .await;
    if let Err(failed) = outcome {
        let stopped = roll_back(conn, gate).await;
        return Err(if stopped { ImportFailed::Cancelled } else { with_first(plan, failed).await });
    }
    for c in sequences {
        if let Some(catch_up) = sequence_catch_up(d, &plan.table, c).map_err(sql_failed)?
            && let Err(e) = exec(conn, &catch_up).await
        {
            return Err(stopped_or(roll_back(conn, gate).await, e));
        }
    }
    if !gate.commit() {
        roll_back(conn, gate).await;
        return Err(ImportFailed::Cancelled);
    }
    progress.set_step(Some(Step::Committing));
    match exec(conn, "COMMIT").await {
        Ok(_) => Ok((counts, warnings)),
        // The server answered: a COMMIT it refused rolled the transaction back.
        Err(e @ DbError::Server(_)) => Err(ImportFailed::Db(e)),
        Err(e) => Err(ImportFailed::CommitUnknown(e)),
    }
}

/// `failed`, and when it is STOP meeting a key, the record and line of the file's first row with
/// that key before it: the file is read again from its start, on a thread of its own.
async fn with_first(plan: &ImportPlan, failed: ImportFailed) -> ImportFailed {
    let (row, line, key) = match failed {
        ImportFailed::SameKey { row, line, key, first: None } => (row, line, key),
        other => return other,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (again, values) = (plan.clone(), key.iter().map(|(_, v)| v.clone()).collect::<Row>());
    std::thread::spawn(move || {
        let _ = tx.send(first_with_key(&again, row, &values));
    });
    let first = rx.await.ok().flatten();
    ImportFailed::SameKey { row, line, key, first }
}

/// The record and line of the first row of `plan`'s file before record `row` whose key, converted
/// as the import converts it, is `key`; a number compared by its value (`01` is `1`).
fn first_with_key(plan: &ImportPlan, row: u64, key: &[Option<String>]) -> Option<(u64, u64)> {
    let columns: Vec<&(ColumnInfo, usize)> = plan.key.iter().filter_map(|i| plan.columns.get(*i)).collect();
    let want: Vec<String> = columns.iter().zip(key).map(|((c, _), v)| v.as_deref().map(|v| key_form(c, v))).collect::<Option<_>>()?;
    let mut records = records(&plan.path, plan.kind, plan.delimiter, plan.encoding, &plan.file_columns).ok()?;
    while let Ok(Some((r, line, values))) = records.next() {
        if r >= row {
            return None;
        }
        let k: Option<Vec<String>> = columns
            .iter()
            .map(|(c, from)| {
                let v = convert_from(values.get(*from).unwrap_or(&RawValue::Null), c.class, plan.read_as, plan.kind != FileKind::Csv);
                v.ok().flatten().map(|v| key_form(c, &v))
            })
            .collect();
        if k.as_ref() == Some(&want) {
            return Some((r, line));
        }
    }
    None
}

/// A key value as [`first_with_key`] compares it: a number column's without a `+`, zeros before
/// it or zeros after its point.
fn key_form(c: &ColumnInfo, v: &str) -> String {
    if c.class != dbee_core::TypeClass::Number {
        return v.to_owned();
    }
    let t = v.trim();
    let (sign, t) = match t.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", t.strip_prefix('+').unwrap_or(t)),
    };
    let (whole, fraction) = t.split_once('.').unwrap_or((t, ""));
    let (whole, fraction) = (whole.trim_start_matches('0'), fraction.trim_end_matches('0'));
    let whole = if whole.is_empty() { "0" } else { whole };
    if fraction.is_empty() { format!("{sign}{whole}") } else { format!("{sign}{whole}.{fraction}") }
}

/// How the rows of one batch go: `existing` (ascending) are the rows whose key the table holds or
/// an earlier row of the batch has; `new` the others; `updating` the existing rows an UPDATE
/// writes: of the rows of one key, the file's last.
struct Split {
    existing: Vec<usize>,
    new: Vec<usize>,
    updating: Vec<usize>,
}

/// The [`Split`] of a batch whose rows have the key values `keys`, as the file writes them.
/// `found` holds each row (its number in the batch) whose key the table holds, with that key as
/// the table stores it: rows the file writes apart (`01`, `1`) are of one key when they meet one
/// stored row. A key the batch holds twice and the table does not is one key when the file writes
/// it the same; a key with a NULL equals no other.
fn split(keys: &[Row], found: &[(usize, Row)], update: bool) -> Split {
    let mut stored: Vec<Option<&Row>> = vec![None; keys.len()];
    for (n, k) in found {
        if let Some(s) = stored.get_mut(*n) {
            *s = Some(k);
        }
    }
    // Each row's key: as the table stores it (`true`), or as the file writes it.
    let key_of = |i: usize| stored.get(i).copied().flatten().map(|s| (true, s)).or_else(|| keys.get(i).map(|k| (false, k)));
    let mut seen = std::collections::HashSet::new();
    let mut last = std::collections::HashMap::new();
    let (mut existing, mut new) = (Vec::new(), Vec::new());
    for (i, k) in keys.iter().enumerate() {
        let again = k.iter().all(Option::is_some) && !seen.insert(k);
        if stored.get(i).copied().flatten().is_some() || again {
            existing.push(i);
            last.insert(key_of(i), i);
        } else {
            new.push(i);
        }
    }
    let updating = if update { existing.iter().copied().filter(|i| last.get(&key_of(*i)) == Some(i)).collect() } else { Vec::new() };
    Split { existing, new, updating }
}

/// The first and last record of a batch.
fn span(b: &Batch) -> (u64, u64) {
    (b.rows.first().map_or(0, |r| r.0), b.rows.last().map_or(0, |r| r.0))
}

/// MySQL's errors after which InnoDB may have rolled the transaction back already: a deadlock
/// (1213), a lock wait timeout (1205), a savepoint that is gone (1305). The import ends on them
/// with no replay.
fn ends_the_transaction(e: &DbError) -> bool {
    matches!(e, DbError::Server(s) if ["1213", "1205", "1305"].contains(&s.code.as_str()))
}

/// After the rollback, the failing batch again in a transaction of its own, a row at a time under
/// a savepoint, to name the first row the server refuses and, tried a cell at a time in the
/// preview's temporary table, its column; rolled back at the end. No single row failing alone (a
/// key twice in the batch) names the batch's records with the server's first error.
async fn replay(conn: &Arc<dyn Connection>, plan: &ImportPlan, batch: &Batch, existing: &[usize], first: DbError) -> ImportFailed {
    let d = conn.dialect();
    let columns: Vec<&ColumnInfo> = plan.columns.iter().map(|(c, _)| c).collect();
    let key: Vec<&ColumnInfo> = plan.key.iter().filter_map(|i| columns.get(*i).copied()).collect();
    let others: Vec<usize> = (0..columns.len()).filter(|i| !plan.key.contains(i)).collect();
    let set: Vec<&ColumnInfo> = others.iter().filter_map(|i| columns.get(*i).copied()).collect();
    let whole = ImportFailed::Server { row: None, line: None, rows: span(batch), column: None, error: Box::new(first) };
    if exec(conn, d.begin_write()).await.is_err() {
        return whole;
    }
    if let Some(create) = plan.create.as_deref().filter(|_| d.transactional_ddl())
        && exec(conn, create).await.is_err()
    {
        let _ = exec(conn, "ROLLBACK").await;
        return whole;
    }
    let mut found = None;
    for (i, (row, line, values)) in batch.rows.iter().enumerate() {
        let is_old = existing.contains(&i);
        let statement = if is_old {
            match plan.same_key {
                SameKey::Skip | SameKey::Stop => continue,
                SameKey::Update => {
                    let ordered: Row = plan.key.iter().chain(others.iter()).map(|c| values.get(*c).cloned().flatten()).collect();
                    match update_rows(d, &plan.table, &key, &set, &[ordered]) {
                        Ok(Some(s)) => s,
                        _ => continue,
                    }
                }
            }
        } else {
            match insert_rows(d, &plan.table, &columns, std::slice::from_ref(values)) {
                Ok(s) => s,
                Err(_) => continue,
            }
        };
        if exec(conn, "SAVEPOINT dbee_row").await.is_err() {
            break;
        }
        match exec(conn, &statement).await {
            Ok(_) => {
                let _ = exec(conn, "RELEASE SAVEPOINT dbee_row").await;
            }
            Err(e) => {
                let _ = exec(conn, "ROLLBACK TO SAVEPOINT dbee_row").await;
                found = Some((*row, *line, values.clone(), e));
                break;
            }
        }
    }
    let result = match found {
        None => whole,
        Some((row, line, values, error)) => {
            let column = probe(conn, plan, &columns, &values).await;
            ImportFailed::Server { row: Some(row), line: Some(line), rows: (row, row), column, error: Box::new(error) }
        }
    };
    let _ = exec(conn, "ROLLBACK").await;
    if d == Dialect::MySql
        && let Ok(drop) = preview_drop(d, &plan.table.schema)
    {
        let _ = exec(conn, &drop).await;
    }
    result
}

/// A batch the server refused as a whole, run again a row at a time in the import's transaction:
/// each row's key is looked up first, so the server decides which keys are equal; a key it finds
/// goes as `same_key` says. A row the server refuses alone fails the import, naming it and, tried
/// a cell at a time, its column.
async fn row_by_row(conn: &Arc<dyn Connection>, plan: &ImportPlan, batch: &Batch, gate: &ApplyGate) -> Result<Counts, ImportFailed> {
    let d = conn.dialect();
    let columns: Vec<&ColumnInfo> = plan.columns.iter().map(|(c, _)| c).collect();
    let key: Vec<&ColumnInfo> = plan.key.iter().filter_map(|i| columns.get(*i).copied()).collect();
    let others: Vec<usize> = (0..columns.len()).filter(|i| !plan.key.contains(i)).collect();
    let set: Vec<&ColumnInfo> = others.iter().filter_map(|i| columns.get(*i).copied()).collect();
    let mut counts = Counts::default();
    for (row, line, values) in &batch.rows {
        if gate.cancelled() {
            return Err(ImportFailed::Cancelled);
        }
        let k: Row = plan.key.iter().map(|i| values.get(*i).cloned().flatten()).collect();
        // A key with a NULL equals no other row's.
        let there = if k.iter().all(Option::is_some) {
            let found = exec(conn, &preselect_keys(d, &plan.table, &key, std::slice::from_ref(&k)).map_err(sql_failed)?).await;
            let found = found.map_err(|e| ImportFailed::Server {
                row: Some(*row),
                line: Some(*line),
                rows: (*row, *row),
                column: None,
                error: Box::new(e),
            })?;
            !found.rows.is_empty()
        } else {
            false
        };
        let statement = match (there, plan.same_key) {
            (true, SameKey::Stop) => {
                let key = plan.key.iter().filter_map(|i| Some((columns.get(*i)?.name.clone(), values.get(*i).cloned().flatten()))).collect();
                return Err(ImportFailed::SameKey { row: *row, line: *line, key, first: None });
            }
            (true, SameKey::Skip) => {
                counts.skipped = counts.skipped.saturating_add(1);
                continue;
            }
            (true, SameKey::Update) => {
                let ordered: Row = plan.key.iter().chain(others.iter()).map(|c| values.get(*c).cloned().flatten()).collect();
                match update_rows(d, &plan.table, &key, &set, &[ordered]).map_err(sql_failed)? {
                    Some(s) => s,
                    None => {
                        counts.updated = counts.updated.saturating_add(1);
                        continue;
                    }
                }
            }
            (false, _) => insert_rows(d, &plan.table, &columns, std::slice::from_ref(values)).map_err(sql_failed)?,
        };
        if let Err(error) = exec(conn, &statement).await {
            if gate.cancelled() {
                return Err(ImportFailed::Cancelled);
            }
            let _ = exec(conn, "ROLLBACK TO SAVEPOINT dbee_batch").await;
            let column =
                if matches!(error, DbError::Server(_)) && !ends_the_transaction(&error) { probe(conn, plan, &columns, values).await } else { None };
            if d == Dialect::MySql
                && let Ok(drop) = preview_drop(d, &plan.table.schema)
            {
                let _ = exec(conn, &drop).await;
            }
            return Err(ImportFailed::Server { row: Some(*row), line: Some(*line), rows: (*row, *row), column, error: Box::new(error) });
        }
        if there {
            counts.updated = counts.updated.saturating_add(1);
        } else {
            counts.inserted = counts.inserted.saturating_add(1);
        }
    }
    Ok(counts)
}

/// The first of `columns` whose value of `values` the server refuses alone, tried in the
/// preview's temporary table.
async fn probe(conn: &Arc<dyn Connection>, plan: &ImportPlan, columns: &[&ColumnInfo], values: &[Option<String>]) -> Option<String> {
    let d = conn.dialect();
    let seq = seq_of(d, columns);
    for s in preview_create(d, &plan.table, columns, &seq).ok()? {
        exec(conn, &s).await.ok()?;
    }
    let guarded = d == Dialect::Postgres;
    for (k, (c, v)) in columns.iter().zip(values).enumerate() {
        let one = preview_insert(d, &plan.table.schema, &seq, u64::try_from(k).unwrap_or(0), &[*c], std::slice::from_ref(v)).ok()?;
        if attempt(conn, guarded, one, RUN).await.ok()?.is_err() {
            return Some(c.name.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbee_core::{Generated, TypeClass};

    /// Times the split of batches of 1,000 rows whose keys the table all holds, as a re-import with
    /// UPDATE has them: `cargo test -p dbee-transfer --lib -- --ignored --nocapture split_time`.
    #[test]
    #[ignore = "a timing, run by hand"]
    fn split_time() {
        let keys: Vec<Row> = (0..1000).map(|i| vec![Some(format!("key-{i}")), Some(i.to_string())]).collect();
        let found: Vec<(usize, Row)> = keys.iter().cloned().enumerate().collect();
        let batches = 20u32;
        let started = std::time::Instant::now();
        let mut updating = 0;
        for _ in 0..batches {
            updating += split(&keys, &found, true).updating.len();
        }
        let each = started.elapsed() / batches;
        println!("split_time: {each:?} a batch of 1,000 held keys, so about {:?} for 1,000,000 rows ({updating} updating)", each * 1000);
    }

    /// A reader that stops before the end of the file (its thread died) fails the import: what it
    /// read is not taken for the whole file.
    #[test]
    fn a_reader_that_stops_before_the_end_of_the_file_fails_the_import() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            assert!(tx.send(Ok(ReaderMessage::Batch(Batch { rows: vec![(1, 2, vec![Some("a".into())])] }))).await.is_ok());
            drop(tx);
            assert!(matches!(next_batch(&mut rx).await, Ok(Some(_))));
            assert!(next_batch(&mut rx).await.is_err(), "a reader that stopped was read as the end of the file");
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            assert!(tx.send(Ok(ReaderMessage::End)).await.is_ok());
            assert!(matches!(next_batch(&mut rx).await, Ok(None)));
        });
    }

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

    /// A date the chosen order does not read is refused with its record and line.
    #[test]
    fn a_date_the_order_does_not_read_names_its_line() {
        let mut made = col("made", false, Generated::No);
        made.class = TypeClass::DateTime;
        let rows = vec![(1, 2, vec![RawValue::Text("01.02.2026".into())]), (2, 4, vec![RawValue::Text("05/06/26".into())])];
        let read_as = ReadAs { decimal: dbee_core::formats::convert::Decimal::Point, dates: dbee_core::formats::convert::DateOrder::Dmy };
        let (values, problems) = converted(&rows, &[(&made, 0)], read_as, false);
        assert_eq!(values.first(), Some(&vec![Some("2026-02-01".to_owned())]));
        assert_eq!(problems.iter().map(|p| (p.row, p.line, p.column.as_str())).collect::<Vec<_>>(), [(2, Some(4), "made")], "{problems:?}");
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

    /// A name the file has twice matches neither of its columns by name: which one the table
    /// column takes is the caller's choice.
    #[test]
    fn a_name_the_file_has_twice_matches_neither_column() {
        let table = [col("id", false, Generated::No), col("note", false, Generated::No)];
        let file = names(&["id", "note", "Note"]);
        let m = match_columns(&file, &table, &[], true).unwrap();
        assert_eq!((m.by_name, m.unused), (vec![("id".into(), Some(0)), ("note".into(), None)], vec![1, 2]));
        let m = match_columns(&file, &table, &[("note".to_string(), Source::Index(2))], true).unwrap();
        assert_eq!((m.applied.get(1).cloned(), m.unused), (Some(("note".into(), Some(2))), vec![1]));
        // Where case counts, `note` and `Note` are two names.
        let m = match_columns(&file, &table, &[], false).unwrap();
        assert_eq!(m.by_name.get(1).cloned(), Some(("note".into(), Some(1))));
        assert!(m.twice_in_file.is_empty());
        assert_eq!(match_columns(&file, &table, &[], true).unwrap().twice_in_file, ["note"]);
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
