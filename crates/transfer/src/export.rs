//! Export: rows from a stream into a file (arch §2.1, §4.2).
//!
//! The driver streams a statement into a [`RowsOut`](dbee_driver::transfer::RowsOut); [`write_rows`]
//! reads the other end on a blocking thread and writes each batch as it comes, so memory holds at
//! most the batches in flight. The file is a `PartFile`, which the caller finishes only when the
//! stream ended well: a cancelled or failed export leaves no file.

use std::io::Write;
use std::sync::atomic::Ordering;

use dbee_core::formats::Sink;
use dbee_core::formats::csv::{CsvOptions, CsvWriter};
use dbee_driver::transfer::{Progress, RowsMsg};
use tokio::sync::mpsc::Receiver;

/// The format a file is written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv(CsvOptions),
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
/// After each batch, `progress` counts its rows and the bytes written so far. Blocking: run it
/// where a thread may wait (`spawn_blocking`). A write that fails ends it with that error; the
/// caller then drops `rx`, and the stream ends.
pub fn write_rows<W: Write>(
    rx: &mut Receiver<RowsMsg>,
    out: &mut W,
    format: Format,
    progress: &Progress,
    stopped: &dyn Fn() -> bool,
) -> std::io::Result<Ended> {
    let Format::Csv(options) = format;
    let csv = CsvWriter::new(options);
    let mut sink = Counting { out, bytes: 0 };
    let mut written = Written::default();
    loop {
        if stopped() {
            return Ok(Ended::Stopped);
        }
        let Some(msg) = rx.blocking_recv() else {
            written.bytes = sink.bytes;
            return Ok(Ended::StreamEnded(written));
        };
        match msg {
            RowsMsg::Columns(columns) => csv.start(&mut sink, &columns)?,
            RowsMsg::Batch(rows) => {
                for row in &rows {
                    csv.row(&mut sink, row)?;
                }
                let n = u64::try_from(rows.len()).unwrap_or(u64::MAX);
                written.rows = written.rows.saturating_add(n);
                progress.rows.fetch_add(n, Ordering::Relaxed);
            }
        }
        progress.bytes.store(sink.bytes, Ordering::Relaxed);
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
