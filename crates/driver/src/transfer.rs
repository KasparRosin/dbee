//! What a transfer's code shares across the drivers, the export and import code (`dbee-transfer`),
//! the dump tools' runner (`dbee-dump`) and the engine (arch §2.1, §3.3): the [`Progress`] a job
//! writes and the UI reads, the [`Step`] it is in, and the bounded channel a driver streams rows
//! into ([`RowsOut`]) through [`Connection::stream`](crate::Connection::stream), which MySQL and
//! MariaDB implement so far.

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
}

/// How a stream ended: the rows it sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamEnd {
    pub rows: u64,
}

/// What a transfer does when it is not just working (arch §3.3 `step`); the UI words it.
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
/// each frame (arch §3.3): the counts done, the totals when known, the object worked on and the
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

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
