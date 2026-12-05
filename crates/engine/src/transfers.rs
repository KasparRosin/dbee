//! Transfers: the exports and imports that run as jobs on a connection of their own (arch §4).
//!
//! [`State::transfers`](crate::State::transfers) lists the running ones, at most one per
//! connection (arch §3.6 Q6; a preview may run beside it and is not listed). The finished one's
//! outcome is its job's result, and [`State::last_transfer`](crate::State::last_transfer) keeps
//! the latest one for an agent that did not wait (`lastTransfer` in `document.inspect`).
//!
//! The skeleton (M4.1) holds the types and the checks; the jobs come with their commands' cards.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use dbee_core::TableRef;
use serde_json::json;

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
}

impl Transfer {
    /// As `document.inspect` lists it (arch §3.3); the counts join with the progress.
    pub fn summary(&self) -> Json {
        json!({
            "job": self.job,
            "kind": self.kind.id(),
            "connection": self.connection,
            "from": self.from.to_json(),
            "file": self.file,
            "stopping": self.stop.is_set(),
            "ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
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
