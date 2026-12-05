//! Transfers: the exports and imports that run as jobs on a connection of their own (arch §4).
//!
//! [`State::transfers`](crate::State::transfers) lists the running ones, at most one per
//! connection (arch §3.6 Q6; a preview may run beside it and is not listed). The finished one's
//! outcome is its job's result, and [`State::last_transfer`](crate::State::last_transfer) keeps
//! the latest one for an agent that did not wait (`lastTransfer` in `document.inspect`).
//!
//! The skeleton (M4.1) holds the types and the checks; the jobs come with their commands' cards.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use dbee_core::TableRef;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[cfg(feature = "fakes")]
pub(crate) mod fakes;

use crate::jobs::Stop;
use crate::{ConnectionId, JobId, Json, Session, TabId};

/// What a transfer moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferKind {
    /// A table, tables or a query result to files (dbee's code).
    Export,
    /// A file into a table, existing or new (dbee's code).
    Import,
    /// A whole database to a file, with the engine's tool (SQLite: dbee's code).
    DatabaseExport,
    /// A file into a database, new or replaced, with the engine's tool (SQLite: dbee's code).
    DatabaseImport,
}

impl TransferKind {
    /// `export`, `import`, `databaseExport` or `databaseImport`.
    pub fn id(self) -> &'static str {
        match self {
            TransferKind::Export => "export",
            TransferKind::Import => "import",
            TransferKind::DatabaseExport => "databaseExport",
            TransferKind::DatabaseImport => "databaseImport",
        }
    }

    /// An export of either kind: `export.cancel` stops it; else `import.cancel` does.
    pub fn is_export(self) -> bool {
        matches!(self, TransferKind::Export | TransferKind::DatabaseExport)
    }

    /// Why the other transfer commands of its connection are off while it runs (flows-db §4.3).
    pub fn running_reason(self) -> &'static str {
        if self.is_export() { EXPORT_RUNNING } else { IMPORT_RUNNING }
    }
}

/// Why an export or import cannot start while an export runs on the connection.
pub const EXPORT_RUNNING: &str = "an export is running";
/// Why an export or import cannot start while an import runs on the connection.
pub const IMPORT_RUNNING: &str = "an import is running";

/// Where a transfer was started, so the UI draws its progress there (contract §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferFrom {
    /// A table, query or import tab.
    Tab(TabId),
    /// A table, from the tree.
    Table(TableRef),
    /// A schema, from the tree (several tables, a new table).
    Schema(String),
    /// A whole database (the connection's, or a MySQL-family database by name).
    Database(Option<String>),
}

impl TransferFrom {
    /// `{tab}`, `{schema, table}`, `{schema}` or `{database}`.
    pub fn to_json(&self) -> Json {
        match self {
            TransferFrom::Tab(tab) => json!({ "tab": tab }),
            TransferFrom::Table(t) => json!({ "schema": t.schema, "table": t.name }),
            TransferFrom::Schema(schema) => json!({ "schema": schema }),
            TransferFrom::Database(database) => json!({ "database": database }),
        }
    }
}

/// A transfer that runs. Its progress (`dbee_driver::transfer::Progress`, M4.3) joins it with the
/// first job that writes one.
#[derive(Clone, Debug)]
pub struct Transfer {
    pub job: JobId,
    pub kind: TransferKind,
    pub connection: ConnectionId,
    pub from: TransferFrom,
    /// The file written or read.
    pub file: Option<PathBuf>,
    pub started: Instant,
    /// What `export.cancel` and `import.cancel` set.
    pub(crate) stop: Arc<Stop>,
    /// What the job has done so far; the job writes it, the UI reads it each frame.
    pub progress: Arc<Progress>,
}

impl Transfer {
    /// As `document.inspect` lists it (arch §3.3), with its progress.
    pub fn summary(&self) -> Json {
        let p = &self.progress;
        let (object, step) = p.words();
        json!({
            "job": self.job,
            "kind": self.kind.id(),
            "connection": self.connection,
            "from": self.from.to_json(),
            "file": self.file,
            "rows": p.rows.load(Ordering::Relaxed),
            "total": p.total(),
            "bytes": p.bytes.load(Ordering::Relaxed),
            "bytesTotal": p.bytes_total(),
            "itemsDone": p.items_done.load(Ordering::Relaxed),
            "itemsTotal": p.items_total(),
            "share": p.share(),
            "object": object,
            "step": step.map(Step::id),
            "cancellable": step != Some(Step::Committing),
            "stopping": self.stop.is_set(),
            "ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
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

/// A transfer's progress, written by its job without a call into the session (arch §3.3). M4.3
/// moves it to `dbee_driver::transfer`, where both lanes' jobs write it.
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

/// A stable code with the engine's sentence (arch §3.3, "Words"): how `why`, `whatToDo`, each
/// `differs` item and each warning are given. The UI may word `code` itself or show `message` as it
/// is; object names sit in fields of their own, never only in the sentence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Words {
    pub code: String,
    /// A full sentence.
    pub message: String,
}

impl Words {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Words {
        Words { code: code.into(), message: message.into() }
    }
}

/// A warning a finished transfer carries in its result's `warnings` (arch §3.3): a stable code, the
/// object it is about when there is one, and a sentence the UI may show as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Warning {
    pub code: WarningCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    pub message: String,
}

/// The codes a [`Warning`] has so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WarningCode {
    /// A table import without UPDATE on the sequence (arch §3.5).
    SequenceNotAdvanced,
    /// A SQLite export's contentless full-text table (arch §5.9).
    ContentlessFullText,
    /// A `SET` the executor dropped for an older server (arch §5.6).
    SettingDropped,
    /// MySQL: a routine's grants were not kept (arch §5.7.2).
    RoutineGrantsNotKept,
    /// A foreign key already had rows referencing nothing before the replace; it was left so
    /// (Postgres: added again `NOT VALID`).
    ForeignKeyDamagedBefore,
    /// A view already failed before the replace; it was left as it was.
    ViewBrokenBefore,
}

impl WarningCode {
    pub const ALL: [WarningCode; 6] = [
        WarningCode::SequenceNotAdvanced,
        WarningCode::ContentlessFullText,
        WarningCode::SettingDropped,
        WarningCode::RoutineGrantsNotKept,
        WarningCode::ForeignKeyDamagedBefore,
        WarningCode::ViewBrokenBefore,
    ];

    /// The code as serialized (`sequenceNotAdvanced`, …).
    pub fn id(self) -> &'static str {
        match self {
            WarningCode::SequenceNotAdvanced => "sequenceNotAdvanced",
            WarningCode::ContentlessFullText => "contentlessFullText",
            WarningCode::SettingDropped => "settingDropped",
            WarningCode::RoutineGrantsNotKept => "routineGrantsNotKept",
            WarningCode::ForeignKeyDamagedBefore => "foreignKeyDamagedBefore",
            WarningCode::ViewBrokenBefore => "viewBrokenBefore",
        }
    }

    /// The code named `id`.
    pub fn parse(id: &str) -> Option<WarningCode> {
        WarningCode::ALL.into_iter().find(|c| c.id() == id)
    }
}

/// The errors of the export and import commands (contract §3.5, arch §3.2 `badMapping`) with
/// their `data`; [`TransferError::into_error`] makes the `EngineError::Db` a command answers.
/// `row` is the 1-based data record, `line` the file's line (CSV and JSON Lines).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum TransferError {
    /// `server`: the server refused a row.
    #[serde(rename_all = "camelCase")]
    Server {
        server_code: String,
        detail: Option<String>,
        hint: Option<String>,
        row: Option<u64>,
        line: Option<u64>,
        column: Option<String>,
        table_column: Option<String>,
    },
    /// `connectionLost`: the connection broke; an import was rolled back by the server.
    ConnectionLost { row: Option<u64> },
    /// `sameKey`: `sameKey: "stop"` met a key that is there: column → value.
    SameKey { row: u64, line: Option<u64>, key: Json },
    /// `badValue`: a value the chosen number or date format cannot read.
    BadValue { row: u64, line: Option<u64>, column: String, value: String },
    /// `badFile`: not CSV or JSON as expected (a ragged row, bad JSON, not UTF-8).
    BadFile { path: PathBuf, row: Option<u64>, line: Option<u64>, message: String },
    /// `file`: the file cannot be opened, read, written or renamed.
    File { path: PathBuf, os: String },
    /// `noColumns`: no file column matches a table column.
    #[serde(rename_all = "camelCase")]
    NoColumns { file_columns: Vec<String> },
    /// `badMapping`: a `columns` entry refused (arch §3.2); `why` is `noSuchColumn`, `twice`,
    /// `noSuchFileColumn`, `ambiguousFileColumn`, `generated`, `needsValue` or `noColumns`.
    BadMapping { column: String, why: String },
    /// `cancelled`: stopped; nothing written, no file left.
    Cancelled {},
}

impl TransferError {
    /// The error's `code`.
    pub fn code(&self) -> &'static str {
        match self {
            TransferError::Server { .. } => "server",
            TransferError::ConnectionLost { .. } => "connectionLost",
            TransferError::SameKey { .. } => "sameKey",
            TransferError::BadValue { .. } => "badValue",
            TransferError::BadFile { .. } => "badFile",
            TransferError::File { .. } => "file",
            TransferError::NoColumns { .. } => "noColumns",
            TransferError::BadMapping { .. } => "badMapping",
            TransferError::Cancelled {} => "cancelled",
        }
    }

    /// The error a command answers, `message` being its plain first line.
    pub fn into_error(self, message: impl Into<String>) -> crate::EngineError {
        crate::EngineError::Db { code: self.code(), message: message.into(), data: serde_json::to_value(&self).unwrap_or_default() }
    }
}

/// The transfer running on connection `id`, when one does.
pub fn running_on(s: &Session, id: ConnectionId) -> Option<&Transfer> {
    s.state.transfers.iter().find(|t| t.connection == id)
}

/// Connection `id` closes (`connection.close`, with `force` too): each of its transfers is told to
/// stop and leaves [`State::transfers`](crate::State::transfers). Their jobs end on their own, and
/// their results are dropped with the connection.
pub(crate) fn connection_closed(s: &mut Session, id: ConnectionId) {
    s.state.transfers.retain(|t| {
        if t.connection == id {
            t.stop.stop();
        }
        t.connection != id
    });
}

/// Why no other transfer may start on connection `id` now: one runs there.
pub(crate) fn busy_reason(s: &Session, id: ConnectionId) -> Option<&'static str> {
    running_on(s, id).map(|t| t.kind.running_reason())
}

/// `enabled` of the commands that start a transfer: none runs on the active connection.
pub fn none_running(s: &Session) -> Result<(), String> {
    match s.state.connection(crate::Which::Active).and_then(|c| busy_reason(s, c.id)) {
        Some(why) => Err(why.into()),
        None => Ok(()),
    }
}

/// `{job?}` of `export.cancel` and `import.cancel` → `{job, sent, stopping?}`: stops the transfer
/// `job` names, else the one running on the active connection, when it is of the cancel's kind
/// (`exports`: an export or a database export; else an import or a database import). Nothing to
/// cancel is `{job: null, sent: false}`, not an error.
pub(crate) fn cancel(s: &mut Session, params: &Json, exports: bool) -> Result<crate::Outcome, crate::EngineError> {
    let job = crate::cmd::p::opt_usize(params, "job")?.map(|n| JobId(u64::try_from(n).unwrap_or(u64::MAX)));
    let active = s.state.connection(crate::Which::Active).map(|c| c.id);
    let found = s.state.transfers.iter().find(|t| t.kind.is_export() == exports && job.map_or(Some(t.connection) == active, |j| t.job == j));
    Ok(crate::Outcome::Done(match found {
        None => json!({ "job": job, "sent": false }),
        Some(t) => {
            let sent = t.stop.stop();
            if sent { json!({ "job": t.job, "sent": true }) } else { json!({ "job": t.job, "sent": false, "stopping": true }) }
        }
    }))
}
