//! What a transfer's code shares across the drivers, the export and import code (`dbee-transfer`),
//! the dump tools' runner (`dbee-dump`) and the engine: the [`Progress`] a job
//! writes and the UI reads, the [`Step`] it is in, and the bounded channel a driver streams rows
//! into ([`RowsOut`]) through [`Connection::stream`](crate::Connection::stream), which every
//! driver implements.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use dbee_core::{Cell, Column};
use tokio::sync::mpsc;

use crate::DbError;

/// The most rows one [`RowsMsg::Batch`] holds.
pub const BATCH_ROWS: usize = 1_000;
/// The most bytes one batch holds, counted with [`cell_cost`](crate::cell_cost); a single row
/// larger than this is a batch of its own.
pub const BATCH_BYTES: usize = 4 * 1024 * 1024;
/// The most messages a stream has sent that the reader has not taken yet; the driver waits there.
pub const BATCHES_IN_FLIGHT: usize = 4;

/// What a stream sends: its columns once, first, then its rows in batches.
#[derive(Debug, Clone, PartialEq)]
pub enum RowsMsg {
    Columns(Vec<Column>),
    Batch(Vec<Vec<Cell>>),
}

/// Where a driver streams a statement's rows: a channel holding at most [`BATCHES_IN_FLIGHT`]
/// messages, so a writer that is behind holds the driver back (and through it the server).
#[derive(Debug, Clone)]
pub struct RowsOut(mpsc::Sender<RowsMsg>);

impl RowsOut {
    /// A stream's end and the reader's.
    pub fn channel() -> (RowsOut, mpsc::Receiver<RowsMsg>) {
        let (tx, rx) = mpsc::channel(BATCHES_IN_FLIGHT);
        (RowsOut(tx), rx)
    }

    /// Sends `msg`, waiting while the reader is [`BATCHES_IN_FLIGHT`] behind. A reader that is gone
    /// (its writer failed, or the transfer stopped) is [`DbError::Cancelled`]: the stream stops.
    pub async fn send(&self, msg: RowsMsg) -> Result<(), DbError> {
        self.0.send(msg).await.map_err(|_| DbError::Cancelled)
    }

    /// [`RowsOut::send`] from a thread that may block (a driver stepping on `spawn_blocking`, as
    /// SQLite's does), never from inside an async task. While the reader is behind it waits, and
    /// asks `stopped` every millisecond: once it says so, the send gives up with
    /// [`DbError::Cancelled`], so a cancel stops a stream also while nothing is read.
    pub fn blocking_send(&self, msg: RowsMsg, stopped: &dyn Fn() -> bool) -> Result<(), DbError> {
        let mut msg = msg;
        loop {
            match self.0.try_send(msg) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(DbError::Cancelled),
                Err(mpsc::error::TrySendError::Full(back)) => {
                    if stopped() {
                        return Err(DbError::Cancelled);
                    }
                    msg = back;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
    }
}

/// The most one streamed row may hold, as [`row_cost`] counts it: what a query tab keeps of a
/// whole result ([`QUERY_LIMITS`](crate::QUERY_LIMITS)). A stream holds at most its batch and one
/// such row while the reader is behind.
pub const STREAM_ROW_BYTES: usize = crate::QUERY_LIMITS.max_bytes;

/// What a row of cells of these text lengths (`None` for NULL) holds, as the byte caps count it
/// ([`cell_cost`](crate::cell_cost) and [`ROW_COST`](crate::ROW_COST)): known before its text is
/// built.
pub fn row_cost(lens: impl IntoIterator<Item = Option<usize>>) -> usize {
    lens.into_iter().fold(crate::ROW_COST, |sum, len| sum.saturating_add(crate::cell_cost(len)))
}

/// A stream's rows gathered into batches of at most [`BATCH_ROWS`] rows and [`BATCH_BYTES`] (a
/// larger row a batch of its own), each row first checked against the per-row cap. The driver
/// sends what [`Batcher::push`] and [`Batcher::rest`] hand back; the same rules hold on every
/// engine that uses it.
#[derive(Debug)]
pub struct Batcher {
    batch: Vec<Vec<Cell>>,
    bytes: usize,
    rows: u64,
    row_cap: usize,
    largest: usize,
}

impl Default for Batcher {
    fn default() -> Batcher {
        Batcher::with_row_cap(STREAM_ROW_BYTES)
    }
}

impl Batcher {
    /// A batcher whose rows may each hold up to `row_cap` bytes.
    pub fn with_row_cap(row_cap: usize) -> Batcher {
        Batcher { batch: Vec::new(), bytes: 0, rows: 0, row_cap, largest: 0 }
    }

    /// Whether a row of `cost` may come, checked before its text is built: over the cap it is
    /// [`DbError::Other`], and the stream ends.
    pub fn admit(&mut self, cost: usize) -> Result<(), DbError> {
        if cost > self.row_cap {
            return Err(DbError::Other(format!(
                "a row of the result holds more than {}, more than one row may hold",
                crate::size_text(self.row_cap)
            )));
        }
        self.largest = self.largest.max(cost);
        Ok(())
    }

    /// Adds an admitted row of `cost`; the batch to send now, if one is full: the batch before
    /// this row when the row does not fit beside it, else the batch with it once it holds
    /// [`BATCH_ROWS`].
    pub fn push(&mut self, row: Vec<Cell>, cost: usize) -> Option<Vec<Vec<Cell>>> {
        let mut full = None;
        if !self.batch.is_empty() && self.bytes.saturating_add(cost) > BATCH_BYTES {
            full = Some(std::mem::take(&mut self.batch));
            self.bytes = 0;
        }
        self.batch.push(row);
        self.bytes = self.bytes.saturating_add(cost);
        self.rows = self.rows.saturating_add(1);
        if full.is_none() && self.batch.len() >= BATCH_ROWS {
            full = Some(std::mem::take(&mut self.batch));
            self.bytes = 0;
        }
        full
    }

    /// The last batch, at the end of the rows; `None` when it is empty.
    pub fn rest(&mut self) -> Option<Vec<Vec<Cell>>> {
        self.bytes = 0;
        Some(std::mem::take(&mut self.batch)).filter(|b| !b.is_empty())
    }

    /// The rows pushed so far.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The largest row admitted so far, as [`row_cost`] counts it (0 before any).
    pub fn largest(&self) -> usize {
        self.largest
    }
}

/// How a stream ended: the rows it sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamEnd {
    pub rows: u64,
}

/// What a transfer does when it is not just working (its `step`); the UI words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The COMMIT: it cannot be stopped any more.
    Committing,
    /// A MySQL-family replace's swap.
    Swapping,
    /// A MySQL-family undo, also after a cancel.
    Undoing,
    /// Helpers being dropped.
    Cleaning,
}

impl Step {
    /// `committing`, `swapping`, `undoing` or `cleaning`.
    pub fn id(self) -> &'static str {
        match self {
            Step::Committing => "committing",
            Step::Swapping => "swapping",
            Step::Undoing => "undoing",
            Step::Cleaning => "cleaning",
        }
    }

    /// The step named `id`.
    pub fn parse(id: &str) -> Option<Step> {
        [Step::Committing, Step::Swapping, Step::Undoing, Step::Cleaning].into_iter().find(|s| s.id() == id)
    }
}

/// A transfer's progress, written by its job without a call into the session and read by the UI
/// each frame: the counts done, the totals when known, the object worked on and the
/// step. The engine shows it in `document.inspect`'s `transfers`.
#[derive(Debug)]
pub struct Progress {
    pub rows: AtomicU64,
    pub bytes: AtomicU64,
    pub items_done: AtomicU64,
    /// The totals, [`UNKNOWN`] while not known.
    total: AtomicU64,
    bytes_total: AtomicU64,
    items_total: AtomicU64,
    /// The object worked on and the step, as one so they are read together.
    words: Mutex<(Option<String>, Option<Step>)>,
}

const UNKNOWN: u64 = u64::MAX;

impl Default for Progress {
    fn default() -> Progress {
        Progress::new(None, None, None)
    }
}

impl Progress {
    /// A progress with the totals known at the start (`None`: not known).
    pub fn new(total: Option<u64>, bytes_total: Option<u64>, items_total: Option<u64>) -> Progress {
        let at = |n: Option<u64>| AtomicU64::new(n.unwrap_or(UNKNOWN));
        Progress {
            rows: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            items_done: AtomicU64::new(0),
            total: at(total),
            bytes_total: at(bytes_total),
            items_total: at(items_total),
            words: Mutex::new((None, None)),
        }
    }

    fn known(v: &AtomicU64) -> Option<u64> {
        Some(v.load(Ordering::Relaxed)).filter(|n| *n != UNKNOWN)
    }

    pub fn total(&self) -> Option<u64> {
        Progress::known(&self.total)
    }

    pub fn bytes_total(&self) -> Option<u64> {
        Progress::known(&self.bytes_total)
    }

    pub fn items_total(&self) -> Option<u64> {
        Progress::known(&self.items_total)
    }

    /// How far it is, 0 to 1: by items when counted, else by bytes, else by rows; `None` when no
    /// total is known.
    pub fn share(&self) -> Option<f64> {
        let of =
            |done: &AtomicU64, total: Option<u64>| total.filter(|t| *t > 0).map(|t| (done.load(Ordering::Relaxed) as f64 / t as f64).clamp(0.0, 1.0));
        of(&self.items_done, self.items_total()).or_else(|| of(&self.bytes, self.bytes_total())).or_else(|| of(&self.rows, self.total()))
    }

    /// The object worked on and the step.
    pub fn words(&self) -> (Option<String>, Option<Step>) {
        self.words.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_object(&self, object: Option<String>) {
        self.words.lock().unwrap_or_else(PoisonError::into_inner).0 = object;
    }

    pub fn set_step(&self, step: Option<Step>) {
        self.words.lock().unwrap_or_else(PoisonError::into_inner).1 = step;
    }
}

/// What one statement of a dump file did ([`Connection::import_statement`](crate::Connection::import_statement)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatementDone {
    /// The rows it changed, as the server counted them; `None` when it said nothing.
    pub rows_affected: Option<u64>,
    /// MySQL and MariaDB: whether the session reads a backslash in a string as a plain character
    /// (`NO_BACKSLASH_ESCAPES`) after it, from the server's status flags; `None` elsewhere, or when
    /// no OK packet came.
    pub no_backslash_escapes: Option<bool>,
}

/// COPY data chunks a dump file's `COPY … FROM stdin` reads, in order, as the file holds them
/// ([`Connection::copy_in`](crate::Connection::copy_in)). The data ends when every sender is gone.
pub struct BytesIn(pub mpsc::Receiver<Vec<u8>>);

impl BytesIn {
    /// A channel of at most `chunks` chunks in flight: the sender waits while it is full.
    pub fn channel(chunks: usize) -> (mpsc::Sender<Vec<u8>>, BytesIn) {
        let (tx, rx) = mpsc::channel(chunks.max(1));
        (tx, BytesIn(rx))
    }
}

/// The most statements [`Connection::import_statements`](crate::Connection::import_statements)
/// keeps in flight at once.
pub const PIPELINE: usize = 64;

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    fn row(text: &str) -> (Vec<Cell>, usize) {
        (vec![Some(text.to_owned())], row_cost([Some(text.len())]))
    }

    /// Pushes `n` rows of `text`; the sizes of the batches handed back, then of the rest.
    fn batches_of(b: &mut Batcher, n: usize, text: &str) -> Vec<usize> {
        let mut sizes = Vec::new();
        for _ in 0..n {
            let (r, cost) = row(text);
            b.admit(cost).unwrap();
            sizes.extend(b.push(r, cost).map(|batch| batch.len()));
        }
        sizes.extend(b.rest().map(|batch| batch.len()));
        sizes
    }

    #[test]
    fn batches_hold_at_most_their_rows_and_bytes() {
        let mut b = Batcher::default();
        assert_eq!(batches_of(&mut b, 2_500, "x"), [BATCH_ROWS, BATCH_ROWS, 500]);
        assert_eq!(b.rows(), 2_500);
        assert_eq!(b.rest(), None, "nothing is left");
        // Rows of 100 KB: a batch is full by its bytes, each but the last could not take one more.
        let big = "y".repeat(100_000);
        let cost = row(&big).1;
        let per_batch = BATCH_BYTES / cost;
        let mut b = Batcher::default();
        let sizes = batches_of(&mut b, 300, &big);
        assert!(sizes.iter().all(|n| *n * cost <= BATCH_BYTES), "{sizes:?}");
        assert_eq!(sizes.first(), Some(&per_batch));
        assert_eq!(sizes.iter().sum::<usize>(), 300);
        assert_eq!(b.largest(), cost);
        // A row larger than a batch is a batch of its own.
        let huge = "z".repeat(BATCH_BYTES);
        assert_eq!(batches_of(&mut Batcher::default(), 3, &huge), [1, 1, 1]);
        // No rows: no batch.
        assert_eq!(Batcher::default().rest(), None);
    }

    #[test]
    fn a_row_over_the_cap_is_refused_before_it_is_built() {
        let mut b = Batcher::with_row_cap(1_000);
        assert_eq!(b.admit(1_000), Ok(()));
        let e = b.admit(1_001).unwrap_err();
        assert_eq!(e, DbError::Other("a row of the result holds more than 1000 bytes, more than one row may hold".into()));
        assert_eq!(b.largest(), 1_000, "a refused row is not counted");
        assert!(Batcher::default().admit(STREAM_ROW_BYTES).is_ok() && Batcher::default().admit(STREAM_ROW_BYTES + 1).is_err());
        assert_eq!(row_cost([None, Some(0), Some(1)]), crate::ROW_COST + 24 + 24 + 56);
    }

    #[test]
    fn blocking_send_waits_for_the_reader_and_ends_when_it_goes_or_a_stop() {
        let (out, mut rx) = RowsOut::channel();
        let sender = std::thread::spawn(move || {
            for i in 0..10 {
                out.blocking_send(RowsMsg::Batch(vec![vec![Some(i.to_string())]]), &|| false)?;
            }
            Ok::<_, DbError>(out)
        });
        let mut got = Vec::new();
        while got.len() < 10 {
            if let Ok(RowsMsg::Batch(b)) = rx.try_recv() {
                got.push(b);
            }
            std::thread::yield_now();
        }
        let out = sender.join().unwrap().unwrap();
        assert!(got.iter().enumerate().all(|(i, b)| b == &[[Some(i.to_string())]]), "in order: {got:?}");
        // A full channel and a stop: the send gives up.
        for _ in 0..BATCHES_IN_FLIGHT {
            out.blocking_send(RowsMsg::Batch(Vec::new()), &|| false).unwrap();
        }
        assert_eq!(out.blocking_send(RowsMsg::Batch(Vec::new()), &|| true), Err(DbError::Cancelled));
        assert_eq!(rx.len(), BATCHES_IN_FLIGHT);
        drop(rx);
        assert_eq!(out.blocking_send(RowsMsg::Batch(Vec::new()), &|| false), Err(DbError::Cancelled));
    }

    #[test]
    fn progress_share_prefers_items_then_bytes_then_rows() {
        let p = Progress::new(Some(1_000), Some(4_000), Some(4));
        p.rows.store(100, Ordering::Relaxed);
        p.bytes.store(2_000, Ordering::Relaxed);
        p.items_done.store(3, Ordering::Relaxed);
        assert_eq!(p.share(), Some(0.75), "items first");
        let p = Progress::new(Some(1_000), Some(4_000), None);
        p.rows.store(100, Ordering::Relaxed);
        p.bytes.store(2_000, Ordering::Relaxed);
        assert_eq!(p.share(), Some(0.5), "then bytes");
        let p = Progress::new(Some(1_000), None, Some(0));
        p.rows.store(100, Ordering::Relaxed);
        assert_eq!(p.share(), Some(0.1), "then rows; a total of 0 counts as unknown");
        // Unknown totals give no share; a count past its total stays at 1.
        let p = Progress::default();
        p.rows.store(100, Ordering::Relaxed);
        assert_eq!((p.share(), p.total(), p.bytes_total(), p.items_total()), (None, None, None, None));
        let p = Progress::new(Some(10), None, None);
        p.rows.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(p.share(), Some(1.0));
        p.set_object(Some("shop.orders".into()));
        p.set_step(Some(Step::Committing));
        assert_eq!(p.words(), (Some("shop.orders".to_owned()), Some(Step::Committing)));
    }
}
