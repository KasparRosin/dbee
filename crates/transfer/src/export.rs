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
use dbee_driver::transfer::{Progress, RowsMsg};
use dbee_sql::Dialect;
use dbee_sql::export::{InsertError, InsertWriter};
use tokio::sync::mpsc::Receiver;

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
    Sql {
        dialect: Dialect,
        table: String,
        columns: Vec<ColumnInfo>,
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
    fn start<W: Write>(format: &Format, out: &mut Counting<'_, W>, columns: &[Column]) -> std::io::Result<Writer> {
        Ok(match format {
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
            Format::Sql { dialect, table, columns: known } => {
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
                Writer::Sql(InsertWriter::new(*dialect, table, infos).map_err(invalid)?)
            }
        })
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
            Writer::Sql(w) => w.finish(out),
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

/// A value the format cannot write: [`std::io::ErrorKind::InvalidData`], which the caller tells
/// apart from a file that failed.
fn invalid(e: impl ToString) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
}

/// What [`write_rows`] wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub rows: u64,
    pub bytes: u64,
}

/// How [`write_rows`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
pub fn write_rows<W: Write>(
    rx: &mut Receiver<RowsMsg>,
    out: &mut W,
    format: Format,
    progress: &Progress,
    stopped: &dyn Fn() -> bool,
) -> std::io::Result<Ended> {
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
            RowsMsg::Columns(columns) => writer = Some(Writer::start(&format, &mut sink, &columns)?),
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
    fn stream(msgs: Vec<RowsMsg>) -> Receiver<RowsMsg> {
        let (tx, rx) = tokio::sync::mpsc::channel(msgs.len().max(1));
        for m in msgs {
            tx.try_send(m).unwrap();
        }
        rx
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
        assert_eq!(ended, Ended::StreamEnded(Written { rows: 3, bytes: text.len() as u64 }));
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
        let sql = Format::Sql { dialect: Dialect::Sqlite, table: "t".into(), columns: Vec::new() };
        assert_eq!(write(sql), "INSERT INTO \"t\" (\"id\") VALUES\n  (1),\n  (NULL);\n");
        // A value SQL cannot write is InvalidData, not a file's error.
        let bin = vec![dbee_core::Column { name: "b".into(), class: dbee_core::TypeClass::Binary, ..dbee_core::Column::default() }];
        let mut rx = stream(vec![RowsMsg::Columns(bin), RowsMsg::Batch(vec![vec![Some("zz".into())]])]);
        let sql = Format::Sql { dialect: Dialect::MySql, table: "t".into(), columns: Vec::new() };
        let e = write_rows(&mut rx, &mut Vec::new(), sql, &Progress::default(), &|| false).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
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
