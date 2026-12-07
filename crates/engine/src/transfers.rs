//! Transfers: the exports and imports that run as jobs on a connection of their own.
//!
//! [`State::transfers`](crate::State::transfers) lists the running ones, at most one per
//! connection (a preview may run beside it and is not listed). The finished one's
//! outcome is its job's result, and [`State::last_transfer`](crate::State::last_transfer) keeps
//! the latest one for an agent that did not wait (`lastTransfer` in `document.inspect`).
//!
//! Each transfer runs on a connection of its own, opened by `side` (query runs open theirs
//! there too), and writes its files through `dbee_driver::PartFile`. Its [`Progress`] and [`Step`]
//! are the driver crate's (`dbee_driver::transfer`), so the drivers and the tool runner write them.
//!
//! [`start`] runs a transfer's job and lists it while it runs; the work itself is its command's.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use dbee_core::TableRef;
pub use dbee_driver::transfer::{Progress, Step};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[cfg(feature = "fakes")]
pub(crate) mod fakes;
pub(crate) mod side;

use dbee_driver::DbError;

use crate::jobs::Stop;
use crate::{ConnectionId, EngineError, JobId, Json, Session, TabId};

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

    /// Why the other transfer commands of its connection are off while it runs.
    pub fn running_reason(self) -> &'static str {
        if self.is_export() { EXPORT_RUNNING } else { IMPORT_RUNNING }
    }
}

/// Why an export or import cannot start while an export runs on the connection.
pub const EXPORT_RUNNING: &str = "an export is running";
/// Why an export or import cannot start while an import runs on the connection.
pub const IMPORT_RUNNING: &str = "an import is running";

/// Where a transfer was started, so the UI draws its progress there.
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

/// A transfer that runs.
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
    /// A cancel was asked for and the transfer has not ended yet (`STOPPING`).
    pub fn stopping(&self) -> bool {
        self.stop.is_set()
    }

    /// It can still be cancelled: false only while it commits.
    pub fn cancellable(&self) -> bool {
        self.progress.words().1 != Some(Step::Committing)
    }

    /// As `document.inspect` lists it, with its progress.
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
            "stopping": self.stopping(),
            "ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

/// A stable code with the engine's sentence: how `why`, `whatToDo`, each
/// `differs` item and each warning are given. The UI may word `code` itself or show `message` as it
/// is; object names sit in fields of their own, never only in the sentence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Words {
    pub code: String,
    /// A full sentence.
    pub message: String,
    /// The object the words are about (a table, a variable), when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
}

impl Words {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Words {
        Words { code: code.into(), message: message.into(), object: None }
    }

    /// The same words, about `object`.
    pub fn about(mut self, object: impl Into<String>) -> Words {
        self.object = Some(object.into());
        self
    }
}

/// A warning a finished transfer carries in its result's `warnings`: a stable code, the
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
    /// A table import without UPDATE on the sequence.
    SequenceNotAdvanced,
    /// A SQLite export's contentless full-text table.
    ContentlessFullText,
    /// A `SET` the executor dropped for an older server.
    SettingDropped,
    /// MySQL: a routine's grants were not kept.
    RoutineGrantsNotKept,
    /// A foreign key already had rows referencing nothing before the replace; it was left so
    /// (Postgres: added again `NOT VALID`).
    ForeignKeyDamagedBefore,
    /// A view already failed before the replace; it was left as it was.
    ViewBrokenBefore,
    /// Rows of the file's own tables reference nothing among the file's tables: imported as the
    /// file has them (the count in the message, `object` the first table).
    ForeignKeyDamagedInFile,
    /// A query re-run: a setting of the tab's session the fresh connection refused.
    SettingNotCopied,
    /// A query re-run: the tab's session settings could not all be read (MySQL without
    /// `performance_schema`), so only a fixed list was copied.
    SessionSettingsUnknown,
    /// An export to JSON, JSON Lines or SQL: a column whose name the result has twice was
    /// written under a new name (the object).
    ColumnRenamed,
    /// A MySQL-family database export: the account may not read the database's events (the
    /// right is named in the message); the file holds none.
    EventsLeftOut,
    /// The same for routines.
    RoutinesLeftOut,
    /// The same for triggers.
    TriggersLeftOut,
    /// The same for MySQL's masking policies.
    MaskingPoliciesLeftOut,
    /// A query re-run exported as SQL on MySQL or MariaDB: the tab's time zone is the server's
    /// `SYSTEM` zone, which the file cannot name, so it sets no zone for its loader.
    ZoneNotNamed,
    /// A MySQL-family import into a new database: column defaults that read a sequence of the
    /// file's own database were made to read the new database's sequence of that name; `object`
    /// is the first table, the message gives the count.
    DefaultsRepointed,
    /// A query's SQL file on MySQL or MariaDB: a `TIMESTAMP` column (the object) holds, or may
    /// hold, a local time the tab's time zone has twice (the hour its clocks are turned back),
    /// which the file cannot tell apart from the other instant of that time.
    LocalTimeTwice,
}

impl WarningCode {
    pub const ALL: [WarningCode; 17] = [
        WarningCode::SequenceNotAdvanced,
        WarningCode::ContentlessFullText,
        WarningCode::SettingDropped,
        WarningCode::RoutineGrantsNotKept,
        WarningCode::ForeignKeyDamagedBefore,
        WarningCode::ViewBrokenBefore,
        WarningCode::ForeignKeyDamagedInFile,
        WarningCode::SettingNotCopied,
        WarningCode::SessionSettingsUnknown,
        WarningCode::ColumnRenamed,
        WarningCode::EventsLeftOut,
        WarningCode::RoutinesLeftOut,
        WarningCode::TriggersLeftOut,
        WarningCode::MaskingPoliciesLeftOut,
        WarningCode::ZoneNotNamed,
        WarningCode::DefaultsRepointed,
        WarningCode::LocalTimeTwice,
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
            WarningCode::ForeignKeyDamagedInFile => "foreignKeyDamagedInFile",
            WarningCode::SettingNotCopied => "settingNotCopied",
            WarningCode::SessionSettingsUnknown => "sessionSettingsUnknown",
            WarningCode::ColumnRenamed => "columnRenamed",
            WarningCode::EventsLeftOut => "eventsLeftOut",
            WarningCode::RoutinesLeftOut => "routinesLeftOut",
            WarningCode::TriggersLeftOut => "triggersLeftOut",
            WarningCode::MaskingPoliciesLeftOut => "maskingPoliciesLeftOut",
            WarningCode::ZoneNotNamed => "zoneNotNamed",
            WarningCode::DefaultsRepointed => "defaultsRepointed",
            WarningCode::LocalTimeTwice => "localTimeTwice",
        }
    }

    /// The code named `id`.
    pub fn parse(id: &str) -> Option<WarningCode> {
        WarningCode::ALL.into_iter().find(|c| c.id() == id)
    }
}

/// The errors of the export and import commands (`badMapping` among them) with
/// their `data`; [`TransferError::into_error`] makes the `EngineError::Db` a command answers.
/// `row` is the 1-based data record, `line` the file's line (CSV and JSON Lines).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum TransferError {
    /// `server`: the server refused a statement or a row.
    Server(ServerError),
    /// `connectionLost`: the connection broke; an import was rolled back by the server.
    ConnectionLost { row: Option<u64> },
    /// `sameKey`: `sameKey: "stop"` met a key that is there: column → value.
    SameKey { row: u64, line: Option<u64>, key: Json },
    /// `badValue`: a value the chosen number or date format cannot read.
    BadValue { row: u64, line: Option<u64>, column: String, value: String },
    /// `badFile`: not CSV or JSON as expected (a ragged row, bad JSON, not UTF-8); `cut` when the
    /// file ends in the middle of a character or a quoted value.
    BadFile {
        path: PathBuf,
        row: Option<u64>,
        line: Option<u64>,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cut: Option<crate::cmd::import::Cut>,
    },
    /// `file`: the file cannot be opened, read, written or renamed.
    File { path: PathBuf, os: String },
    /// `noColumns`: no file column matches a table column.
    #[serde(rename_all = "camelCase")]
    NoColumns { file_columns: Vec<String> },
    /// `badMapping`: a `columns` entry refused; `why` is `noSuchColumn`, `twice`,
    /// `noSuchFileColumn`, `ambiguousFileColumn`, `generated`, `needsValue` or `noColumns`.
    BadMapping { column: String, why: String },
    /// `cancelled`: stopped; nothing written, no file left.
    Cancelled {},
    /// `rerunWrites`: a query result's re-run tried to write and its read-only transaction
    /// refused it: nothing was written and no file left; the `shown` rows held can be exported.
    RerunWrites { shown: u64 },
    /// `rerunTemporaryTable`: a query result's statement reads `table`, a temporary table of the
    /// tab's session, which a connection of its own would not see (or would read the permanent
    /// table of that name instead): not run again, no file left; the `shown` rows can be exported.
    RerunTemporaryTable { shown: u64, table: String },
    /// `staleResult`: a query result's export named the tab's run (`run`) that made the result,
    /// and the result at that place is now another run's (its number, `run`; null when the place
    /// holds none): nothing was written.
    StaleResult { run: Option<u64> },
    /// `fileChanged`: the file at `path` is no longer the one previewed (its `stamp`): another
    /// file is there, or it was written since. Nothing was read or written.
    FileChanged { path: PathBuf },
}

impl TransferError {
    /// The error's `code`.
    pub fn code(&self) -> &'static str {
        match self {
            TransferError::Server(_) => "server",
            TransferError::ConnectionLost { .. } => "connectionLost",
            TransferError::SameKey { .. } => "sameKey",
            TransferError::BadValue { .. } => "badValue",
            TransferError::BadFile { .. } => "badFile",
            TransferError::File { .. } => "file",
            TransferError::NoColumns { .. } => "noColumns",
            TransferError::BadMapping { .. } => "badMapping",
            TransferError::Cancelled {} => "cancelled",
            TransferError::RerunWrites { .. } => "rerunWrites",
            TransferError::RerunTemporaryTable { .. } => "rerunTemporaryTable",
            TransferError::StaleResult { .. } => "staleResult",
            TransferError::FileChanged { .. } => "fileChanged",
        }
    }

    /// The error a command answers, `message` being its plain first line.
    pub fn into_error(self, message: impl Into<String>) -> crate::EngineError {
        crate::EngineError::Db { code: self.code(), message: message.into(), data: serde_json::to_value(&self).unwrap_or_default() }
    }
}

/// `server`'s `data`, under every command that answers it: the server's own words, and where in
/// the work it happened. Each optional field is absent when unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerError {
    /// The server's error code (Postgres SQLSTATE `42704`, MySQL's number `1146`).
    pub server_code: String,
    /// The server's message.
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The file's line (1-based): the statement's first line, or the row's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// The statement refused, its first words (a database import).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    /// The 1-based data record refused (a table import).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<u64>,
    /// The file's column the refused value came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// The table's column it went to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_column: Option<String>,
    /// What the failure was, when the server's code says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known: Option<dbee_dump::run::Cause>,
    /// What `known` is about: the role, the table waited for, the unknown setting. Never a cell
    /// value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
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

/// What a transfer is, for [`start`].
pub(crate) struct Started {
    pub kind: TransferKind,
    pub connection: ConnectionId,
    pub from: TransferFrom,
    pub file: Option<PathBuf>,
    /// What `export.cancel` and `import.cancel` set; `work` stops on it.
    pub stop: Arc<Stop>,
    /// What `work` writes as it goes.
    pub progress: Arc<Progress>,
}

/// A transfer's failure as its job ends: the error its command answers, and for a tool that
/// failed what `lastTransfer` adds: its command line (paths only), its output, and how many of
/// its first output lines were left out of that.
pub(crate) struct Failed(pub(crate) Box<(EngineError, Option<(String, String, u64)>)>);

impl From<EngineError> for Failed {
    fn from(error: EngineError) -> Self {
        Failed(Box::new((error, None)))
    }
}

impl Failed {
    /// Its `lastTransfer`.
    fn last_transfer(&self, job: Option<JobId>) -> Json {
        let (error, tool) = &*self.0;
        let mut last = json!({ "job": job, "code": error.code(), "message": error.to_string(), "data": error.data() });
        if let (Some((command, output, dropped)), Some(m)) = (tool, last.as_object_mut()) {
            m.insert("command".into(), json!(command));
            m.insert("output".into(), json!(output));
            m.insert("dropped".into(), json!(dropped));
        }
        last
    }
}

/// Runs what `work` makes of the job's id as the job of command `label`, and lists it in
/// [`State::transfers`](crate::State::transfers) until its result is applied. A result gets the
/// job's `job` and `ms`, and `warnings` when the work gave none (`[]`), and `then` runs with it;
/// an error stays as it is. Either is kept as [`State::last_transfer`](crate::State::last_transfer),
/// an error with its job and a tool's command and output ([`Failed`]). When the connection closed
/// meanwhile, the result is dropped.
pub(crate) fn start<F, E>(
    s: &mut Session,
    label: &'static str,
    t: Started,
    work: impl FnOnce(JobId) -> F,
    then: impl FnOnce(&mut Session) + Send + 'static,
) -> JobId
where
    F: Future<Output = Result<Json, E>> + Send + 'static,
    E: Into<Failed> + Send + 'static,
{
    let Started { kind, connection, from, file, stop, progress } = t;
    let started = Instant::now();
    // The session spawns one job at a time: the id `next_id` names is the one the spawn takes.
    let work = work(s.jobs.next_id());
    let job = s.spawn_stoppable_job(label, Arc::clone(&stop), async move {
        let r = work.await.map_err(Into::into);
        let apply: crate::Apply = Box::new(move |s: &mut Session| {
            let job = s.applying_job();
            let Some(at) = s.state.transfers.iter().position(|t| Some(t.job) == job) else {
                return Ok(crate::cmd::ignored());
            };
            s.state.transfers.remove(at);
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let r = r.map(|mut v| {
                if let Some(m) = v.as_object_mut() {
                    m.insert("job".into(), json!(job));
                    m.insert("ms".into(), json!(ms));
                    m.entry("warnings").or_insert(json!([]));
                }
                v
            });
            s.state.last_transfer = Some(match &r {
                Ok(v) => v.clone(),
                Err(f) => f.last_transfer(job),
            });
            if r.is_ok() {
                then(s);
            }
            r.map_err(|f: Failed| f.0.0)
        });
        apply
    });
    s.state.transfers.push(Transfer { job, kind, connection, from, file, started: Instant::now(), stop, progress });
    job
}

/// A database error in a transfer as its command answers it: the server's error
/// with its code, detail and hint; a lost connection; a cancel; else the connection's own error
/// (a side connection that could not log in, its tunnel, …).
pub(crate) fn db_failed(e: &DbError) -> EngineError {
    let message = e.to_string();
    match e {
        DbError::Server(se) => TransferError::Server(ServerError {
            server_code: se.code.clone(),
            message: se.message.clone(),
            detail: se.detail.clone(),
            hint: se.hint.clone(),
            ..ServerError::default()
        })
        .into_error(message),
        DbError::ConnectionLost => TransferError::ConnectionLost { row: None }.into_error(message),
        DbError::Cancelled => cancelled(),
        _ => crate::cmd::connection::db_error(e),
    }
}

/// `cancelled`: what a stopped transfer answers.
pub(crate) fn cancelled() -> EngineError {
    TransferError::Cancelled {}.into_error("Cancelled; nothing was written or changed.")
}

/// `file`: `path` could not be written, as the system said (`os`, kept as it was in the data);
/// the message says it in plain words ([`plain_reason`]).
pub(crate) fn file_failed(path: &std::path::Path, os: impl Into<String>) -> EngineError {
    let os = os.into();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let message = format!("dbee can't write {}: {}.", as_said(path, home.as_deref()), plain_reason(&os));
    TransferError::File { path: path.to_owned(), os }.into_error(message)
}

/// A part file's error as every export answers it: a file there is the question `overwriteFile`;
/// outside an isolated run's folders, `config`; a folder there, or a file that cannot be written,
/// a `file` error.
pub(crate) fn part_failed(path: &std::path::Path, e: dbee_driver::PartError) -> EngineError {
    use dbee_driver::PartError;
    match e {
        PartError::Exists(at) => overwrite_question(&at),
        PartError::NotAllowed(message) => EngineError::Db { code: "config", message, data: json!({ "path": path }) },
        PartError::NotAFile(at) => file_failed(&at, "it is a folder or another thing that is not a file"),
        PartError::Io { path, os } => file_failed(&path, os),
    }
}

/// `needsConfirm` `overwriteFile`: a file is at `path`.
pub(crate) fn overwrite_question(path: &std::path::Path) -> EngineError {
    EngineError::Needs {
        need: crate::Need::Confirm { what: "overwriteFile".into() },
        message: format!("{} is there already. Replace it?", path.display()),
    }
}

/// `needsConfirm` `overwriteFiles`: `count` of the files are in `folder` already.
pub(crate) fn overwrite_files_question(count: usize, folder: &std::path::Path) -> EngineError {
    EngineError::Needs {
        need: crate::Need::Confirm { what: "overwriteFiles".into() },
        message: format!("{count} of the files are in {} already. Replace them?", folder.display()),
    }
}

/// Starts `f` on a blocking thread at once: its result when awaited; a thread that ended without
/// its result is an `internal` error. Called from inside the job's runtime.
pub(crate) fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> impl std::future::Future<Output = Result<T, EngineError>> + Send {
    let thread = tokio::task::spawn_blocking(f);
    async move { thread.await.map_err(|e| EngineError::Internal { id: "export".into(), msg: e.to_string() }) }
}

/// `path` as a message says it: inside the home folder `home`, from `~`.
pub(crate) fn as_said(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    match home.filter(|h| !h.as_os_str().is_empty()).and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// What the system said about a file, in plain words. A system error is named by its kind (Rust
/// writes one as `<text> (os error <n>)`), with what to do where there is one thing to do; any
/// other reason stays as it is.
fn plain_reason(os: &str) -> String {
    use std::io::ErrorKind as K;
    let os = os.trim().trim_end_matches('.');
    let Some((text, code)) = os.strip_suffix(')').and_then(|t| t.rsplit_once(" (os error ")) else { return os.to_owned() };
    let Ok(code) = code.parse::<i32>() else { return os.to_owned() };
    let words = match std::io::Error::from_raw_os_error(code).kind() {
        K::PermissionDenied => "permission denied. Choose a folder you can write to",
        K::NotFound => "its folder is not there",
        K::ReadOnlyFilesystem => "the disk is read-only. Choose a folder on another disk",
        K::StorageFull | K::QuotaExceeded => "the disk is full. Free some space, or choose another disk",
        K::InvalidFilename => "its name is too long",
        K::IsADirectory => "it is a folder",
        K::NotADirectory => "a part of its path is a file, not a folder",
        _ => {
            let mut chars = text.chars();
            return chars.next().map(|c| c.to_lowercase().chain(chars).collect()).unwrap_or_default();
        }
    };
    words.to_owned()
}

/// The longest file name, in bytes, that most file systems hold.
pub(crate) const NAME_MAX: usize = 255;

/// `file` for a path whose file name is longer than [`NAME_MAX`].
pub(crate) fn name_too_long(path: &std::path::Path) -> Option<EngineError> {
    let bytes = path.file_name()?.len();
    (bytes > NAME_MAX).then(|| {
        let message = format!("The file name is too long: {bytes} bytes, and a file name holds at most {NAME_MAX}. Choose a shorter one.");
        TransferError::File { path: path.to_owned(), os: "name too long".into() }.into_error(message)
    })
}
