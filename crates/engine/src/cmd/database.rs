//! A whole database to a file and back, with the engine's own tools (SQLite: dbee's code), arch
//! §5: `database.export`, `database.import`, `database.inspectFile`, `database.findTools`,
//! `database.setTool`, `database.undoInterrupted`. Cancelled through `export.cancel` and
//! `import.cancel`. Also `connection.openDatabase` (OPEN after an import into a new database, arch
//! §3.2), which asks `connection.close`'s questions through
//! [`close_questions`](super::connection::close_questions).
//!
//! Lane B's file from M4.1 on. The skeleton registers every command with its `enabled` check and
//! its params, opens the two dialogs on `dialog: true`, and answers every other run `disabled`
//! ([`super::COMES_LATER`]). It also holds the hooks the shared files call, so later work stays
//! here: [`after_connect`] (after every successful connect) and [`replace_blocks`] (in the table
//! tabs' refusals).

mod export;
mod tools;

use dbee_config::DbKind;
use dbee_config::settings::{Folder, ToolFamily, load_folder};
use dbee_core::TableRef;
use serde::Serialize;
use serde_json::json;

use super::{
    CommandSpec, always, bad, comes_later, connected, connection_param, dialog_param, needed_connection, needed_path, needs_db, p, transfer_path,
    writable,
};
use crate::transfers::Words;
use crate::{ConnectionId, EngineError, Json, Outcome, Session, UiRequest, Which};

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
        params: "{connection?, path, into: \"new\" | \"replace\", name?, file?, database?, tables?: [{schema, table}], keepOwners?, dialog?}",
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
        params: "{path, connection?}",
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
        params: "{database, force?}",
        enabled: connected,
        run: open_database,
        journal: false,
        undoable: false,
    },
];

// ---- state types ------------------------------------------------------------------------------

/// What `database.findTools` found for a connection (arch §3.2), kept in `State::tools`.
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
    /// alone (arch §3.2): the dialog shows it and keeps its main button off, and a run called
    /// anyway answers it as `toolRefused`. `null` when none is known.
    pub refusal: Option<Refusal>,
}

/// A refusal known before a run (arch §3.2): `ToolState.refusal`, and `toolRefused`'s `data`.
/// What can land here (revision 3): Postgres `verify-full` without a CA file when no found set has
/// libpq 16 or newer (export), a sandboxed build (export, and a Postgres archive's import).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    /// A stable id for the case, for agents and tests (`verifyFullWithoutCa`, `sandboxed`).
    pub code: String,
    /// The first line, as the dialog shows it.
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

/// Arch §5.1's install hint, as the dialog shows it.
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

/// An interrupted MySQL-family replace found on a connection (arch §5.7): its journal is held by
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

// ---- errors (arch §3.4) ------------------------------------------------------------------------

/// The errors of the database commands (arch §3.4) with their `data`; [`DatabaseError::into_error`]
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
    /// executor, arch §5.5); nothing is committed.
    Server(StatementRejected),
    /// `dumpMismatch`: a file that cannot work on this connection (arch §5.8).
    #[serde(rename_all = "camelCase")]
    DumpMismatch {
        file_kind: DumpKind,
        /// The connection's database type id (`postgres`, `mysql`, …).
        connection_kind: String,
    },
    /// `dumpRefused`: the executor's allowlist or the replace plan refused something; nothing is
    /// committed (arch §5.5, §5.7.5).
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
    /// carried (arch §5.7.5), every one named.
    #[serde(rename_all = "camelCase")]
    ReplaceRefused { objects: Vec<Dependent>, what_to_do: Words },
    /// `foreignKeyFails`: the new data leaves rows of a carried foreign key referencing nothing.
    ForeignKeyFails(ForeignKeyFails),
    /// `replaceRunning`: another session's swap holds this target.
    ReplaceRunning { target: String },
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
                cut(Some(&mut r.statement), STATEMENT_MAX);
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

/// `server`'s `data` for a statement the server rejected during a database import (arch §5.5;
/// the designer's seam 1 and 2): where it is in the file, and the server's own words. `known` and
/// `object` are classified from the server's error code, with `toolFailed`'s vocabulary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatementRejected {
    /// The file's line the statement starts on (1-based).
    pub line: u64,
    /// The statement's first [`STATEMENT_MAX`] characters.
    pub statement: String,
    /// The server's error code (Postgres SQLSTATE `42704`, MySQL's number `1146`).
    pub server_code: String,
    /// The server's message.
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known: Option<Known>,
    /// What `known` is about: the role, the table waited for, the unknown setting. Never a cell
    /// value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
}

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
    pub known: Option<Known>,
    /// What `known` is about, from the same matcher: the role, the definer, the table waited for,
    /// the constraint, the unknown setting or collation. Never a cell value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    /// The file's and the server's versions, which the first line names (arch §5.8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub versions: Option<Versions>,
}

/// A `toolFailed` the matcher recognised (arch §3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Known {
    ConnectionLost,
    DiskFull,
    RoleMissing,
    DefinerMissing,
    LockTimeout,
    ArchiveTooNew,
    AuthPlugin,
    Deadlock,
    OlderTarget,
    /// The server refused the login's password (`object`: the user).
    PasswordWrong,
    /// The database to dump is not there (`object`: its name).
    DatabaseMissing,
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

/// `database.inspectFile`'s result (arch §3.2, §5.10).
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
    /// Whether it can go into this connection; when not, `why` and `whatToDo` say so (arch §3.2).
    pub fits: bool,
    pub why: Option<Words>,
    pub what_to_do: Option<Words>,
    /// The tool an import of it needs, as `database.findTools` gives it: only a Postgres archive
    /// needs one (`pg_restore`); `null` for every other file (revision 3).
    pub tool: Option<ToolState>,
    /// The file comes from a newer server than this one: tried, not refused (arch §5.8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub older_target: Option<Versions>,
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

/// `database.import`'s `replaced` (arch §3.2): what the replace replaced, and what it carried.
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

/// `tables` as the commands take them: `[{schema, table}]`.
fn table_items<S: serde::Serializer>(tables: &Option<Vec<TableRef>>, s: S) -> Result<S::Ok, S::Error> {
    match tables {
        Some(tables) => s.collect_seq(tables.iter().map(|t| json!({ "schema": t.schema, "table": t.name }))),
        None => s.serialize_none(),
    }
}

// ---- hooks the shared files call ---------------------------------------------------------------

/// Called once a connect or reconnect of connection `id` has succeeded, after it joined the state:
/// where leftovers are looked for (arch §5.7). Nothing yet (M4.36) but the fakes' leftover.
pub(crate) fn after_connect(_s: &mut Session, _id: ConnectionId) {
    #[cfg(feature = "fakes")]
    crate::transfers::fakes::after_connect(_s, _id);
}

/// Why table `table` of connection `id` refuses loads, counts, Apply and refresh now: a replace of
/// its database runs (`Connected::replacing`, flows-db §4.3). `None` until M4.36 brings it.
pub(crate) fn replace_blocks(_s: &Session, _id: ConnectionId, _table: &TableRef) -> Option<String> {
    None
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

fn open_dialog(s: &mut Session, name: &'static str, data: Json) -> Result<Outcome, EngineError> {
    s.ui_requests.push(UiRequest::Dialog { name, data });
    Ok(Outcome::Done(json!({ "dialog": name })))
}

fn export(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    let database = database_of(s, id, params)?;
    if dialog_param(params)? {
        let tables: Vec<Json> = s
            .state
            .connection(Which::Id(id))
            .map(|c| {
                c.catalog
                    .schemas
                    .iter()
                    .filter(|sc| !sc.system)
                    .flat_map(|sc| &sc.tables)
                    .map(|t| json!({ "schema": t.table.schema, "table": t.table.name }))
                    .collect()
            })
            .unwrap_or_default();
        let tool = s.state.tools.iter().find(|(c, _)| *c == id).map(|(_, t)| t.clone());
        let needs_tool17 = needs_tool17(s, id, tool.as_ref());
        let data = json!({
            "connection": id,
            "database": database,
            "tables": tables,
            "tool": tool,
            "suggested": Json::Null,
            "folder": load_folder(s.config_dir.as_deref(), Folder::Export),
            "nonTransactional": [],
            "needsTool17": needs_tool17,
        });
        return open_dialog(s, "exportDatabase", data);
    }
    let what = p::opt_one_of(params, "what", &["both", "structure", "data"])?;
    let format = p::opt_one_of(params, "format", &["archive", "sql"])?;
    let tables = tables_param(params, "tables")?;
    let keep_owners = p::bool_or(params, "keepOwners", false)?;
    let force = p::bool_or(params, "force", false)?;
    let path = needed_path(s, params, "path")?;
    let ask = tools::export_ask(s, id);
    let c = s.state.connection(Which::Id(id)).ok_or_else(|| super::disabled(super::NOT_CONNECTED))?;
    if c.config.kind != DbKind::Postgres {
        // MySQL, MariaDB and SQLite come with M4.29.
        return Err(comes_later());
    }
    // An isolated run: the tool's target is checked like `connection.open`'s, before any tool
    // starts (arch §3.6 Q11; through SSH the SSH server counts).
    crate::allowed::check_target(s.allowed_targets.as_deref(), &c.config)?;
    // What `database.findTools` found, until LOOK AGAIN runs it again: a refusal or a missing
    // tool is answered at once (the export's job searches only without it).
    if let Some((_, cached)) = s.state.tools.iter().find(|(c, _)| *c == id) {
        if let Some(r) = &cached.refusal {
            let message = r.why.message.clone();
            return Err(DatabaseError::ToolRefused(r.clone()).into_error(message));
        }
        if cached.chosen.is_none() {
            let message = tools::missing_message(&cached.needs);
            return Err(DatabaseError::ToolMissing(Box::new(cached.clone())).into_error(message));
        }
    }
    // The destination, at once: a file there is asked about, a folder refused.
    if !force && std::fs::symlink_metadata(&path).is_ok() {
        return Err(export::part_failed(&path, dbee_driver::PartError::Exists(path.clone())));
    }
    if path.is_dir() {
        return Err(export::part_failed(&path, dbee_driver::PartError::NotAFile(path.clone())));
    }
    let password = c.credentials.password.clone().unwrap_or_default();
    if dbee_dump::secrets::pgpass_line(&password).is_err() {
        return Err(export::password_unfit());
    }
    // Armed, the fake runs from here on: after every real refusal (fakes-howto "What the fakes are").
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    let ask = ask.ok_or_else(|| super::disabled(super::NOT_CONNECTED))?;
    let own = database.as_deref().is_none_or(|d| d == c.config.database);
    let items = match (&tables, what) {
        (_, Some("structure")) => None,
        (Some(tables), _) => u64::try_from(tables.len()).ok(),
        (None, _) if own => u64::try_from(
            c.catalog.schemas.iter().filter(|sc| !sc.system).flat_map(|sc| &sc.tables).filter(|t| t.kind == dbee_core::RelKind::Table).count(),
        )
        .ok(),
        (None, _) => None,
    };
    let plan = export::Plan {
        connection: id,
        database: database.unwrap_or_else(|| c.config.database.clone()),
        config: c.config.clone(),
        password,
        tunnel: c.tunnel.clone(),
        server: export::pg_version(c.info.version_num),
        browse_tls: export::has_tls(c.info.tls),
        ask,
        export: export::pg_export(what, format, tables, keep_owners),
        path,
        force,
        allowed_dirs: s.allowed_dirs.clone(),
        items,
    };
    export::start(s, plan)
}

/// The dialog's `needsTool17` (arch §5.1): the file will need a tool of 17 or newer to read it.
/// From the tool `database.findTools` chose when it ran; else from the server, whose own major
/// or a newer one an export runs.
fn needs_tool17(s: &Session, id: ConnectionId, tool: Option<&ToolState>) -> bool {
    let from_tool = tool.and_then(|t| t.chosen.as_ref()).and_then(|c| dbee_dump::tools::Version::parse(&c.version)).map(|v| v.major >= 17);
    let from_server =
        || s.state.connection(Which::Id(id)).is_some_and(|c| c.config.kind == DbKind::Postgres && export::pg_version(c.info.version_num).major >= 17);
    from_tool.unwrap_or_else(from_server)
}

fn import(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    let database = database_of(s, id, params)?;
    if dialog_param(params)? {
        let data = json!({ "connection": id, "database": database, "folder": load_folder(s.config_dir.as_deref(), Folder::Import) });
        return open_dialog(s, "importDatabase", data);
    }
    needed_path(s, params, "path")?;
    p::opt_one_of(params, "into", &["new", "replace"])?.ok_or_else(|| bad("`into` is required (\"new\" or \"replace\")"))?;
    p::opt_str(params, "name")?;
    transfer_path(s, params, "file")?;
    tables_param(params, "tables")?;
    p::bool_or(params, "keepOwners", false)?;
    Err(comes_later())
}

fn inspect_file(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    connection_param(s, params)?;
    needed_path(s, params, "path")?;
    Err(comes_later())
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
    let Some(ask) = tools::export_ask(s, id) else { return Ok(Outcome::Done(Json::Null)) };
    let job = s.spawn_job("database.findTools", async move {
        let looked = tokio::task::spawn_blocking(move || tools::look(&dbee_dump::tools::search(&ask.env, ask.family), &ask)).await;
        let apply: crate::Apply = Box::new(move |s: &mut Session| {
            let internal = |msg: String| EngineError::Internal { id: "database.findTools".into(), msg };
            let state = looked.map_err(|e| internal(e.to_string()))?.state;
            let result = serde_json::to_value(&state).map_err(|e| internal(e.to_string()))?;
            s.state.tools.retain(|(c, _)| *c != id);
            if s.state.connection(Which::Id(id)).is_some() {
                s.state.tools.push((id, state));
            }
            Ok(result)
        });
        apply
    });
    Ok(Outcome::Started(job))
}

fn set_tool(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let family = p::str(params, "family")?;
    ToolFamily::parse(family).ok_or_else(|| bad("`family` must be one of postgres, mysql, mariadb"))?;
    if params.get("path").is_none() {
        return Err(bad("`path` is required (an absolute path, or null to forget the pick)"));
    }
    if let Some(path) = p::opt_path(params, "path")?
        && let Some(allowed) = s.allowed_dirs.as_deref()
    {
        // An isolated run: the run's folders or `DBEE_TOOLS_PATH`'s (arch §3.2).
        let folders: Vec<_> = allowed.iter().chain(&s.tool_dirs).cloned().collect();
        crate::allowed_file(&folders, &path).map_err(|e| EngineError::Db {
            code: "config",
            message: e.to_string(),
            data: json!({ "path": path }),
        })?;
    }
    Err(comes_later())
}

fn undo_interrupted(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    needed_connection(s, params)?;
    p::str(params, "journal")?;
    Err(comes_later())
}

/// `{database, force?}`: the open connection's config with only `database` changed, opened
/// unsaved with its in-memory credentials, after `connection.close`'s questions unless `force`
/// (arch §3.2). Its run comes with M4.78.
fn open_database(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    needed_connection(s, params)?;
    if p::str(params, "database")?.is_empty() {
        return Err(bad("`database` must name a database"));
    }
    p::bool_or(params, "force", false)?;
    Err(comes_later())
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

    /// An isolated run refuses a tool's target outside its list before any tool starts (arch §3.6
    /// Q11): not even the search runs a candidate for its version.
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
            assert_eq!(
                (&d["code"], &d["why"]["code"], &d["whatToDo"]["code"]),
                (&json!("passwordUnfit"), &json!("passwordUnfit"), &json!("changePassword"))
            );
            assert!(!e.to_string().contains(unfit));
            assert!(!s.busy());
        }
        assert!(!mark.exists());
    }

    // ---- database.findTools (card M4.28) ---------------------------------------------------------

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
        assert_eq!(keys, ["chosen", "family", "found", "install", "needs", "refusal", "sandboxed"]);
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
            (&json!("verifyFullWithoutCa"), &json!("verifyFullWithoutCa"), &json!("setCaFile")),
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
            (&json!("sandboxed"), &json!("sandboxed"), &json!("useAnotherBuild"))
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

    /// Through SSH, a target the SSH server refuses: the export says the forward's reason, not
    /// the tool's "connection closed".
    #[test]
    fn a_forward_the_ssh_server_refuses_says_why() {
        let db = dbee_testkit::require_testdb!();
        let set = dbee_dump::tools::search(&dbee_dump::tools::ToolEnv::of_this_machine(Vec::new(), Vec::new()), ToolFamily::Postgres);
        let tool = dbee_testkit::require_tool!(dbee_dump::tools::found_major(&set, ToolFamily::Postgres, 18), "pg_dump 18");
        let server = db.server("pgnew").unwrap();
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
            host: server.name.clone(),
            port: server.service_port,
            user: "postgres".into(),
            database: "dbee".into(),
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
        let path = home.home.join("d.dump");
        let e = s.run_blocking("database.export", json!({ "path": path }), T).unwrap_err();
        assert_ne!(e.code(), "toolFailed", "{e} {}", e.data());
        let message = e.to_string();
        assert!(message.contains(&format!("{}:22", server.name)) && message.contains("SSH"), "{message}");
        assert!(!path.exists());
    }
}
