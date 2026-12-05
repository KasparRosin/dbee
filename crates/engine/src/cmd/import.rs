//! Import of one CSV, JSON or JSON Lines file into an existing or a new table (arch §3.2, §3.5,
//! §3.7): `table.import`, `schema.importNewTable`, `import.preview`, and `import.cancel`, which
//! also stops a preview and a `database.import`.
//!
//! Import is a page: `dialog: true` on `table.import` and `schema.importNewTable` opens or
//! focuses an **import tab** ([`ImportTab`]) and returns `{tab}`, and each `import.preview` on it
//! replaces the tab's draft ([`ImportDraft`]). The `Tab::Import` variant comes with M4.39 (it
//! needs the window's matches at the same time), so until then `dialog: true` answers
//! [`super::COMES_LATER`] like every other run. The skeleton (M4.1) parses the params' shapes;
//! the mapping's rules (`badMapping`) come with M4.16.

use std::path::PathBuf;
use std::sync::Arc;

use dbee_core::TableRef;
use serde::{Deserialize, Serialize};

use super::{CommandSpec, bad, comes_later, connected, dialog_param, needed_connection, needed_path, p, writable};
use crate::{ConnectionId, EngineError, JobId, Json, Outcome, Session, TabId};

pub(crate) const SPECS: &[CommandSpec] = &[
    CommandSpec {
        id: "table.import",
        label: "Import into Table…",
        menu: &["File"],
        shortcut: None,
        params: "{tab? | schema + table, connection?, path, format?: \"csv\" | \"json\" | \"jsonl\", encoding?, delimiter?, decimal?: \"point\" | \"comma\", dates?: \"ymd\" | \"dmy\" | \"mdy\", columns?: [{table, from: name | index | null}], sameKey?: \"stop\" | \"update\" | \"skip\", dialog?}",
        enabled: import_enabled,
        run: table_import,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "schema.importNewTable",
        label: "Import as New Table…",
        menu: &["File"],
        shortcut: None,
        params: "{tab? | schema, connection?, path, table?, format?, encoding?, delimiter?, decimal?, dates?, newColumns?: [{from, name, type, key?, include?}], addId?, dialog?}",
        enabled: import_enabled,
        run: new_table_import,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "import.preview",
        label: "Preview Import",
        menu: &[],
        shortcut: None,
        params: "{tab, path, format?, encoding?, delimiter?, decimal?, dates?, columns?, newColumns?, addId?, rows?: 1–100 (20)}",
        enabled: writable,
        run: preview,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "import.cancel",
        label: "Cancel Import",
        menu: &[],
        shortcut: None,
        params: "{job?}",
        enabled: connected,
        run: cancel,
        journal: false,
        undoable: false,
    },
];

// ---- the import tab's types (the `Tab::Import` variant joins them in M4.39) ----------------------

/// What an import tab imports into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportInto {
    Table(TableRef),
    NewTable { schema: String },
}

/// An import tab (arch §3.2): the page that previews, matches and runs one import.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportTab {
    pub id: TabId,
    pub connection: ConnectionId,
    pub into: ImportInto,
    /// The last preview's draft, replaced by each preview; no command edits it.
    pub draft: Option<Arc<ImportDraft>>,
    pub previewing: Option<JobId>,
    pub running: Option<JobId>,
    /// Bumped by every preview; a result whose `seq` is not the tab's is stale.
    pub seq: u64,
}

/// What a preview found (contract §2 as arch §3.2 changes it). `Deserialize` reads a draft a
/// test gives (the `fakes` feature's canned previews), every field left out being its default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ImportDraft {
    pub seq: u64,
    pub path: PathBuf,
    /// The file's size.
    pub bytes: u64,
    pub format: FileFormat,
    /// What the file looks like.
    pub detected: Formats,
    /// What this preview read it with: `detected`, or the caller's.
    pub used: Formats,
    /// In file order.
    pub file_columns: Vec<FileColumn>,
    pub table_columns: Vec<TableColumn>,
    /// The name match, ignoring case: what the page opens with.
    pub by_name: Vec<Mapping>,
    /// What this preview used.
    pub applied: Vec<Mapping>,
    /// File columns no table column takes.
    pub unused: Vec<usize>,
    /// NOT NULL columns without default and without source: IMPORT stays off.
    pub needs_value: Vec<String>,
    pub encoding: EncodingFound,
    pub scan: Scan,
    /// The table's key (its primary key, else a NOT NULL unique one); `None`: rows are added.
    pub key: Option<Vec<String>>,
    /// What a row whose key is there does (the one used).
    pub same_key: SameKey,
    /// Into a new table only: what it will be.
    pub new_table: Option<NewTable>,
    /// The first rows by `applied`, as the server will store them; `None` is NULL.
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileFormat {
    #[default]
    Csv,
    Json,
    Jsonl,
}

/// How a file is read: its delimiter (CSV only), decimal mark and date order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Formats {
    pub delimiter: Option<char>,
    pub decimal: Decimal,
    pub dates: DateOrder,
    /// Every day is 12 or less, so the order is a guess.
    pub dates_ambiguous: bool,
    pub bom: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Decimal {
    #[default]
    Point,
    Comma,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DateOrder {
    #[default]
    Ymd,
    Dmy,
    Mdy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SameKey {
    #[default]
    Stop,
    Update,
    Skip,
}

/// The table an import into a new table makes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct NewTable {
    pub name: String,
    pub columns: Vec<NewColumn>,
    /// An `id` key column is added.
    pub add_id: bool,
    pub id_name: String,
    /// The engine's type names, for the type dropdown.
    pub type_choices: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NewColumn {
    /// The file column it comes from.
    pub from: String,
    pub name: String,
    pub r#type: String,
    pub key: bool,
    pub include: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct FileColumn {
    pub index: usize,
    pub name: String,
    pub example: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct TableColumn {
    pub name: String,
    pub type_label: String,
    pub not_null: bool,
    pub has_default: bool,
    pub generated: bool,
    pub key: bool,
}

/// A table column and the file column it takes; `None` is the column's default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Mapping {
    pub table: String,
    pub from: Option<usize>,
}

/// The file's encoding, as read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EncodingFound {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16,
    Windows1252,
    Windows1257,
    /// Not valid UTF-8, and no `encoding` was given: where the first bad byte is.
    NotUtf8 {
        line: u64,
        byte: u64,
    },
}

/// The local scan of the file (arch §3.6 Q13): up to 64 MiB or 5 s.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Scan {
    /// Exact when `complete`.
    pub records: Option<u64>,
    pub complete: bool,
    /// The first 20.
    pub problems: Vec<CellProblem>,
}

/// A value that would fail: its 1-based record, its line in the file, its column, why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct CellProblem {
    pub row: u64,
    pub line: Option<u64>,
    pub column: String,
    pub message: String,
}

// ---- params -------------------------------------------------------------------------------------

/// Most rows a preview converts (arch §3.6 Q13).
pub const PREVIEW_MAX_ROWS: usize = 100;

/// The import's encodings (arch §3.2 `encoding`).
pub const ENCODINGS: &[&str] = &["utf-8", "utf-16", "windows-1252", "windows-1257"];

/// `enabled` of the imports: on a connection that may write, with no other transfer on it.
fn import_enabled(s: &Session) -> Result<(), String> {
    writable(s)?;
    crate::transfers::none_running(s)
}

/// How the file is read: format, encoding, delimiter, decimal mark, date order.
fn read_params(params: &Json) -> Result<(), EngineError> {
    p::opt_one_of(params, "format", &["csv", "json", "jsonl"])?;
    p::opt_one_of(params, "encoding", ENCODINGS)?;
    if let Some(d) = p::opt_str(params, "delimiter")?
        && d.chars().count() != 1
    {
        return Err(bad("`delimiter` must be one character"));
    }
    p::opt_one_of(params, "decimal", &["point", "comma"])?;
    p::opt_one_of(params, "dates", &["ymd", "dmy", "mdy"])?;
    Ok(())
}

/// `columns`: `[{table, from: "<file column>" | <0-based index> | null}]`, its shape only.
fn columns_param(params: &Json) -> Result<(), EngineError> {
    let Some(items) = p::opt_array(params, "columns")? else { return Ok(()) };
    for item in items {
        p::str(item, "table")?;
        match item.get("from") {
            None | Some(Json::Null | Json::String(_)) => {}
            Some(v) if v.as_u64().is_some() => {}
            Some(_) => return Err(bad("`columns[].from` must be a file column's name, its 0-based index, or null")),
        }
    }
    Ok(())
}

/// `newColumns`: `[{from, name, type, key?, include?}]`, its shape only.
fn new_columns_param(params: &Json) -> Result<(), EngineError> {
    let Some(items) = p::opt_array(params, "newColumns")? else { return Ok(()) };
    for item in items {
        p::str(item, "from")?;
        p::str(item, "name")?;
        p::str(item, "type")?;
        p::bool_or(item, "key", false)?;
        p::bool_or(item, "include", true)?;
    }
    Ok(())
}

/// `tab`, or the target params when no tab is named.
fn target(params: &Json, table: bool) -> Result<(), EngineError> {
    if p::opt_tab_id(params, "tab")?.is_some() {
        return Ok(());
    }
    p::str(params, "schema")?;
    if table {
        p::str(params, "table")?;
    }
    Ok(())
}

fn table_import(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    needed_connection(s, params)?;
    if dialog_param(params)? {
        return Err(comes_later());
    }
    target(params, true)?;
    needed_path(s, params, "path")?;
    read_params(params)?;
    columns_param(params)?;
    p::opt_one_of(params, "sameKey", &["stop", "update", "skip"])?;
    Err(comes_later())
}

fn new_table_import(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    needed_connection(s, params)?;
    if dialog_param(params)? {
        return Err(comes_later());
    }
    target(params, false)?;
    needed_path(s, params, "path")?;
    p::opt_str(params, "table")?;
    read_params(params)?;
    new_columns_param(params)?;
    p::bool_or(params, "addId", false)?;
    Err(comes_later())
}

fn preview(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    p::tab_id(params, "tab")?;
    needed_path(s, params, "path")?;
    read_params(params)?;
    columns_param(params)?;
    new_columns_param(params)?;
    p::bool_or(params, "addId", false)?;
    if p::opt_usize(params, "rows")?.is_some_and(|n| n == 0 || n > PREVIEW_MAX_ROWS) {
        return Err(bad(format!("`rows` must be 1 to {PREVIEW_MAX_ROWS}")));
    }
    Err(comes_later())
}

fn cancel(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    crate::transfers::cancel(s, params, false)
}
