//! A whole database to a file and back, with the engine's own tools (SQLite: dbee's code):
//! `database.export`, `database.import`, `database.inspectFile`, `database.findTools`,
//! `database.setTool`, `database.undoInterrupted`. Cancelled through `export.cancel` and
//! `import.cancel`. Also `connection.openDatabase` (OPEN after an import into a new database),
//! which asks `connection.close`'s questions through
//! [`close_questions`](super::connection::close_questions).
//!
//! This file registers every command with its `enabled` check and
//! its params, opens the two dialogs on `dialog: true`, and answers every other run `disabled`
//! ([`super::COMES_LATER`]). It also holds the hooks the shared files call, so later work stays
//! here: [`after_connect`] (after every successful connect) and [`replace_blocks`] (in the table
//! tabs' refusals).

mod export;
mod import;
mod inspect;
mod my_export;
mod my_import;
mod replace;
mod sqlite_export;
mod sqlite_import;
mod sqlite_replace;
mod tools;

#[cfg(feature = "fakes")]
pub(crate) use tools::{install, misfit_words};

use std::path::PathBuf;
use std::sync::Arc;

use dbee_config::DbKind;
use dbee_config::settings::{Folder, ToolFamily, load_folder};
use dbee_core::TableRef;
use dbee_driver::transfer::Progress;
use dbee_driver::{ApplyGate, Connection};
use serde::Serialize;
use serde_json::json;

use super::{
    CommandSpec, always, bad, comes_later, connected, connection_param, dialog_param, needed_connection, needed_path, needs_db, open_dialog, p,
    transfer_path, writable,
};
pub use dbee_dump::run::Cause;

use crate::jobs::Stop;
use crate::transfers::{ServerError, Started, TransferFrom, TransferKind, Words, part_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

pub(crate) const SPECS: &[CommandSpec] = &[
    CommandSpec {
        id: "database.export",
        label: "Export Database…",
        menu: &["File"],
        shortcut: None,
        params: "{connection?, database?, what?: \"both\" | \"structure\" | \"data\", tables?: [{schema, table}], format?: \"archive\" | \"sql\", path, keepOwners?, force?, dialog?}",
        enabled: export_enabled,
        run: export,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "database.import",
        label: "Import Database…",
        menu: &["File"],
        shortcut: None,
        params: "{connection?, path, into: \"new\" | \"replace\", name?, file?, database?, schema?, tables?: [{schema, table}], keepOwners?, confirmed?, dialog?}",
        enabled: import_enabled,
        run: import,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "database.inspectFile",
        label: "Inspect Dump File",
        menu: &[],
        shortcut: None,
        params: "{path, connection?, schema?, tables?: [{schema, table}]}",
        enabled: always,
        run: inspect_file,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "database.findTools",
        label: "Find Database Tools",
        menu: &[],
        shortcut: None,
        params: "{connection?}",
        enabled: connected,
        run: find_tools,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "database.setTool",
        label: "Choose Database Tool",
        menu: &[],
        shortcut: None,
        params: "{family: \"postgres\" | \"mysql\" | \"mariadb\", path: absolute path | null}",
        enabled: always,
        run: set_tool,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "database.undoInterrupted",
        label: "Undo Interrupted Import",
        menu: &[],
        shortcut: None,
        params: "{connection?, journal}",
        enabled: writable,
        run: undo_interrupted,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "connection.openDatabase",
        label: "Open Database",
        menu: &[],
        shortcut: None,
        params: "{connection?, database, force?, accept?, confirm?}",
        enabled: connected,
        run: open_database,
        journal: false,
        undoable: false,
    },
];

// ---- state types ------------------------------------------------------------------------------

/// What `database.findTools` found for a connection, kept in `State::tools`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolState {
    /// `postgres`, `mysql` or `mariadb` ([`ToolFamily::as_str`]).
    pub family: String,
    pub needs: ToolNeed,
    /// The tool a run would use; `None` when none fits.
    pub chosen: Option<ToolChosen>,
    /// Every candidate looked at, fitting or not.
    pub found: Vec<ToolFound>,
    /// How to install a fitting tool on this machine.
    pub install: Option<InstallHint>,
    /// The Flatpak build: discovery is skipped, and the dialog says which builds can.
    pub sandboxed: bool,
    /// A refusal known before the run, from the connection, the chosen tool and the kind of run
    /// alone: the dialog shows it and keeps its main button off, and a run called
    /// anyway answers it as `toolRefused`. `null` when none is known.
    pub refusal: Option<Refusal>,
    /// Per file format the export can write, whether the chosen tool makes it: `[{format:
    /// "archive" | "sql", fits, needs}]`. Empty for an import's state.
    pub formats: Vec<FormatFit>,
    /// What the chosen MySQL-family tool checks otherwise than dbee's own connection, which the
    /// dialog says beside it: through SSH under `verify-full` (`nameUnchecked`,
    /// `certificatePinned`). `null` otherwise.
    pub tls_note: Option<Words>,
}

/// Whether the chosen tool makes one file format, and the tool that format needs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatFit {
    pub format: String,
    pub fits: bool,
    pub needs: ToolNeed,
    /// What a file of this format written by the chosen tool needs to be restored: `pg_restore`
    /// (an archive) or `psql` (plain SQL) of 17 or newer when `pg_dump` 17 or newer writes it;
    /// `None` when any version reads it, or no tool is chosen.
    pub restore_needs: Option<ToolNeed>,
}

/// A refusal known before a run: `ToolState.refusal`, and `toolRefused`'s `data`.
/// What can land here: Postgres `verify-full` without a CA file when no found set has
/// libpq 16 or newer (export), a sandboxed build (export, and a Postgres archive's import).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    /// The first line, as the dialog shows it; its `code` names the case for agents and tests
    /// (`verifyFullWithoutCa`, `sandboxed`).
    pub why: Words,
    /// The second line: what the user can do about it.
    pub what_to_do: Words,
}

/// The tool a connection needs: `{tool: "pg_dump", atLeast: "18"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolNeed {
    pub tool: String,
    pub at_least: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolChosen {
    pub tool: String,
    pub version: String,
    pub path: String,
    /// The user's pick (`database.setTool`), not the search's.
    pub picked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolFound {
    pub tool: String,
    pub version: String,
    pub path: String,
    pub fits: bool,
    /// Why it does not fit (`tooOld`: "older than 18").
    pub why: Option<Words>,
}

/// How to install a missing tool on one system, as the dialog shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallHint {
    pub os: String,
    pub os_version: String,
    /// The command to copy.
    pub line: String,
    pub repository: Option<Repository>,
    pub distro_gives: Option<String>,
    pub conflicts: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Repository {
    pub name: String,
    /// The distro's own package is too old.
    pub needed: bool,
}

/// An interrupted MySQL-family replace found on a connection: its journal is held by
/// no session and not done. The window offers UNDO, which runs `database.undoInterrupted`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Leftover {
    pub connection: ConnectionId,
    /// The journal's id (`dbee_swap_<id>`'s `<id>`).
    pub journal: String,
    /// The database the replace was for.
    pub target: String,
}

// ---- errors ------------------------------------------------------------------------------------

/// The errors of the database commands with their `data`; [`DatabaseError::into_error`]
/// makes the `EngineError::Db` a command answers. Each `data` is the variant's fields, camelCase;
/// a field marked optional below is absent when unknown.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum DatabaseError {
    /// `toolMissing`: no fitting tool; `data` is the search's [`ToolState`].
    ToolMissing(Box<ToolState>),
    /// `toolRefused`: a refusal [`ToolState::refusal`] already reported, when called anyway.
    ToolRefused(Refusal),
    /// `toolFailed`: a tool ended non-zero.
    ToolFailed(ToolFailed),
    /// `server`: the server rejected a statement of the file during a database import (dbee's
    /// executor); nothing is committed. The same `data` as a table import's `server`.
    Server(ServerError),
    /// `dumpMismatch`: a file that cannot work on this connection.
    #[serde(rename_all = "camelCase")]
    DumpMismatch {
        file_kind: DumpKind,
        /// The connection's database type id (`postgres`, `mysql`, …).
        connection_kind: String,
    },
    /// `dumpRefused`: the executor's allowlist or the replace plan refused something; nothing is
    /// committed.
    #[serde(rename_all = "camelCase")]
    DumpRefused {
        why: Words,
        /// The object it is about, when one is.
        #[serde(skip_serializing_if = "Option::is_none")]
        object: Option<String>,
        /// The statement refused, its first [`STATEMENT_MAX`] characters.
        #[serde(skip_serializing_if = "Option::is_none")]
        statement: Option<String>,
        /// The file's line it starts on (1-based); absent where there is none (a file that is not
        /// UTF-8).
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<u64>,
        what_to_do: Words,
    },
    /// `dumpIncomplete`: a known tool's file without its trailer, or a cut final statement.
    #[serde(rename_all = "camelCase")]
    DumpIncomplete { made_by: MadeBy },
    /// `replaceRefused`: objects outside the file that depend on what it replaces and cannot be
    /// carried, every one named.
    #[serde(rename_all = "camelCase")]
    ReplaceRefused { objects: Vec<Dependent>, what_to_do: Words },
    /// `foreignKeyFails`: the new data leaves rows of a carried foreign key referencing nothing.
    ForeignKeyFails(ForeignKeyFails),
    /// `replaceRunning`: another session's swap holds this target.
    ReplaceRunning { target: String },
    /// `forwardRefused`: the SSH server did not carry the tool's connection to `host:port` (it
    /// refused the target, or could not reach it); `message` is its reason.
    ForwardRefused { host: String, port: u16, message: String },
    /// `viewBroken`: a view that read before the replace fails after it (SQLite); nothing is
    /// committed. `error` is the database's words.
    ViewBroken { view: String, error: String },
    /// `triggerBroken`: the triggers of a table the file does not make compiled before the
    /// replace and fail to after it (SQLite); nothing is committed. `error` is the database's
    /// words.
    TriggerBroken { table: String, triggers: Vec<String>, error: String },
}

impl DatabaseError {
    /// The error's `code`.
    pub fn code(&self) -> &'static str {
        match self {
            DatabaseError::ToolMissing(_) => "toolMissing",
            DatabaseError::ToolRefused(_) => "toolRefused",
            DatabaseError::ToolFailed(_) => "toolFailed",
            DatabaseError::Server(_) => "server",
            DatabaseError::DumpMismatch { .. } => "dumpMismatch",
            DatabaseError::DumpRefused { .. } => "dumpRefused",
            DatabaseError::DumpIncomplete { .. } => "dumpIncomplete",
            DatabaseError::ReplaceRefused { .. } => "replaceRefused",
            DatabaseError::ForeignKeyFails(_) => "foreignKeyFails",
            DatabaseError::ReplaceRunning { .. } => "replaceRunning",
            DatabaseError::ForwardRefused { .. } => "forwardRefused",
            DatabaseError::ViewBroken { .. } => "viewBroken",
            DatabaseError::TriggerBroken { .. } => "triggerBroken",
        }
    }

    /// The error a command answers, `message` being its plain first line. What comes from a tool's
    /// output or the file is cut here: an `object` to [`OBJECT_MAX`] characters, a `statement` to
    /// [`STATEMENT_MAX`].
    pub fn into_error(mut self, message: impl Into<String>) -> EngineError {
        match &mut self {
            DatabaseError::ToolFailed(ToolFailed { object, .. }) => cut(object.as_mut(), OBJECT_MAX),
            DatabaseError::Server(r) => {
                cut(r.object.as_mut(), OBJECT_MAX);
                cut(r.statement.as_mut(), STATEMENT_MAX);
            }
            DatabaseError::DumpRefused { object, statement, .. } => {
                cut(object.as_mut(), OBJECT_MAX);
                cut(statement.as_mut(), STATEMENT_MAX);
            }
            _ => {}
        }
        EngineError::Db { code: self.code(), message: message.into(), data: serde_json::to_value(&self).unwrap_or_default() }
    }
}

/// Cuts `text` to its first `max` characters.
fn cut(text: Option<&mut String>, max: usize) {
    if let Some(text) = text
        && let Some((at, _)) = text.char_indices().nth(max)
    {
        text.truncate(at);
    }
}

/// The most characters of an error's `object`.
pub const OBJECT_MAX: usize = 256;
/// The most characters of an error's `statement`: its first words.
pub const STATEMENT_MAX: usize = 120;

/// `toolFailed`'s `data`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolFailed {
    /// The tool's name (`pg_restore`).
    pub tool: String,
    /// Its exit code; `null` when a signal ended it.
    pub exit: Option<i32>,
    /// The first line of its error output.
    pub first_line: String,
    /// What the failure was, when the matcher knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known: Option<Cause>,
    /// What `known` is about, from the same matcher: the role, the definer, the table waited for,
    /// the constraint, the unknown setting or collation. Never a cell value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    /// The file's and the server's versions, which the first line names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub versions: Option<Versions>,
}

/// Where a file comes from and where it goes: `{file: "PostgreSQL 18", server: "PostgreSQL 14"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Versions {
    pub file: String,
    pub server: String,
}

/// The tool that made a file, from its header: `{tool: "pg_dump", version: "18.7"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MadeBy {
    pub tool: String,
    pub version: Option<String>,
}

/// An object `replaceRefused` names: `{kind: "view", schema, name, dependsOn: "shop.orders"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dependent {
    /// The object's kind (`view`, `rule`, `policy`, …).
    pub kind: String,
    pub schema: Option<String>,
    pub name: String,
    /// The replaced table it depends on, qualified.
    pub depends_on: String,
    /// When a confirmed replace finds the database changed since its inspection: `new`, listed
    /// now and not then, or `gone`, listed then and not now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
}

/// `foreignKeyFails`'s `data`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ForeignKeyFails {
    pub constraint: String,
    /// The table holding the foreign key, qualified.
    pub table: String,
    /// The table it references, qualified.
    pub references: String,
    /// One row's key that would reference nothing: column → value.
    pub sample: Json,
}

// ---- results ------------------------------------------------------------------------------------

/// What a dump file holds (`database.inspectFile`'s `kind`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DumpKind {
    PgArchive,
    PgSql,
    MysqlSql,
    MariadbSql,
    SqliteSql,
    /// SQL no known tool's header names.
    #[default]
    Sql,
}

/// `database.inspectFile`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileFacts {
    pub kind: DumpKind,
    /// Gzip, found by content.
    pub compressed: bool,
    pub source: Option<DumpSource>,
    pub made_by: Option<MadeBy>,
    /// When it was made, as its header says.
    pub made: Option<String>,
    /// A Postgres archive's format version (`1.16`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_format: Option<String>,
    /// Whether the known tool's trailer is there; `null` when the file has no known trailer.
    pub complete: Option<bool>,
    pub has_drops: bool,
    pub has_owners: bool,
    pub data_only: bool,
    /// An archive's tables, at most 10,000.
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "table_items")]
    pub tables: Option<Vec<TableRef>>,
    /// An archive's counts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objects: Option<ObjectCounts>,
    /// Whether it can go into this connection; when not, `why` and `whatToDo` say so.
    pub fits: bool,
    pub why: Option<Words>,
    pub what_to_do: Option<Words>,
    /// The tool an import of it needs, as `database.findTools` gives it: only a Postgres archive
    /// needs one (`pg_restore`); `null` for every other file.
    pub tool: Option<ToolState>,
    /// The file comes from a newer server than this one: tried, not refused; the server's own
    /// errors say what it cannot take.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub older_target: Option<Versions>,
    /// The name NEW DATABASE proposes: the file's database and the day it was made
    /// (`shop_2026_12_04`), else the file's name; lower case, other characters `_`; cut to the
    /// engine's limit on a character boundary; `_2`, `_3`, … when the server has that name.
    pub suggested_name: Option<String>,
    /// A file of rows inspected for an open PostgreSQL database: what a replace with it would
    /// empty, and what of the user's would run as it does; absent for every other file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Replaces>,
}

/// The most objects of one kind [`Replaces`] lists; its counts go on.
pub const REPLACES_LISTED: usize = 100;

/// What a replace with a file of rows would do on an open PostgreSQL database, said before it
/// runs: the tables whose rows are deleted, and the triggers, rules and row-security policies on
/// them, which run (or apply) as the rows are deleted and inserted. Each list holds at most
/// [`REPLACES_LISTED`]; its count is the whole number.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Replaces {
    /// The schema the rows go into (the `schema` asked for, else the connection's).
    pub schema: String,
    /// The tables the file fills, as the server folds their names.
    pub tables: Vec<String>,
    /// Every relation whose rows go, `schema.name`: the tables, and a partitioned table's
    /// partitions at every level (a plain table's inheritance children keep theirs).
    pub rows_of: Vec<String>,
    pub triggers: Vec<OnTable>,
    pub trigger_count: u64,
    pub rules: Vec<OnTable>,
    pub rule_count: u64,
    pub policies: Vec<OnTable>,
    pub policy_count: u64,
    /// A whole dump: the objects it makes, `schema.name`, each dropped (when the database has
    /// it) and made again from the file. For a whole dump `schema` is empty, `tables` empty and
    /// `rowsOf` the tables of the database that the file replaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objects: Option<Vec<String>>,
    /// A whole dump: those of `objects` the database has now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existed: Option<Vec<String>>,
    /// A whole dump: objects outside the file that depend on one it replaces (at most
    /// [`REPLACES_LISTED`]); when there are any, REPLACE is refused naming them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<Vec<Dependent>>,
    /// A whole dump: the objects it replaces whose owner is not the importing account or that
    /// have grants beyond their owner's (at most [`REPLACES_LISTED`]): a replace makes each again
    /// as the importing account, without those grants.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost: Option<Vec<Lost>>,
    /// A whole dump: what the database has on the tables it replaces that goes with them and
    /// that the file does not make again (at most [`REPLACES_LISTED`]), each with the statement
    /// that makes it again; `goneCount` is the whole number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gone: Option<Vec<Gone>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gone_count: Option<u64>,
    /// A hash of all that `goneCount` counts, each with its statement, listed or not (FNV-1a, 64
    /// bits, as hex): the token then covers what goes past the list too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gone_hash: Option<String>,
    /// Tables picked from an archive: those the replace restores (the picked ones and their
    /// partitions); `objects` is then what they bring, and nothing else of the archive is touched.
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "table_items")]
    pub picked: Option<Vec<TableRef>>,
    /// The file as inspected (its length, modification time and a hash of its bytes), so that
    /// the token covers what the file says as well as what the database has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<FileStamp>,
    /// A hash of everything above: `database.import`'s `confirmed`, so that the import refuses
    /// when the database or the file no longer gives the same.
    pub token: String,
}

/// A file as `inspectFile` read it, in [`Replaces`]: a replace confirmed with its token
/// refuses when the file is not the same.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileStamp {
    pub length: u64,
    /// Milliseconds since 1970; `None` when the system does not say.
    pub modified: Option<u64>,
    /// FNV-1a, 64 bits, of the file's bytes, as hex.
    pub hash: String,
}

/// Something a whole replace takes along with a table it drops that the file does not make
/// again: after the replace the database no longer has it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Gone {
    /// `trigger`, `rule`, `policy`, `comment` (the table's), `column comment`, `row security`,
    /// `forced row security` or `replica identity`.
    pub kind: String,
    /// The table it is on, `schema.name`.
    pub table: String,
    /// A trigger's, rule's or policy's name, a column comment's column; `None` for the others.
    pub name: Option<String>,
    /// The statement that makes it again on the table the file makes, as the catalog writes it;
    /// `None` when the catalog cannot write one.
    pub make_again: Option<String>,
    /// What goes, in words.
    pub message: String,
}

/// What goes with `schema.table` (`kind`, `name`), in words.
pub(crate) fn gone_words(kind: &str, schema: &str, table: &str, name: &str) -> String {
    let what = match kind {
        "comment" => format!("The comment on {schema}.{table}"),
        "column comment" => format!("The comment on the column {schema}.{table}.{name}"),
        "row security" => format!("Row-level security on {schema}.{table}"),
        "forced row security" => format!("Row-level security forced on {schema}.{table} for its owner"),
        "replica identity" => format!("The replica identity of {schema}.{table}"),
        other => format!("The {other} {name} on {schema}.{table}"),
    };
    format!("{what} goes with the table, and the file does not make it again.")
}

/// An object a whole replace makes again without its owner or grants, or with a right the
/// server gives by default that it had revoked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Lost {
    /// The server's word for its kind (`table`, `function`, …).
    pub kind: String,
    /// `schema.name`.
    pub object: String,
    /// Its owner now, when that is not the importing account (the replace makes it again owned
    /// by that account); empty when the importing account owns it already.
    pub owner: String,
    /// Its grants beyond its owner's, each `<role> <privilege>` (`PUBLIC SELECT`); a grant on one
    /// of a table's columns as `<role> <privilege> (<column>)`.
    pub grants: Vec<String>,
    /// The rights the server gives PUBLIC on a new object of its kind (EXECUTE on a routine,
    /// USAGE on a type) that were revoked from it: the replace gives them back, each
    /// `PUBLIC <privilege>`.
    pub gives_back: Vec<String>,
    /// What the replace does to its owner and rights, in words.
    pub message: String,
}

/// A trigger, rule or policy and the table it is on (`schema.name`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct OnTable {
    pub table: String,
    pub name: String,
}

/// The server a file was dumped from, as far as its header says.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DumpSource {
    /// `PostgreSQL`, `MySQL`, `MariaDB` or `SQLite`.
    pub engine: String,
    pub version: Option<String>,
    pub database: Option<String>,
}

/// Counts of what a file makes, or what a replace replaced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ObjectCounts {
    pub tables: u64,
    pub views: u64,
    pub routines: u64,
    pub triggers: u64,
    pub events: u64,
}

/// `database.import`'s `replaced`: what the replace replaced, and what it carried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Replaced {
    #[serde(flatten)]
    pub objects: ObjectCounts,
    /// Foreign keys from tables outside the file, dropped and added again, validated.
    pub carried_foreign_keys: u64,
    /// The target's grants and owners were applied again.
    pub grants_kept: bool,
}

/// A statement of the file a whole PostgreSQL replace did not run (`replaced.leftOut`): the DROP
/// of a partition's copy of its parent's constraint, or of an index attached to its parent's
/// index, which the server refuses alone and the DROP of its table takes along.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeftOut {
    /// `constraint` or `index`.
    pub kind: String,
    /// `schema.table.constraint`, or `schema.index`.
    pub object: String,
    /// The parent table it comes from, `schema.name`.
    pub taken_with: String,
}

/// `tables` as the commands take them: `[{schema, table}]`.
fn table_items<S: serde::Serializer>(tables: &Option<Vec<TableRef>>, s: S) -> Result<S::Ok, S::Error> {
    match tables {
        Some(tables) => s.collect_seq(tables.iter().map(|t| json!({ "schema": t.schema, "table": t.name }))),
        None => s.serialize_none(),
    }
}

// ---- hooks the shared files call ---------------------------------------------------------------

/// Called once a connect or reconnect of connection `id` has succeeded, after it joined the state:
/// where leftovers are looked for. Nothing yet but the fakes' leftover.
pub(crate) fn after_connect(_s: &mut Session, _id: ConnectionId) {
    #[cfg(feature = "fakes")]
    crate::transfers::fakes::after_connect(_s, _id);
}

/// Why table `table` of connection `id` refuses loads, counts, Apply and refresh now: a replace of
/// its database runs (`Connected::replacing`, while its job is among the running transfers).
pub(crate) fn replace_blocks(s: &Session, id: ConnectionId, _table: &TableRef) -> Option<String> {
    let (job, database) = s.state.connection(Which::Id(id))?.replacing.as_ref()?;
    s.state
        .transfers
        .iter()
        .any(|t| t.job == *job)
        .then(|| format!("An import is replacing rows of {database}'s tables; this table waits until it ends."))
}

// ---- enabled ------------------------------------------------------------------------------------

/// Not lost, and no other transfer on the connection.
fn export_enabled(s: &Session) -> Result<(), String> {
    needs_db(s)?;
    crate::transfers::none_running(s)
}

/// [`export_enabled`] on a connection that may write.
fn import_enabled(s: &Session) -> Result<(), String> {
    writable(s)?;
    crate::transfers::none_running(s)
}

// ---- commands -----------------------------------------------------------------------------------

/// `{schema, table}` items of `key`, each checked.
fn tables_param(params: &Json, key: &str) -> Result<Option<Vec<TableRef>>, EngineError> {
    let Some(items) = p::opt_array(params, key)? else { return Ok(None) };
    let tables = items
        .iter()
        .map(|item| Ok(TableRef { schema: p::str(item, "schema")?.to_owned(), name: p::str(item, "table")?.to_owned() }))
        .collect::<Result<Vec<_>, EngineError>>()?;
    Ok(Some(tables))
}

/// The database a MySQL-family command acts on: the param, else the connection's.
fn database_of(s: &Session, id: ConnectionId, params: &Json) -> Result<Option<String>, EngineError> {
    if let Some(name) = p::opt_str(params, "database")? {
        return Ok(Some(name.to_owned()));
    }
    Ok(s.state.connection(Which::Id(id)).map(|c| c.config.database.clone()).filter(|d| !d.is_empty()))
}

fn export(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    let database = database_of(s, id, params)?;
    if dialog_param(params)? {
        let tables: Vec<Json> = s
            .state
            .connection(Which::Id(id))
            .map(|c| counted_tables(c, database.as_deref()).map(|t| json!({ "schema": t.table.schema, "table": t.table.name })).collect())
            .unwrap_or_default();
        let databases = s.state.connection(Which::Id(id)).and_then(server_databases);
        let tool = s.state.tools.iter().find(|(c, _)| *c == id).map(|(_, t)| t.clone());
        let needs_tool17 = needs_tool17(s, id, tool.as_ref());
        let data = json!({
            "connection": id,
            "database": database,
            "databases": databases,
            "tables": tables,
            "tool": tool,
            "suggested": suggested_name(database.as_deref()),
            "folder": load_folder(s.config_dir.as_deref(), Folder::Export),
            "nonTransactional": [],
            "needsTool17": needs_tool17,
        });
        return open_dialog(s, "exportDatabase", data);
    }
    // Whether or not the export opens a connection of dbee's, it is a transfer of this connection.
    crate::transfers::side::not_being_replaced(s, id)?;
    let what = p::opt_one_of(params, "what", &["both", "structure", "data"])?;
    let format = p::opt_one_of(params, "format", &["archive", "sql"])?;
    let tables = tables_param(params, "tables")?;
    let keep_owners = p::bool_or(params, "keepOwners", false)?;
    let force = p::bool_or(params, "force", false)?;
    let path = needed_path(s, params, "path")?;
    let c = s.state.connection(Which::Id(id)).ok_or_else(|| super::disabled(super::NOT_CONNECTED))?;
    let kind = c.config.kind;
    if kind != DbKind::Postgres && format == Some("archive") {
        return Err(bad("only a PostgreSQL database exports as an archive; this one exports as plain SQL (`format: \"sql\"`)"));
    }
    // The MySQL-family tools dump the tables of one database: a picked table names it as its
    // schema. Without one, none is guessed.
    if matches!(kind, DbKind::MySql | DbKind::MariaDb) {
        let Some(exported) = database.as_deref() else {
            return Err(bad("the connection has no default database: name the database to export (`database`)"));
        };
        if let Some(t) = tables.iter().flatten().find(|t| t.schema != exported) {
            return Err(bad(format!("{}.{} is not a table of {exported}, the database exported", t.schema, t.name)));
        }
    }
    // SQLite: the picked tables are the main database's, the one file the connection opened.
    if kind == DbKind::Sqlite
        && let Some(t) = tables.iter().flatten().find(|t| t.schema != "main")
    {
        return Err(bad(format!("{}.{} is not a table of this file's database, main", t.schema, t.name)));
    }
    // Postgres: the picked tables are the connection's database's, whose catalog lists them.
    if kind == DbKind::Postgres && tables.is_some() && database.as_deref().is_some_and(|d| d != c.config.database) {
        return Err(bad(format!("tables can be picked only in {}, the connection's database", c.config.database)));
    }
    let ask = tools::export_ask(s, id, kind == DbKind::Postgres && format == Some("sql"));
    // An isolated run: the tool's target is checked like `connection.open`'s, before any tool or
    // bridge starts (through SSH the SSH server counts; the bridge resolves the host itself; a
    // file is no target).
    crate::allowed::check(s.allowed_targets.as_deref(), &c.config)?;
    // What `database.findTools` found, until LOOK AGAIN runs it again: a refusal or a missing
    // tool is answered at once (the export's job searches only without it).
    if let Some((_, cached)) = s.state.tools.iter().find(|(c, _)| *c == id)
        && (cached.refusal.is_some() || cached.chosen.is_none())
    {
        return Err(tools::no_tool(cached.clone(), "export this database"));
    }
    // The destination, at once: a file there is asked about, a folder refused.
    if !force && std::fs::symlink_metadata(&path).is_ok() {
        return Err(part_failed(&path, dbee_driver::PartError::Exists(path.clone())));
    }
    if path.is_dir() {
        return Err(part_failed(&path, dbee_driver::PartError::NotAFile(path.clone())));
    }
    let password = c.credentials.password.clone().unwrap_or_default();
    let unfit = match kind {
        DbKind::Postgres => dbee_dump::secrets::pgpass_line(&password).is_err(),
        DbKind::MySql | DbKind::MariaDb => dbee_dump::secrets::my_cnf_text(&password).is_err(),
        DbKind::Sqlite => false,
    };
    if unfit {
        return Err(export::password_unfit());
    }
    // Armed, the fake runs from here on: after every real refusal (fakes-howto "What the fakes are").
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    if kind != DbKind::Sqlite && ask.is_none() {
        return Err(super::disabled(super::NOT_CONNECTED));
    }
    let own = database.as_deref().is_none_or(|d| d == c.config.database);
    let items = match (&tables, what) {
        (_, Some("structure")) => None,
        (Some(tables), _) => u64::try_from(tables.len()).ok(),
        // MySQL and MariaDB: the catalog lists every database's tables, so any database's count is known.
        (None, _) if own || kind != DbKind::Postgres => u64::try_from(counted_tables(c, database.as_deref()).count()).ok(),
        (None, _) => None,
    };
    let database = database.unwrap_or_else(|| c.config.database.clone());
    let server = export::server_version(c);
    let export = match kind {
        DbKind::Postgres => export::Export::Pg(export::pg_export(what, format, tables, keep_owners)),
        DbKind::MySql | DbKind::MariaDb => export::Export::My(export::my_export(what, tables)),
        DbKind::Sqlite => export::Export::Sqlite(tables.map(|t| t.into_iter().map(|t| t.name).collect())),
    };
    let plan = export::Plan {
        connection: id,
        database,
        config: c.config.clone(),
        password,
        tunnel: c.tunnel.clone(),
        server,
        browse_tls: export::has_tls(c.info.tls),
        ask,
        export,
        path,
        force,
        allowed_dirs: s.allowed_dirs.clone(),
        items,
    };
    export::start(s, plan)
}

/// The databases a MySQL-family export can name (the dialog's DATABASE choice): every database
/// of the server but its own system ones, as the catalog lists them; `None` on other engines,
/// whose export is of the connection's database.
fn server_databases(c: &crate::state::Connected) -> Option<Vec<String>> {
    matches!(c.config.kind, DbKind::MySql | DbKind::MariaDb)
        .then(|| c.catalog.schemas.iter().filter(|sc| !sc.system).map(|sc| sc.name.clone()).collect())
}

/// The tables an export of `database` counts, in the dialog, the progress and the result alike:
/// on Postgres the connection's database's (every schema but the system's), on MySQL and
/// MariaDB, whose catalog lists every database of the server as a schema, only `database`'s (the
/// connection's when `None`); on SQLite the file's.
fn counted_tables<'c>(c: &'c crate::state::Connected, database: Option<&str>) -> impl Iterator<Item = &'c dbee_core::TableInfo> {
    let mysql = matches!(c.config.kind, DbKind::MySql | DbKind::MariaDb);
    let database = database.unwrap_or(&c.config.database).to_owned();
    c.catalog.schemas.iter().filter(move |sc| !sc.system && (!mysql || sc.name == database)).flat_map(|sc| &sc.tables).filter(|t| is_table(t.kind))
}

/// A table as the export counts it, in the dialog, the progress and the result alike: one with
/// rows of its own, or a partitioned one (its partitions are not listed apart, so are not counted).
fn is_table(kind: dbee_core::RelKind) -> bool {
    matches!(kind, dbee_core::RelKind::Table | dbee_core::RelKind::PartitionedTable)
}

/// The file name the dialog proposes inside `folder`: `<database>-YYYY-MM-DD-HHMM.dump` (the
/// archive is the default format), the name encoded as the table exports' files are.
fn suggested_name(database: Option<&str>) -> String {
    use super::export::{file_name_part, not_a_device, stamp};
    let stem = database.filter(|d| !d.is_empty()).unwrap_or("database");
    format!("{}-{}.dump", not_a_device(file_name_part(stem)), stamp())
}

/// The dialog's `needsTool17`: the file will need a tool of 17 or newer to read it. Known only
/// from the tool `database.findTools` chose (an older server may get a newer tool); before that,
/// `true` only when the server is 17 or newer (its export never runs an older tool), else `None`:
/// the tool state's `formats[].restoreNeeds` says it once the search ran.
fn needs_tool17(s: &Session, id: ConnectionId, tool: Option<&ToolState>) -> Option<bool> {
    let from_tool = tool.and_then(|t| t.chosen.as_ref()).and_then(|c| dbee_dump::tools::Version::parse(&c.version)).map(|v| v.major >= 17);
    let from_server =
        || s.state.connection(Which::Id(id)).is_some_and(|c| c.config.kind == DbKind::Postgres && export::pg_version(c.info.version_num).major >= 17);
    from_tool.or_else(|| from_server().then_some(true))
}

/// `running`, the executor's run, to its end. A stop marks the gate cancelled and, while the run's
/// statements before `COMMIT` run, asks the server to cancel the one in flight; `running` then ends
/// as that leaves it.
async fn ran_until_ended<T>(running: impl Future<Output = T>, stop: &Stop, gate: &ApplyGate, conn: &dyn Connection) -> T {
    let mut running = std::pin::pin!(running);
    tokio::select! {
        biased;
        ran = &mut running => ran,
        () = stop.stopped() => {
            if gate.cancel() && conn.canceller().cancel().await.is_err() {
                log::info!("a cancel request was not delivered");
            }
            running.await
        }
    }
}

/// A database import's transfer for [`crate::transfers::start`] from the dump at `path` (`size`
/// bytes, when known) into `database`, with the stop and the progress its job is handed.
fn import_started(connection: ConnectionId, database: Option<String>, path: PathBuf, size: Option<u64>) -> (Started, Arc<Stop>, Arc<Progress>) {
    let progress = Arc::new(Progress::new(None, size, None));
    let stop = Arc::new(Stop::default());
    let t = Started {
        kind: TransferKind::DatabaseImport,
        connection,
        from: TransferFrom::Database(database),
        file: Some(path),
        stop: Arc::clone(&stop),
        progress: Arc::clone(&progress),
    };
    (t, stop, progress)
}

fn import(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    let database = database_of(s, id, params)?;
    if dialog_param(params)? {
        let data = json!({
            "connection": id,
            "database": database,
            "folder": load_folder(s.config_dir.as_deref(), Folder::Import),
            "replaceRefused": replace_refused(s, id),
        });
        return open_dialog(s, "importDatabase", data);
    }
    let path = needed_path(s, params, "path")?;
    let into = p::opt_one_of(params, "into", &["new", "replace"])?.ok_or_else(|| bad("`into` is required (\"new\" or \"replace\")"))?;
    let name = p::opt_str(params, "name")?.map(str::to_owned);
    let file = transfer_path(s, params, "file")?;
    let tables = tables_param(params, "tables")?;
    let keep_owners = p::bool_or(params, "keepOwners", false)?;
    let confirmed = p::opt_str(params, "confirmed")?.map(str::to_owned);
    let kind = s.state.connection(Which::Id(id)).map(|c| c.config.kind);
    if tables.is_some() && kind != Some(DbKind::Postgres) {
        return Err(bad(
            "tables are picked only from a PostgreSQL archive (pg_dump's custom format) imported into a PostgreSQL connection: import the whole file without picking tables",
        ));
    }
    // Armed, the fake runs from here on: after every real refusal.
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    if kind == Some(DbKind::Postgres) && into == "new" {
        let name = name.ok_or_else(|| bad("`name` is required for a new database"))?;
        import::check_name(&name)?;
        // An archive is written as SQL by `pg_restore -f -`: searched for in the job, where the
        // file's format is known.
        let restore = tools::export_ask(s, id, false).map(|ask| import::Restore {
            ask,
            run_base: s.allowed_dirs.as_ref().and_then(|d| d.first().cloned()).unwrap_or_else(std::env::temp_dir),
        });
        return import::start(s, import::NewDatabase { connection: id, path, name, keep_owners, restore, tables });
    }
    if kind == Some(DbKind::Postgres) && into == "replace" {
        let schema = p::opt_str(params, "schema")?.map(str::to_owned);
        let confirmed = confirmed.filter(|t| !t.is_empty()).ok_or_else(replace::not_inspected)?;
        let restore = tools::export_ask(s, id, false).map(|ask| import::Restore {
            ask,
            run_base: s.allowed_dirs.as_ref().and_then(|d| d.first().cloned()).unwrap_or_else(std::env::temp_dir),
        });
        return replace::start(s, replace::Replace { connection: id, path, schema, confirmed, restore, tables });
    }
    if kind == Some(DbKind::Sqlite) && into == "replace" {
        if let Some(why) = replace_refused(s, id) {
            let message = why.message.clone();
            return Err(DatabaseError::ReplaceRefused { objects: Vec::new(), what_to_do: why }.into_error(message));
        }
        let confirmed = confirmed.filter(|t| !t.is_empty()).ok_or_else(sqlite_replace::not_inspected)?;
        return sqlite_replace::start(s, sqlite_replace::Replace { connection: id, path, confirmed: Some(confirmed) });
    }
    if kind == Some(DbKind::Sqlite) && into == "new" {
        let file = file.ok_or_else(|| bad("`file` is required for a new SQLite database file (an absolute path)"))?;
        return sqlite_import::start(s, sqlite_import::NewFile { connection: id, path, file });
    }
    if let Some(kind @ (DbKind::MySql | DbKind::MariaDb)) = kind
        && into == "new"
    {
        let name = name.ok_or_else(|| bad("`name` is required for a new database"))?;
        my_import::check_name(&name)?;
        return my_import::start(s, my_import::NewDatabase { connection: id, path, name, kind });
    }
    Err(comes_later())
}

/// Why REPLACE cannot start on connection `id` as things stand, `None` when it can: the import
/// dialog's `replaceRefused`, so it says so before IMPORT. A replace interrupted earlier must be
/// undone first; a replace ends the connection's transaction and reloads its tables, so an open
/// transaction and changes staged in a table tab would be lost.
fn replace_refused(s: &Session, id: ConnectionId) -> Option<Words> {
    if let Some(l) = s.state.leftovers.iter().find(|l| l.connection == id) {
        let message = format!("An earlier replace of {} was interrupted. Undo it before replacing again.", l.target);
        return Some(Words::new("interruptedReplace", message));
    }
    let c = s.state.connection(Which::Id(id))?;
    if c.transaction().is_some() {
        return Some(Words::new("openTransaction", "A transaction is open on this connection. Commit or roll it back before replacing."));
    }
    let tabs = s.state.tabs.iter().filter(|t| t.connection() == Some(id) && matches!(t, crate::state::Tab::Table(t) if t.has_staged_edits())).count();
    if tabs > 0 {
        let which = if tabs == 1 { "A table tab has".to_owned() } else { format!("{tabs} table tabs have") };
        return Some(Words::new("stagedEdits", format!("{which} changes not applied. Apply or discard them before replacing.")));
    }
    None
}

fn inspect_file(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    inspect::inspect_file(s, params)
}

/// Searches for the connection's export tool in a job (a search may take minutes: 32 candidates,
/// 5 s each), and keeps the state for the connection: the export dialog shows it, and
/// `database.export` answers its refusal or missing tool at once, until this runs again (LOOK
/// AGAIN). SQLite needs no tool: `null`, at once.
fn find_tools(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    let Some(ask) = tools::export_ask(s, id, false) else { return Ok(Outcome::Done(Json::Null)) };
    let job = s.spawn_job("database.findTools", async move {
        let looked = tokio::task::spawn_blocking(move || tools::look(&dbee_dump::tools::search(&ask.env, ask.family), &ask)).await;
        let apply: crate::Apply = Box::new(move |s: &mut Session| {
            let internal = |msg: String| EngineError::Internal { id: "database.findTools".into(), msg };
            let state = looked.map_err(|e| internal(e.to_string()))?.state;
            let result = serde_json::to_value(&state).map_err(|e| internal(e.to_string()))?;
            s.state.tools.retain(|(c, _)| *c != id);
            // A tool that did not answer in time may on a less busy moment: not kept, so the
            // next export or LOOK AGAIN asks it again.
            let unanswered = state.found.iter().any(|f| f.why.as_ref().is_some_and(|w| w.code == "notAnswered"));
            if s.state.connection(Which::Id(id)).is_some() && !unanswered {
                s.state.tools.push((id, state));
            }
            Ok(result)
        });
        apply
    });
    Ok(Outcome::Started(job))
}

/// `{connection?, family, path}`: CHOOSE TOOL…. `path` is a folder holding the family's tool
/// (Postgres: `pg_dump` and `pg_restore`), or `null` to forget the pick. The folder alone is
/// searched (a job: running a tool for its version takes up to 5 s), against what the
/// connection's export needs; a tool there that fits is kept as the pick for the family and the
/// answer is that folder's tool state. One that cannot be used is refused (`toolRefused`,
/// `why.code` `pickUnfit`) in words the dialog shows, and nothing is kept. Either way the
/// connections' cached tool states go, so the next export searches again.
fn set_tool(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let family = p::str(params, "family")?;
    let family = ToolFamily::parse(family).ok_or_else(|| bad("`family` must be one of postgres, mysql, mariadb"))?;
    if params.get("path").is_none() {
        return Err(bad("`path` is required (an absolute path, or null to forget the pick)"));
    }
    let folder = p::opt_path(params, "path")?;
    if let Some(path) = &folder
        && let Some(allowed) = s.allowed_dirs.as_deref()
    {
        // An isolated run: the run's folders or `DBEE_TOOLS_PATH`'s.
        let folders: Vec<_> = allowed.iter().chain(&s.tool_dirs).cloned().collect();
        crate::allowed_file(&folders, path).map_err(|e| EngineError::Db { code: "config", message: e.to_string(), data: json!({ "path": path }) })?;
    }
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    let id = needed_connection(s, params)?;
    let mut ask = tools::export_ask(s, id, false).ok_or_else(|| bad("this connection needs no tool"))?;
    if ask.family != family {
        return Err(bad(format!("the connection's tools are {}'s, not {}'s", ask.family.as_str(), family.as_str())));
    }
    let config_dir = s.config_dir.clone();
    let pick = folder.as_ref().map(|f| f.join(tools::pick_name(family)));
    if let Some(pick) = &pick {
        ask.env = tools::only_the_pick(&ask.env, family, pick);
    } else {
        // Forgotten: the search order without a pick.
        ask.env.picks.clear();
    }
    let job = s.spawn_job("database.setTool", async move {
        let looked = tokio::task::spawn_blocking(move || {
            let looked = tools::look(&dbee_dump::tools::search(&ask.env, ask.family), &ask);
            (looked, ask)
        })
        .await;
        let apply: crate::Apply = Box::new(move |s: &mut Session| {
            let internal = |msg: String| EngineError::Internal { id: "database.setTool".into(), msg };
            let (looked, ask) = looked.map_err(|e| internal(e.to_string()))?;
            if let (Some(pick), Some(folder)) = (&pick, &folder) {
                if let Some(why) = tools::pick_unfit(&looked.state, folder, &ask) {
                    return Err(DatabaseError::ToolRefused(why.clone()).into_error(why.why.message));
                }
                dbee_config::settings::save_tool_pick(config_dir.as_deref(), family, Some(pick)).map_err(|e| internal(e.to_string()))?;
            } else {
                dbee_config::settings::save_tool_pick(config_dir.as_deref(), family, None).map_err(|e| internal(e.to_string()))?;
            }
            s.state.tools.clear();
            serde_json::to_value(&looked.state).map_err(|e| internal(e.to_string()))
        });
        apply
    });
    Ok(Outcome::Started(job))
}

fn undo_interrupted(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    needed_connection(s, params)?;
    p::str(params, "journal")?;
    Err(comes_later())
}

/// `{connection?, database, force?, accept?, confirm?}`: the named open connection's (else the active
/// one's) config with only `database` changed (on SQLite: `file`, `database` being the other
/// file's absolute path), opened
/// unsaved under a new id with the credentials the closing connection holds in memory, then the
/// secret store's for the saved connection (whose rule does not compare the database). Asks
/// `connection.close`'s one question first (`needsConfirm` `closeLoses`), unless `force`,
/// `accept` names every loss pending, or `confirm` is the question's token and the losses pending
/// are still the ones it listed.
fn open_database(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    let database = p::str(params, "database")?;
    if database.is_empty() {
        return Err(bad("`database` must name a database"));
    }
    let force = p::bool_or(params, "force", false)?;
    let accept = super::connection::accepted(params)?;
    let confirm = p::opt_str(params, "confirm")?;
    // A SQLite connection is one file: OPEN names another file, as an import into a new file made
    // it, by its absolute path.
    let file = if s.state.connection(Which::Id(id)).is_some_and(|c| c.config.kind == DbKind::Sqlite) {
        let path = transfer_path(s, params, "database")?.ok_or_else(|| bad("`database` must name a database file"))?;
        if !path.is_file() {
            return Err(bad(format!("`database` names no database file: {}", path.display())));
        }
        Some(path)
    } else {
        None
    };
    if !force {
        // Closing the connection rolls back a transaction on it: accepting it is enough, and the
        // question says so.
        super::connection::close_questions(s, id, &format!("Open {database}?"), &accept, confirm, false).map_err(|e| rolls_back(e, database))?;
    }
    let c = s.state.connection(Which::Id(id)).ok_or_else(|| bad("no open connection"))?;
    let config = match file {
        Some(file) => dbee_config::ConnectionConfig { file: Some(file), ..c.config.clone() },
        None => dbee_config::ConnectionConfig { database: database.to_owned(), ..c.config.clone() },
    };
    let credentials = c.credentials.clone();
    // Accepted transfers are stopped and waited for once the other database is open, as an
    // accepted close waits for them; `force` stops them as it closes, without waiting.
    let stopping = if force {
        Vec::new()
    } else {
        s.state.transfers.iter().filter(|t| t.connection == id).map(|t| (std::sync::Arc::clone(&t.stop), s.jobs.sent(t.job))).collect()
    };
    super::connection::reopen_unsaved(s, id, config, credentials, stopping)
}

/// `connection.close`'s question for an OPEN: after the sentence on an open transaction, that
/// opening `database` rolls it back (OPEN offers no commit).
fn rolls_back(e: EngineError, database: &str) -> EngineError {
    let EngineError::Needs { need: crate::Need::CloseLoses { connection, losses }, message } = e else { return e };
    let why = losses.iter().find_map(|l| match l {
        super::connection::Loss::OpenTransaction { why, .. } => Some(why.clone()),
        _ => None,
    });
    let message = match why {
        Some(why) => message.replacen(&why, &format!("{why} Opening {database} rolls it back."), 1),
        None => message,
    };
    EngineError::Needs { need: crate::Need::CloseLoses { connection, losses }, message }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use dbee_config::{ConnectionConfig, MemoryStore};
    use serde_json::json;

    use crate::{Json, Session, SessionOptions, Which};
    use dbee_config::settings::ToolFamily;

    const T: Duration = Duration::from_secs(30);

    /// A folder of its own under `target/`, with a Postgres set of stubs that leave a mark when
    /// run for anything.
    fn stub_set() -> (PathBuf, PathBuf) {
        stub_set_of("18.1", "")
    }

    /// [`stub_set`] of `version`, each stub running `before` first (`sleep 2`).
    fn stub_set_of(version: &str, before: &str) -> (PathBuf, PathBuf) {
        let dir = dbee_testkit::repo_root().join("target").join("testkit").join("database").join(dbee_testkit::unique("stubs"));
        std::fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("ran");
        for tool in ["pg_dump", "pg_restore"] {
            let path = dir.join(tool);
            let text = format!("#!/bin/sh\necho \"$@\" >> '{}'\n{before}\necho '{tool} (PostgreSQL) {version}'\n", mark.display());
            // Written to a new name and renamed: no thread holds the final name open for writing
            // while another test starts a tool (ETXTBSY).
            let part = dir.join(format!("{tool}.part"));
            std::fs::write(&part, text).unwrap();
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&part, &path).unwrap();
        }
        (dir, mark)
    }

    /// An isolated session connected to pg14 directly, its tools the stubs, its files in their
    /// folder.
    fn isolated_on_pg14(dir: &std::path::Path) -> Option<Session> {
        let db = dbee_testkit::testdb()?;
        let server = db.server("pg14")?;
        let mut s = Session::new(SessionOptions {
            secrets: Some(Arc::new(MemoryStore::default())),
            allowed_targets: Some(vec![("127.0.0.1".into(), server.port)]),
            allowed_dirs: Some(vec![dir.to_path_buf()]),
            drivers: dbee_drivers::all(),
            ..SessionOptions::default()
        })
        .unwrap();
        s.set_tool_dirs(vec![dir.to_path_buf()]);
        let config = ConnectionConfig {
            host: "127.0.0.1".into(),
            port: server.port,
            user: "postgres".into(),
            database: "dbee".into(),
            ..ConnectionConfig::default()
        };
        s.run_blocking("connection.open", json!({ "config": config, "password": db.password }), T).unwrap();
        Some(s)
    }

    /// An isolated run refuses a tool's target outside its list before any tool starts:
    /// not even the search runs a candidate for its version.
    #[test]
    fn isolated_run_refuses_a_target_outside_allowed() {
        dbee_testkit::require_testdb!();
        let (dir, mark) = stub_set();
        let mut s = isolated_on_pg14(&dir).unwrap();
        // The list no longer holds the connection's target (as `allowed.rs`'s reconnect test does).
        s.allowed_targets = Some(vec![("127.0.0.1".into(), 1)]);
        let e = s.execute("database.export", json!({ "path": dir.join("d.dump") })).unwrap_err();
        assert_eq!(e.code(), "config", "{e}");
        assert!(e.to_string().contains("this isolated run may only connect to the test servers"), "{e}");
        assert!(!s.busy(), "refused before any job started");
        assert!(!mark.exists(), "no tool was started, not even for its version");
        assert!(!dir.join("d.dump").exists());
    }

    /// A password the password file cannot carry is `toolRefused` `passwordUnfit`, at once.
    #[test]
    fn a_password_with_a_line_break_is_refused() {
        dbee_testkit::require_testdb!();
        let (dir, mark) = stub_set();
        let mut s = isolated_on_pg14(&dir).unwrap();
        for unfit in ["a\nb", "a\rb", "a\0b", &"x".repeat(dbee_dump::secrets::PASSWORD_MAX + 1)] {
            s.state.connection_mut(Which::Active).unwrap().credentials.password = Some(unfit.to_owned());
            let e = s.execute("database.export", json!({ "path": dir.join("d.dump") })).unwrap_err();
            assert_eq!(e.code(), "toolRefused", "{e}");
            let d = e.data();
            assert_eq!((&d["code"], &d["why"]["code"], &d["whatToDo"]["code"]), (&Json::Null, &json!("passwordUnfit"), &json!("changePassword")));
            assert!(!e.to_string().contains(unfit));
            assert!(!s.busy());
        }
        assert!(!mark.exists());
    }

    // ---- database.setTool ------------------------------------------------------------------------

    /// A Postgres set of `version` in `dir`.
    fn set_in(dir: &std::path::Path, version: &str) {
        std::fs::create_dir_all(dir).unwrap();
        for tool in ["pg_dump", "pg_restore"] {
            let part = dir.join(format!("{tool}.part"));
            std::fs::write(&part, format!("#!/bin/sh\necho '{tool} (PostgreSQL) {version}'\n")).unwrap();
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&part, dir.join(tool)).unwrap();
        }
    }

    fn set_tool(s: &mut Session, path: serde_json::Value) -> Result<serde_json::Value, crate::EngineError> {
        s.run_blocking("database.setTool", json!({ "family": "postgres", "path": path }), T)
    }

    /// A folder whose tool is too old for the server is refused in words, and nothing is kept; one
    /// that fits becomes the pick, wins the search over the other tools, and drops the cached
    /// states; `null` forgets it.
    #[test]
    fn set_tool_checks_version_keeps_the_pick_and_null_clears() {
        dbee_testkit::require_testdb!();
        let (dir, _) = stub_set_of("18.1", "");
        let mut s = isolated_on_pg14(&dir).unwrap();
        let config = dir.join("config");
        std::fs::create_dir_all(&config).unwrap();
        s.config_dir = Some(config.clone());
        let (old, new) = (dir.join("old"), dir.join("new"));
        set_in(&old, "13.9");
        set_in(&new, "14.25");
        // The search without a pick takes the 18.1 set; it is cached.
        assert_eq!(find_tools(&mut s)["chosen"]["path"], json!(dir.join("pg_dump")));
        assert_ne!(s.inspect()["tools"], json!([]));

        let e = set_tool(&mut s, json!(old)).unwrap_err();
        assert_eq!((e.code(), e.data()["why"]["code"].clone()), ("toolRefused", json!("pickUnfit")), "{e}");
        assert_eq!(e.to_string(), format!("{} is 13.9, older than 14.", old.join("pg_dump").display()));
        assert_eq!(dbee_config::settings::load_tool_pick(Some(&config), ToolFamily::Postgres), None, "nothing kept");
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        let e = set_tool(&mut s, json!(dir.join("empty"))).unwrap_err();
        assert!(e.to_string().ends_with("has no pg_dump that dbee can run."), "{e}");

        let state = set_tool(&mut s, json!(new)).unwrap_or_else(|e| panic!("{e} {}", e.data()));
        assert_eq!((&state["chosen"]["path"], &state["chosen"]["picked"]), (&json!(new.join("pg_dump")), &json!(true)), "{state}");
        assert_eq!(dbee_config::settings::load_tool_pick(Some(&config), ToolFamily::Postgres), Some(new.join("pg_dump")));
        assert_eq!(s.inspect()["tools"], json!([]), "the cached state is dropped");
        // The pick wins over the newer set the search order has.
        assert_eq!(find_tools(&mut s)["chosen"]["path"], json!(new.join("pg_dump")));

        set_tool(&mut s, Json::Null).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(dbee_config::settings::load_tool_pick(Some(&config), ToolFamily::Postgres), None);
        assert_eq!(find_tools(&mut s)["chosen"]["path"], json!(dir.join("pg_dump")));
    }

    // ---- database.findTools ---------------------------------------------------------------------

    /// `database.findTools` on the active connection, waited for.
    fn find_tools(s: &mut Session) -> serde_json::Value {
        s.run_blocking("database.findTools", json!({}), T).unwrap_or_else(|e| panic!("{e} {}", e.data()))
    }

    /// The export dialog's `tool`.
    fn dialog_tool(s: &mut Session) -> serde_json::Value {
        s.execute("database.export", json!({ "dialog": true })).unwrap();
        let requests = std::mem::take(&mut s.ui_requests);
        match requests.into_iter().rev().find(|r| matches!(r, crate::UiRequest::Dialog { name: "exportDatabase", .. })) {
            Some(crate::UiRequest::Dialog { data, .. }) => data["tool"].clone(),
            other => panic!("{other:?}"),
        }
    }

    /// The search can take minutes (32 candidates, 5 s each): the command answers with a job at
    /// once, and the state comes as the job's result.
    #[test]
    fn find_tools_runs_as_a_job() {
        dbee_testkit::require_testdb!();
        let (dir, _) = stub_set_of("14.25", "sleep 2");
        let mut s = isolated_on_pg14(&dir).unwrap();
        let asked = std::time::Instant::now();
        let job = match s.execute("database.findTools", json!({})) {
            Ok(crate::Outcome::Started(job)) => job,
            other => panic!("not a job: {other:?}"),
        };
        assert!(asked.elapsed() < Duration::from_secs(1), "answered on its own turn: {:?}", asked.elapsed());
        assert_eq!(s.inspect()["tools"], json!([]), "nothing cached before the search ends");
        let state = s.wait(job, T).unwrap();
        assert_eq!((&state["chosen"]["version"], &state["chosen"]["path"]), (&json!("14.25"), &json!(dir.join("pg_dump"))));
    }

    /// Only a set older than the server: no tool chosen, the set listed with why in words, and
    /// what to install on this machine; an export then answers `toolMissing` with that state.
    #[test]
    fn find_tools_missing_gives_tool_missing() {
        dbee_testkit::require_testdb!();
        let (dir, _) = stub_set_of("13.9", "");
        let mut s = isolated_on_pg14(&dir).unwrap();
        let state = find_tools(&mut s);
        let mut keys: Vec<&String> = state.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["chosen", "family", "formats", "found", "install", "needs", "refusal", "sandboxed", "tlsNote"]);
        assert_eq!((&state["family"], &state["needs"]), (&json!("postgres"), &json!({ "tool": "pg_dump", "atLeast": "14" })));
        assert_eq!((&state["chosen"], &state["refusal"], &state["sandboxed"]), (&Json::Null, &Json::Null, &json!(false)));
        assert_eq!(
            state["found"],
            json!([{ "tool": "pg_dump", "version": "13.9", "path": dir.join("pg_dump"), "fits": false, "why": { "code": "tooOld", "message": "older than 14" } }])
        );
        // The hint is this machine's, as the table gives it.
        let release = std::fs::read_to_string("/etc/os-release").ok().and_then(|t| dbee_dump::tools::OsRelease::parse(&t));
        let hint = dbee_dump::tools::install_hint(
            dbee_dump::tools::Os::current(),
            release.as_ref(),
            ToolFamily::Postgres,
            dbee_dump::tools::Version { major: 14, minor: 0, patch: 0 },
            false,
        );
        assert_eq!(state["install"], serde_json::to_value(super::tools::install(hint)).unwrap(), "{state}");
        assert!(!state["install"]["line"].as_str().unwrap().is_empty());
        let e = s.execute("database.export", json!({ "path": dir.join("d.dump") })).unwrap_err();
        assert_eq!((e.code(), e.data()), ("toolMissing", state));
    }

    /// `verify-full` without a CA file and only a libpq older than 16: the tool is chosen, and the
    /// refusal comes with it; an export answers it as `toolRefused` at once. A set of 16 or newer
    /// beside it is taken instead, and nothing is refused.
    #[test]
    fn find_tools_reports_refusal_and_export_answers_tool_refused() {
        dbee_testkit::require_testdb!();
        let (dir, mark) = stub_set_of("14.25", "");
        let mut s = isolated_on_pg14(&dir).unwrap();
        {
            let c = s.state.connection_mut(Which::Active).unwrap();
            c.config.ssl_mode = dbee_config::SslMode::VerifyFull;
            c.config.ca_file = None;
        }
        let state = find_tools(&mut s);
        assert_eq!(state["chosen"]["version"], "14.25");
        let refusal = &state["refusal"];
        assert_eq!(
            (&refusal["code"], &refusal["why"]["code"], &refusal["whatToDo"]["code"]),
            (&Json::Null, &json!("verifyFullWithoutCa"), &json!("setCaFile")),
            "{state}"
        );
        assert!(refusal["why"]["message"].as_str().unwrap().contains("16"), "{refusal}");
        assert_eq!(state["install"], Json::Null);
        std::fs::remove_file(&mark).unwrap();
        let e = s.execute("database.export", json!({ "path": dir.join("d.dump") })).unwrap_err();
        assert_eq!((e.code(), &e.data()), ("toolRefused", refusal), "{e}");
        assert!(!s.busy() && !mark.exists(), "answered before any job or tool");

        let (newer, _) = stub_set_of("16.4", "");
        s.set_tool_dirs(vec![dir.clone(), newer.clone()]);
        if let Some(allowed) = s.allowed_dirs.as_mut() {
            allowed.push(newer.clone());
        }
        let state = find_tools(&mut s);
        assert_eq!((&state["chosen"]["path"], &state["refusal"]), (&json!(newer.join("pg_dump")), &Json::Null), "{state}");
    }

    /// In a Flatpak build nothing is searched or run: the state says so, with the sandbox's
    /// refusal, and an export answers it. Run in a child process of this test binary with
    /// `FLATPAK_ID` set, since the variable is read from the process's environment.
    #[test]
    fn find_tools_sandboxed_in_flatpak() {
        dbee_testkit::require_testdb!();
        if std::env::var_os("FLATPAK_ID").is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cmd::database::tests::find_tools_sandboxed_in_flatpak", "--nocapture", "--test-threads=1"])
                .env("FLATPAK_ID", "dev.rosin.dbee")
                .output()
                .unwrap();
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && text.contains("1 passed"), "{text}");
            return;
        }
        let (dir, mark) = stub_set_of("18.1", "");
        let mut s = isolated_on_pg14(&dir).unwrap();
        let state = find_tools(&mut s);
        assert_eq!(
            (&state["sandboxed"], &state["found"], &state["chosen"], &state["install"]),
            (&json!(true), &json!([]), &Json::Null, &Json::Null),
            "{state}"
        );
        let refusal = &state["refusal"];
        assert_eq!(
            (&refusal["code"], &refusal["why"]["code"], &refusal["whatToDo"]["code"]),
            (&Json::Null, &json!("sandboxed"), &json!("useAnotherBuild"))
        );
        assert!(refusal["whatToDo"]["message"].as_str().unwrap().contains(".deb, .rpm or AppImage"), "{refusal}");
        assert!(!mark.exists(), "nothing was run");
        let e = s.execute("database.export", json!({ "path": dir.join("d.dump") })).unwrap_err();
        assert_eq!((e.code(), &e.data()), ("toolRefused", refusal));
        assert!(!mark.exists());
    }

    /// The state is kept per connection and the dialog shows it; a tool installed later is not
    /// seen (the export still answers from what was found) until LOOK AGAIN runs the search again.
    #[test]
    fn find_tools_is_cached_until_look_again() {
        dbee_testkit::require_testdb!();
        let (old, _) = stub_set_of("13.9", "");
        let mut s = isolated_on_pg14(&old).unwrap();
        let missing = find_tools(&mut s);
        let id = s.state.connection(Which::Active).unwrap().id;
        assert_eq!(s.inspect()["tools"], json!([{ "connection": id, "tools": missing }]));
        assert_eq!(dialog_tool(&mut s), missing);

        let (fits, mark) = stub_set_of("14.25", "");
        s.set_tool_dirs(vec![old.clone(), fits.clone()]);
        let e = s.execute("database.export", json!({ "path": old.join("d.dump") })).unwrap_err();
        assert_eq!((e.code(), e.data()), ("toolMissing", missing.clone()), "from the cache");
        assert!(!mark.exists(), "the new set was not looked at");
        assert_eq!(dialog_tool(&mut s), missing);

        let found = find_tools(&mut s);
        assert_eq!(found["chosen"]["version"], "14.25");
        assert_eq!(s.inspect()["tools"], json!([{ "connection": id, "tools": found }]), "replaced, not added");
        assert_eq!(dialog_tool(&mut s), found);
        // Closing the connection drops it.
        s.run_blocking("connection.close", json!({ "force": true }), T).unwrap();
        assert_eq!(s.inspect()["tools"], json!([]));
    }

    /// A tool that does not answer `--version` within the probe's limit is listed `notAnswered`,
    /// and the state is not kept: the next export or LOOK AGAIN asks it again.
    #[test]
    fn a_probe_past_its_limit_is_not_cached() {
        dbee_testkit::require_testdb!();
        let (slow, _) = stub_set_of("14.25", "sleep 8");
        let mut s = isolated_on_pg14(&slow).unwrap();
        let state = find_tools(&mut s);
        assert_eq!((&state["chosen"], &state["found"][0]["why"]["code"]), (&json!(null), &json!("notAnswered")), "{state}");
        assert_eq!(s.inspect()["tools"], json!([]));
    }

    /// Without a cached state the export searches in its job, so a missing tool comes late, as
    /// the job's error; once `database.findTools` has cached it, the export answers at once.
    #[test]
    fn export_answers_tool_missing_at_once_from_the_cache() {
        dbee_testkit::require_testdb!();
        let (dir, _) = stub_set_of("13.9", "");
        let mut s = isolated_on_pg14(&dir).unwrap();
        let path = dir.join("d.dump");
        let job = match s.execute("database.export", json!({ "path": path })) {
            Ok(crate::Outcome::Started(job)) => job,
            other => panic!("no cache: the job searches: {other:?}"),
        };
        let late = s.wait(job, T).unwrap_err();
        assert_eq!(late.code(), "toolMissing");
        let state = find_tools(&mut s);
        assert_eq!(late.data(), state, "the job's state and findTools' are the same");
        let e = s.execute("database.export", json!({ "path": path })).unwrap_err();
        assert_eq!((e.code(), e.data()), ("toolMissing", state));
        assert!(!s.busy());
        assert!(!path.exists());
    }

    /// Through SSH, a target the SSH server refuses: the export says the forward's reason as
    /// `forwardRefused`, not the tool's "connection closed": on Postgres (the loopback forward) and
    /// on MySQL (the TLS bridge's channel).
    #[test]
    fn a_forward_the_ssh_server_refuses_says_why() {
        let db = dbee_testkit::require_testdb!();
        let machine = dbee_dump::tools::ToolEnv::of_this_machine(Vec::new(), Vec::new());
        for (name, family, major, user, database, kind) in [
            ("pgnew", ToolFamily::Postgres, 18, "postgres", "dbee", dbee_config::DbKind::Postgres),
            ("mysql80", ToolFamily::Mysql, 26, "root", "shop", dbee_config::DbKind::MySql),
        ] {
            let set = dbee_dump::tools::search(&machine, family);
            let tool = dbee_testkit::require_tool!(dbee_dump::tools::found_major(&set, family, major), format!("{family:?} {major}"));
            let server = db.server(name).unwrap();
            let home = dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
            let mut s = Session::new(SessionOptions {
                secrets: Some(Arc::new(MemoryStore::default())),
                ssh: dbee_ssh::SshEnv { ssh_dir: Some(home.ssh_dir()), agent: dbee_ssh::AgentSource::None },
                drivers: dbee_drivers::all(),
                ..SessionOptions::default()
            })
            .unwrap();
            s.set_tool_dirs(vec![tool.folder.clone()]);
            let config = ConnectionConfig {
                kind,
                host: server.name.clone(),
                port: server.service_port,
                user: user.into(),
                database: database.into(),
                ssh: Some(dbee_config::SshConfig {
                    host: "127.0.0.1".into(),
                    port: db.sshd.port,
                    user: db.sshd.user.clone(),
                    auth: dbee_config::SshAuth::Key { path: None },
                    ..dbee_config::SshConfig::default()
                }),
                ..ConnectionConfig::default()
            };
            s.run_blocking("connection.open", json!({ "config": config, "password": db.password }), T).unwrap();
            // The sshd forwards only to the database ports: its own port 22 behind it is refused.
            s.state.connection_mut(Which::Active).unwrap().config.port = 22;
            let path = home.home.join("d.sql");
            let e = s.run_blocking("database.export", json!({ "path": path, "format": "sql" }), T).unwrap_err();
            assert_eq!(e.code(), "forwardRefused", "{name}: {e} {}", e.data());
            assert_eq!((&e.data()["host"], &e.data()["port"]), (&json!(server.name), &json!(22)), "{name}: {}", e.data());
            assert!(e.data()["message"].as_str().is_some_and(|m| !m.is_empty()), "{name}: {}", e.data());
            let message = e.to_string();
            assert!(message.contains(&format!("{}:22", server.name)) && message.contains("SSH"), "{name}: {message}");
            assert!(!path.exists());
        }
    }

    /// The TLS bridge resolves and connects to the host itself: an isolated run checks its
    /// allowed targets before the bridge or any tool starts.
    #[test]
    fn isolated_run_refuses_a_target_before_the_bridge() {
        let db = dbee_testkit::require_testdb!();
        let server = db.server("mysql80").unwrap();
        let dir = dbee_testkit::repo_root().join("target").join("testkit").join("database").join(dbee_testkit::unique("mystubs"));
        std::fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("ran");
        let stub = dir.join("mysqldump");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\necho 'mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)'\n",
                mark.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = Session::new(SessionOptions {
            secrets: Some(Arc::new(MemoryStore::default())),
            allowed_targets: Some(vec![("127.0.0.1".into(), server.port)]),
            allowed_dirs: Some(vec![dir.clone()]),
            drivers: dbee_drivers::all(),
            ..SessionOptions::default()
        })
        .unwrap();
        s.set_tool_dirs(vec![dir.clone()]);
        let config = ConnectionConfig {
            kind: dbee_config::DbKind::MySql,
            host: "127.0.0.1".into(),
            port: server.port,
            user: "root".into(),
            database: "shop".into(),
            ..ConnectionConfig::default()
        };
        s.run_blocking("connection.open", json!({ "config": config, "password": db.password }), T).unwrap();
        s.allowed_targets = Some(vec![("127.0.0.1".into(), 1)]);
        let e = s.execute("database.export", json!({ "path": dir.join("d.sql") })).unwrap_err();
        assert_eq!(e.code(), "config", "{e}");
        assert!(!s.busy(), "refused before any job started");
        assert!(!mark.exists(), "no tool was started, not even for its version");
        assert!(!dir.join("d.sql").exists());
    }

    /// A replace interrupted earlier on the connection is named before any other reason.
    #[test]
    fn replace_refused_names_an_interrupted_replace() {
        let mut s = Session::new(SessionOptions::default()).unwrap();
        let id = crate::ConnectionId(7);
        assert_eq!(super::replace_refused(&s, id), None);
        s.state.leftovers.push(super::Leftover { connection: id, journal: "j1".into(), target: "shop".into() });
        let w = super::replace_refused(&s, id).unwrap();
        assert_eq!(w.code, "interruptedReplace");
        assert!(w.message.contains("shop") && w.message.contains("Undo it"), "{}", w.message);
        // Another connection's leftover is not this one's.
        assert_eq!(super::replace_refused(&s, crate::ConnectionId(8)), None);
    }

    /// The params `database.import` and `database.inspectFile` document name every key the
    /// commands read.
    #[test]
    fn import_and_inspect_document_every_param_they_read() {
        let params = |id: &str| super::SPECS.iter().find(|c| c.id == id).map(|c| c.params).unwrap_or_default();
        let import = params("database.import");
        for key in ["connection?", "path", "into:", "name?", "file?", "schema?", "tables?", "keepOwners?", "confirmed?", "dialog?"] {
            assert!(import.contains(key), "database.import: {key} in {import}");
        }
        let inspect = params("database.inspectFile");
        for key in ["path", "connection?", "schema?", "tables?"] {
            assert!(inspect.contains(key), "database.inspectFile: {key} in {inspect}");
        }
    }
}
