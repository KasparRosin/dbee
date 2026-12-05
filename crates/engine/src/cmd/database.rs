//! A whole database to a file and back, with the engine's own tools (SQLite: dbee's code), arch
//! §5: `database.export`, `database.import`, `database.inspectFile`, `database.findTools`,
//! `database.setTool`, `database.undoInterrupted`. Cancelled through `export.cancel` and
//! `import.cancel`.
//!
//! Lane B's file from M4.1 on. The skeleton registers every command with its `enabled` check and
//! its params, opens the two dialogs on `dialog: true`, and answers every other run `disabled`
//! ([`super::COMES_LATER`]). It also holds the hooks the shared files call, so later work stays
//! here: [`after_connect`] (after every successful connect) and [`replace_blocks`] (in the table
//! tabs' refusals).

use dbee_config::settings::{Folder, ToolFamily, load_folder};
use dbee_core::TableRef;
use serde::Serialize;
use serde_json::json;

use super::{
    CommandSpec, always, bad, comes_later, connected, connection_param, dialog_param, needed_connection, needed_path, needs_db, p, transfer_path,
    writable,
};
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
    /// Why it does not fit (`older than 18`).
    pub why: Option<String>,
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

// ---- hooks the shared files call ---------------------------------------------------------------

/// Called once a connect or reconnect of connection `id` has succeeded, after it joined the state:
/// where leftovers are looked for (arch §5.7). Nothing yet (M4.36).
pub(crate) fn after_connect(_s: &mut Session, _id: ConnectionId) {}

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
        let data = json!({
            "connection": id,
            "database": database,
            "tables": tables,
            "tool": tool,
            "suggested": Json::Null,
            "folder": load_folder(s.config_dir.as_deref(), Folder::Export),
            "nonTransactional": [],
        });
        return open_dialog(s, "exportDatabase", data);
    }
    p::opt_one_of(params, "what", &["both", "structure", "data"])?;
    p::opt_one_of(params, "format", &["archive", "sql"])?;
    tables_param(params, "tables")?;
    p::bool_or(params, "keepOwners", false)?;
    p::bool_or(params, "force", false)?;
    needed_path(s, params, "path")?;
    Err(comes_later())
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

fn find_tools(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    needed_connection(s, params)?;
    Err(comes_later())
}

fn set_tool(_s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let family = p::str(params, "family")?;
    ToolFamily::parse(family).ok_or_else(|| bad("`family` must be one of postgres, mysql, mariadb"))?;
    if params.get("path").is_none() {
        return Err(bad("`path` is required (an absolute path, or null to forget the pick)"));
    }
    p::opt_path(params, "path")?;
    Err(comes_later())
}

fn undo_interrupted(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    needed_connection(s, params)?;
    p::str(params, "journal")?;
    Err(comes_later())
}
