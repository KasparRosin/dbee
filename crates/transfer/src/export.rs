//! Export: rows from a stream into a file.
//!
//! The driver streams a statement into a [`RowsOut`](dbee_driver::transfer::RowsOut); [`write_rows`]
//! reads the other end on a blocking thread and writes each batch as it comes, so memory holds at
//! most the batches in flight. The file is a `PartFile`, which the caller finishes only when the
//! stream ended well: a cancelled or failed export leaves no file.

use std::io::Write;
use std::sync::atomic::Ordering;

use dbee_core::formats::Sink;
use dbee_core::formats::csv::{CsvOptions, CsvWriter};
use dbee_core::formats::json::JsonWriter;
use dbee_core::formats::jsonl::JsonLinesWriter;
use dbee_core::{Cell, Column, ColumnInfo};
use dbee_driver::transfer::{Progress, RowsIn, RowsMsg};
use dbee_sql::Dialect;
use dbee_sql::export::{InsertError, InsertWriter};

/// The format a file is written in.
#[derive(Clone, Debug, PartialEq)]
pub enum Format {
    Csv(CsvOptions),
    /// One array of objects.
    Json,
    /// One object per line.
    JsonLines,
    /// `INSERT` statements into `table` in `dialect`'s literals. `columns` are what the catalog
    /// knows of the result's columns, matched by name; a column it lacks is written by its class.
    /// With `literals`, each cell is already its value's literal, as the driver's
    /// `Connection::stream_literals` sends it, and is written as it is.
    Sql {
        dialect: Dialect,
        table: String,
        columns: Vec<ColumnInfo>,
        literals: bool,
        /// What the file starts with so that its loader reads the values as the session that
        /// read them printed them (MySQL's `SET time_zone`, Postgres's `DateStyle`); empty for
        /// nothing.
        head: String,
    },
}

/// The writer of one format, made once the columns are known.
enum Writer {
    Csv(CsvWriter),
    Json(JsonWriter),
    JsonLines(JsonLinesWriter),
    Sql(InsertWriter),
}

impl Writer {
    /// The writer, and the columns it renamed: in JSON, JSON Lines and SQL each column needs a
    /// name of its own ([`one_name_each`]); CSV keeps its header as the result has it.
    fn start<W: Write>(format: &Format, out: &mut Counting<'_, W>, columns: &[Column]) -> std::io::Result<(Writer, Vec<(String, String)>)> {
        let (named, renamed) = match format {
            Format::Csv(_) => (None, Vec::new()),
            _ => {
                let dialect = match format {
                    Format::Sql { dialect, .. } => Some(*dialect),
                    _ => None,
                };
                let (names, renamed) = one_name_each(columns.iter().map(|c| c.name.as_str()), dialect);
                let named: Vec<Column> = columns.iter().zip(names).map(|(c, name)| Column { name, ..c.clone() }).collect();
                (Some(named), renamed)
            }
        };
        let columns = named.as_deref().unwrap_or(columns);
        let writer = match format {
            Format::Csv(options) => {
                let w = CsvWriter::new(*options);
                w.start(out, columns)?;
                Writer::Csv(w)
            }
            Format::Json => {
                let mut w = JsonWriter::new(columns);
                w.start(out)?;
                Writer::Json(w)
            }
            Format::JsonLines => Writer::JsonLines(JsonLinesWriter::new(columns)),
            Format::Sql { dialect, table, columns: known, literals, head } => {
                let infos = columns
                    .iter()
                    .map(|c| {
                        known.iter().find(|k| k.name == c.name).cloned().unwrap_or_else(|| ColumnInfo {
                            name: c.name.clone(),
                            type_sql: result_type_sql(*dialect, &c.type_label),
                            base_type: c.base_type.clone(),
                            class: c.class,
                            ..ColumnInfo::default()
                        })
                    })
                    .collect();
                let w = InsertWriter::new(*dialect, table, infos).map_err(invalid)?.literal_cells(*literals);
                w.start(out, head)?;
                Writer::Sql(w)
            }
        };
        Ok((writer, renamed))
    }

    fn row<W: Write>(&mut self, out: &mut Counting<'_, W>, cells: &[Cell]) -> std::io::Result<()> {
        match self {
            Writer::Csv(w) => w.row(out, cells),
            Writer::Json(w) => w.row(out, cells),
            Writer::JsonLines(w) => w.row(out, cells),
            Writer::Sql(w) => w.row(out, cells).map_err(|e| match e {
                InsertError::Sink(e) => e,
                value => invalid(value),
            }),
        }
    }

    fn finish<W: Write>(&mut self, out: &mut Counting<'_, W>) -> std::io::Result<()> {
        match self {
            Writer::Csv(_) | Writer::JsonLines(_) => Ok(()),
            Writer::Json(w) => w.finish(out),
            Writer::Sql(w) => w.end(out),
        }
    }
}

/// The type a result column's values are written as: on Postgres the type's name as the result
/// gives it (no schema), quoted, so that a name any role can give a type stays one name; empty,
/// which writes the value uncast, when it cannot be quoted. Other engines write by class.
fn result_type_sql(dialect: Dialect, type_label: &str) -> String {
    match dialect {
        Dialect::Postgres => dialect.ident(type_label).unwrap_or_default(),
        _ => type_label.to_owned(),
    }
}

/// One name per column: a name met again becomes `<name>_<n>`, `n` the first from 2 up that
/// gives a name no other column has. With a `dialect` (an SQL file), names are compared as its
/// engine compares column names ([`Dialect::column_key`]: MySQL and SQLite ignore case) and a new
/// name is kept within its engine's limit ([`Dialect::name_with_suffix`]); without one (JSON
/// keys), exactly. The names, and each renamed column's `(old, new)`.
pub fn one_name_each<'a>(names: impl Iterator<Item = &'a str>, dialect: Option<Dialect>) -> (Vec<String>, Vec<(String, String)>) {
    let key = |name: &str| dialect.map_or_else(|| name.to_owned(), |d| d.column_key(name));
    let given: Vec<&str> = names.collect();
    let mut taken: std::collections::HashSet<String> = given.iter().map(|n| key(n)).collect();
    let mut seen = std::collections::HashSet::new();
    let mut renamed = Vec::new();
    let out = given
        .iter()
        .map(|name| {
            if seen.insert(key(name)) {
                return (*name).to_owned();
            }
            let mut n = 2u64;
            let new = loop {
                let suffix = format!("_{n}");
                let candidate = dialect.map_or_else(|| format!("{name}{suffix}"), |d| d.name_with_suffix(name, &suffix));
                if !taken.contains(&key(&candidate)) {
                    break candidate;
                }
                n = n.saturating_add(1);
            };
            taken.insert(key(&new));
            renamed.push(((*name).to_owned(), new.clone()));
            new
        })
        .collect();
    (out, renamed)
}

/// A value the format cannot write: [`std::io::ErrorKind::InvalidData`], which the caller tells
/// apart from a file that failed.
fn invalid(e: impl ToString) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
}

/// What [`write_rows`] wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub rows: u64,
    pub bytes: u64,
    /// The columns written under another name, `(old, new)`: a name the result has twice.
    pub renamed: Vec<(String, String)>,
}

/// How [`write_rows`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The stream's end came (its sender was dropped): it may have failed, which the stream's
    /// own result says.
    StreamEnded(Written),
    /// `stopped` said so: the receiver is to be dropped, which ends the stream.
    Stopped,
}

/// Writes what `rx` brings into `out` in `format`, a batch at a time, until the stream ends or
/// `stopped` returns true (asked before each message). The header goes out with the columns.
/// After each batch, `progress` counts its rows and the bytes written since it last counted (one
/// progress may count several files, one after another); at the stream's end
/// the format's closing text goes out (JSON's `]`, SQL's last `;`). Blocking: run it where a
/// thread may wait (`spawn_blocking`). A write that fails ends it with that error, as does a value
/// the format cannot write (kind `InvalidData`); the caller then drops `rx`, and the stream ends.
pub fn write_rows<W: Write>(rx: &mut RowsIn, out: &mut W, format: Format, progress: &Progress, stopped: &dyn Fn() -> bool) -> std::io::Result<Ended> {
    let mut sink = Counting { out, bytes: 0 };
    let mut writer: Option<Writer> = None;
    let mut written = Written::default();
    // The bytes already counted in `progress`: one progress may count several files' bytes.
    let mut counted = 0u64;
    let mut count_bytes = |bytes: u64| {
        progress.bytes.fetch_add(bytes.saturating_sub(counted), Ordering::Release);
        counted = counted.max(bytes);
    };
    loop {
        if stopped() {
            return Ok(Ended::Stopped);
        }
        let Some(msg) = rx.blocking_recv() else {
            if let Some(w) = &mut writer {
                w.finish(&mut sink)?;
            }
            written.bytes = sink.bytes;
            return Ok(Ended::StreamEnded(written));
        };
        match msg {
            RowsMsg::Columns(columns) => {
                let (w, renamed) = Writer::start(&format, &mut sink, &columns)?;
                writer = Some(w);
                written.renamed = renamed;
            }
            RowsMsg::Batch(rows) => {
                let w = writer.as_mut().ok_or_else(|| invalid("the rows came before their columns"))?;
                for row in &rows {
                    w.row(&mut sink, row)?;
                }
                let n = u64::try_from(rows.len()).unwrap_or(u64::MAX);
                written.rows = written.rows.saturating_add(n);
                // The bytes first: a reader that sees the rows sees at least their bytes.
                count_bytes(sink.bytes);
                progress.rows.fetch_add(n, Ordering::Release);
            }
        }
        count_bytes(sink.bytes);
    }
}

/// A [`Sink`] into a writer, counting the bytes it is given.
struct Counting<'a, W: Write> {
    out: &'a mut W,
    bytes: u64,
}

impl<W: Write> Sink for Counting<'_, W> {
    type Error = std::io::Error;

    fn push_str(&mut self, s: &str) -> std::io::Result<()> {
        self.out.write_all(s.as_bytes())?;
        self.bytes = self.bytes.saturating_add(u64::try_from(s.len()).unwrap_or(u64::MAX));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use dbee_core::Column;
    use dbee_core::formats::csv::Delimiter;
    use dbee_driver::transfer::RowsOut;

    use super::*;

    fn csv() -> Format {
        Format::Csv(CsvOptions { delimiter: Delimiter::Semicolon, header: true })
    }

    /// The writer's view of a stream that sends `msgs` and ends.
    fn stream(msgs: Vec<RowsMsg>) -> RowsIn {
        assert!(msgs.len() <= dbee_driver::transfer::BATCHES_IN_FLIGHT, "the channel holds them all");
        let (tx, rx) = RowsOut::channel();
        for m in msgs {
            tx.blocking_send(m, &|| false).unwrap();
        }
        rx
    }

    #[test]
    fn a_repeated_name_gets_the_first_free_suffix() {
        let (names, renamed) = one_name_each(["a", "a", "a_2", "b", "a"].into_iter(), None);
        assert_eq!(names, ["a", "a_3", "a_2", "b", "a_4"]);
        assert_eq!(renamed, [("a".to_owned(), "a_3".to_owned()), ("a".to_owned(), "a_4".to_owned())]);
        assert_eq!(one_name_each(["x", "y"].into_iter(), None), (vec!["x".to_owned(), "y".to_owned()], Vec::new()));
    }

    #[test]
    fn rows_are_written_and_counted_as_they_come() {
        let mut rx = stream(vec![
            RowsMsg::Columns(vec![Column::untyped("id"), Column::untyped("name")]),
            RowsMsg::Batch(vec![vec![Some("1".into()), None], vec![Some("2".into()), Some(String::new())]]),
            RowsMsg::Batch(vec![vec![Some("3".into()), Some("a;b".into())]]),
        ]);
        let (mut out, progress) = (Vec::new(), Progress::default());
        let ended = write_rows(&mut rx, &mut out, csv(), &progress, &|| false).unwrap();
        let text = "id;name\n1;\n2;\"\"\n3;\"a;b\"\n";
        assert_eq!(String::from_utf8(out).unwrap(), text);
        assert_eq!(ended, Ended::StreamEnded(Written { rows: 3, bytes: text.len() as u64, renamed: Vec::new() }));
        assert_eq!((progress.rows.load(Ordering::Relaxed), progress.bytes.load(Ordering::Relaxed)), (3, text.len() as u64));
    }

    /// Several files, one after another, through one progress: rows and bytes add up.
    #[test]
    fn one_progress_counts_several_files() {
        let progress = Progress::default();
        let msgs = || vec![RowsMsg::Columns(vec![Column::untyped("id")]), RowsMsg::Batch(vec![vec![Some("1".into())], vec![Some("22".into())]])];
        let (mut a, mut b) = (Vec::new(), Vec::new());
        write_rows(&mut stream(msgs()), &mut a, csv(), &progress, &|| false).unwrap();
        write_rows(&mut stream(msgs()), &mut b, csv(), &progress, &|| false).unwrap();
        let bytes = (a.len() + b.len()) as u64;
        assert_eq!((progress.rows.load(Ordering::Relaxed), progress.bytes.load(Ordering::Relaxed)), (4, bytes));
    }

    #[test]
    fn a_stop_ends_it_before_the_next_message() {
        let mut rx = stream(vec![RowsMsg::Columns(vec![Column::untyped("id")]), RowsMsg::Batch(vec![vec![Some("1".into())]])]);
        let stop = AtomicBool::new(false);
        let mut out = Vec::new();
        let stopped = || {
            // Stops once the columns are written.
            let was = stop.load(Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);
            was
        };
        assert_eq!(write_rows(&mut rx, &mut out, csv(), &Progress::default(), &stopped).unwrap(), Ended::Stopped);
        assert_eq!(String::from_utf8(out).unwrap(), "id\n");
    }

    #[test]
    fn every_format_closes_its_text_at_the_stream_end() {
        let columns = vec![dbee_core::Column { name: "id".into(), class: dbee_core::TypeClass::Number, ..dbee_core::Column::default() }];
        let msgs = || vec![RowsMsg::Columns(columns.clone()), RowsMsg::Batch(vec![vec![Some("1".into())], vec![None]])];
        let write = |format: Format| {
            let mut out = Vec::new();
            write_rows(&mut stream(msgs()), &mut out, format, &Progress::default(), &|| false).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(write(Format::Json), "[\n  {\"id\": 1},\n  {\"id\": null}\n]\n");
        assert_eq!(write(Format::JsonLines), "{\"id\": 1}\n{\"id\": null}\n");
        let sql = Format::Sql { dialect: Dialect::Sqlite, table: "t".into(), columns: Vec::new(), literals: false, head: String::new() };
        assert_eq!(write(sql), "-- dbee rows export (SQLite)\nINSERT INTO \"t\" (\"id\") VALUES\n  (1),\n  (NULL);\n-- dbee rows export complete\n");
        // A table of no rows: its file still names itself and ends whole.
        let sql = Format::Sql { dialect: Dialect::Sqlite, table: "t".into(), columns: Vec::new(), literals: false, head: String::new() };
        let mut out = Vec::new();
        write_rows(&mut stream(vec![RowsMsg::Columns(columns.clone())]), &mut out, sql, &Progress::default(), &|| false).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "-- dbee rows export (SQLite)\n-- dbee rows export complete\n");
        // A value SQL cannot write is InvalidData, not a file's error.
        let bin = vec![dbee_core::Column { name: "b".into(), class: dbee_core::TypeClass::Binary, ..dbee_core::Column::default() }];
        let mut rx = stream(vec![RowsMsg::Columns(bin), RowsMsg::Batch(vec![vec![Some("zz".into())]])]);
        let sql = Format::Sql { dialect: Dialect::MySql, table: "t".into(), columns: Vec::new(), literals: false, head: String::new() };
        let e = write_rows(&mut rx, &mut Vec::new(), sql, &Progress::default(), &|| false).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    }

    /// A name met again is compared as the file's engine compares column names (MySQL and SQLite
    /// ignore case), and a new name stays within the engine's length for a name.
    #[test]
    fn repeated_names_are_renamed_as_the_dialect_compares_them() {
        let names = |names: &[&str], format: Format| {
            let columns: Vec<dbee_core::Column> = names.iter().map(|n| dbee_core::Column::untyped(n)).collect();
            let mut out = Vec::new();
            let w = write_rows(&mut stream(vec![RowsMsg::Columns(columns)]), &mut out, format, &Progress::default(), &|| false).unwrap();
            let Ended::StreamEnded(w) = w else { panic!("stopped") };
            w.renamed
        };
        let sql = |dialect| Format::Sql { dialect, table: "t".into(), columns: Vec::new(), literals: false, head: String::new() };
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        for dialect in [Dialect::MySql, Dialect::Sqlite] {
            assert_eq!(names(&["a", "A", "a_2"], sql(dialect)), [pair("A", "A_3")], "{dialect:?}");
        }
        assert!(names(&["a", "A"], sql(Dialect::Postgres)).is_empty(), "Postgres keeps a quoted name's case");
        assert!(names(&["a", "A"], Format::Json).is_empty(), "JSON keys are exact");
        // MySQL names hold 64 characters, Postgres's 63 bytes.
        let long = "é".repeat(64);
        let renamed = names(&[&long, &long], sql(Dialect::MySql));
        assert_eq!(renamed, [pair(&long, &format!("{}_2", "é".repeat(62)))]);
        let renamed = names(&[&long, &long], sql(Dialect::Postgres));
        assert_eq!(renamed, [pair(&long, &format!("{}_2", "é".repeat(30)))]);
    }

    /// A file that fails mid-way: its error, and the stream's sender sees the receiver go.
    #[test]
    fn a_failed_write_ends_it_and_the_stream() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("no space left on device"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, mut rx) = RowsOut::channel();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(tx.send(RowsMsg::Columns(vec![Column::untyped("id")]))).unwrap();
        let e = write_rows(&mut rx, &mut Full, csv(), &Progress::default(), &|| false).unwrap_err();
        assert_eq!(e.to_string(), "no space left on device");
        drop(rx);
        assert_eq!(rt.block_on(tx.send(RowsMsg::Batch(Vec::new()))), Err(dbee_driver::DbError::Cancelled));
    }
}
