//! Import of one CSV, JSON or JSON Lines file into an existing or a new table:
//! `table.import`, `schema.importNewTable`, `import.preview`, and `import.cancel`, which
//! also stops a preview and a `database.import`.
//!
//! Import is a page: `dialog: true` on `table.import` and `schema.importNewTable` opens or
//! focuses an **import tab** ([`ImportTab`]) and returns `{tab}`, and each `import.preview` on it
//! replaces the tab's draft ([`ImportDraft`]).
//!
//! The preview of a UTF-8 file into a table reads the file, matches its columns with the table's
//! (`badMapping` refuses a matching), converts the first rows and stores them in a temporary
//! table on a side connection, which is rolled back: the draft shows the values as the server
//! stored them, and the target is left as it was. The import itself, a new table's preview and
//! other encodings answer [`super::COMES_LATER`] after their params' shapes are parsed.

use std::path::PathBuf;
use std::sync::Arc;

use dbee_core::TableRef;
use serde::{Deserialize, Serialize};

use dbee_core::RelKind;
use serde_json::json;

use dbee_core::ColumnInfo;
use dbee_core::formats::convert::{DateOrder as CoreDateOrder, Decimal as CoreDecimal, ReadAs};
use dbee_core::formats::read::ReadError;
use dbee_core::formats::sniff::Sniffed;
use dbee_transfer::import::{BadMapping, FileKind, Source, converted, match_columns, preview_on, read_file};

use super::{CommandSpec, bad, comes_later, connected, dialog_param, needed_connection, needed_path, p, writable};
use crate::transfers::{TransferError, db_failed};
use crate::{ConnectionId, EngineError, JobId, Json, Outcome, Session, Tab, TabId, Which};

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
        params: "{job? | tab?}",
        enabled: connected,
        run: cancel,
        journal: false,
        undoable: false,
    },
];

// ---- the import tab's types (`Tab::Import` holds them) -------------------------------------------

/// What an import tab imports into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportInto {
    Table(TableRef),
    NewTable { schema: String },
}

/// An import tab: the page that previews, matches and runs one import.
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

/// What a preview found. `Deserialize` reads a draft a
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
    /// What a row whose key is there does: `None` (JSON `null`) until the user answers; a preview
    /// never chooses it.
    pub same_key: Option<SameKey>,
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

/// The local scan of the file: up to 64 MiB or 5 s.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Scan {
    /// Exact when `complete`.
    pub records: Option<u64>,
    pub complete: bool,
    /// The first 20.
    pub problems: Vec<CellProblem>,
}

/// A value that would fail: its 1-based record, its line in the file, its column, why. A problem
/// of the whole row (a row the file cannot be read past, or one no single value of fails alone)
/// has no column: `column` is empty in Rust and left out of the JSON, and `byte` says where in the
/// line a read stopped. `message` never repeats the row, line or byte.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct CellProblem {
    pub row: u64,
    pub line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub column: String,
    pub message: String,
}

// ---- params -------------------------------------------------------------------------------------

/// Most rows a preview converts.
pub const PREVIEW_MAX_ROWS: usize = 100;
/// The rows a preview converts when `rows` is not given.
pub const PREVIEW_ROWS: usize = 20;

/// The encodings an import reads (its `encoding` param).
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
    let connection = needed_connection(s, params)?;
    if dialog_param(params)? {
        let table = dialog_table(s, params, connection)?;
        return Ok(open_tab(s, connection, ImportInto::Table(table)));
    }
    target(params, true)?;
    let path = needed_path(s, params, "path")?;
    read_params(params)?;
    columns_param(params)?;
    let same_key = match p::opt_one_of(params, "sameKey", &["stop", "update", "skip"])? {
        Some("update") => Some(dbee_transfer::import::SameKey::Update),
        Some("skip") => Some(dbee_transfer::import::SameKey::Skip),
        Some(_) => Some(dbee_transfer::import::SameKey::Stop),
        None => None,
    };
    if p::opt_str(params, "encoding")?.is_some_and(|e| e != "utf-8") {
        return Err(comes_later());
    }
    // The table: `schema` and `table`, or the import tab's (or a table tab's) table.
    let tab = named_tab(s, params, connection)?.map(Tab::id);
    let table = dialog_table(s, params, connection)?;
    let catalog = super::table::catalog(s, Which::Id(connection))?;
    let info = super::table::lookup(&catalog, &table)?;
    if let Some(why) = &info.no_edit_reason {
        return Err(bad(format!("rows cannot be imported into `{}`: {why}", table.display())));
    }
    if let Some(why) = crate::transfers::busy_reason(s, connection) {
        return Err(super::disabled(why));
    }
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    let dialect = s.state.dialect(Which::Id(connection));
    let ask = ImportAsk {
        path: path.clone(),
        kind: match p::opt_str(params, "format")? {
            Some("json") => FileKind::Json,
            Some("jsonl") => FileKind::Jsonl,
            Some(_) => FileKind::Csv,
            None => FileKind::of_path(&path),
        },
        delimiter: p::opt_str(params, "delimiter")?.and_then(|d| u8::try_from(u32::from(d.chars().next()?)).ok()),
        decimal: p::opt_str(params, "decimal")?.map(|d| if d == "comma" { Decimal::Comma } else { Decimal::Point }),
        dates: p::opt_str(params, "dates")?.map(|d| match d {
            "dmy" => DateOrder::Dmy,
            "mdy" => DateOrder::Mdy,
            _ => DateOrder::Ymd,
        }),
        table: table.clone(),
        columns: info.columns.iter().filter(|c| !c.hidden).cloned().collect(),
        key: info.primary_key.clone(),
        given: given_columns(params)?,
        fold: dialect.column_key("A") == dialect.column_key("a"),
        nul_ok: dialect.literal("\0").is_ok(),
        same_key,
    };
    let stop = Arc::new(crate::jobs::Stop::default());
    let progress = Arc::new(dbee_driver::transfer::Progress::new(None, None, None));
    let open = crate::transfers::side::open_side_connection(s, connection, dbee_driver::Purpose::Transfer, Arc::clone(&stop))?;
    let work = import_job(open, ask, Arc::clone(&stop), Arc::clone(&progress));
    let from = match tab {
        Some(t) => crate::transfers::TransferFrom::Tab(t),
        None => crate::transfers::TransferFrom::Table(table),
    };
    let then = move |s: &mut Session| {
        // The table has new rows and maybe a moved sequence: the catalog is read again.
        let _ = s.execute("schema.refresh", json!({ "connection": connection }));
    };
    let started = crate::transfers::Started { kind: crate::transfers::TransferKind::Import, connection, from, file: Some(path), stop, progress };
    let job = crate::transfers::start(s, "table.import", started, |_| work, then);
    if let Some(Tab::Import(i)) = tab.and_then(|t| s.state.tab_mut(t)) {
        i.running = Some(job);
    }
    Ok(Outcome::Started(job))
}

/// What `table.import` asks for, taken from the session as it starts.
struct ImportAsk {
    path: PathBuf,
    kind: FileKind,
    delimiter: Option<u8>,
    decimal: Option<Decimal>,
    dates: Option<DateOrder>,
    table: TableRef,
    columns: Vec<ColumnInfo>,
    key: Vec<String>,
    given: Vec<(String, Source)>,
    fold: bool,
    /// The engine stores a NUL in text.
    nul_ok: bool,
    same_key: Option<dbee_transfer::import::SameKey>,
}

/// The import's job: the file's columns read and matched as the preview matches them (the
/// mapping's refusals, `needsValue`, a key with a source and no `sameKey`), then the rows written
/// in one transaction on a side connection of its own ([`dbee_transfer::import::import_rows`]).
async fn import_job(
    open: impl std::future::Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    ask: ImportAsk,
    stop: Arc<crate::jobs::Stop>,
    progress: Arc<dbee_driver::transfer::Progress>,
) -> Result<Json, EngineError> {
    use dbee_transfer::import::{ImportFailed, ImportPlan, SameKey as Same, import_rows};
    let (path, kind, delimiter) = (ask.path.clone(), ask.kind, ask.delimiter);
    let read = crate::transfers::blocking(move || read_file(&path, kind, delimiter, PREVIEW_ROWS)).await?;
    let read = read.map_err(|e| file_refused(&ask.path, &e))?;
    if let Some(e) = &read.error {
        return Err(file_refused(&ask.path, e));
    }
    let matching = match_columns(&read.columns, &ask.columns, &ask.given, ask.fold).map_err(|b| mapping_refused(&b))?;
    if let Some(column) = matching.needs_value.first() {
        let message = format!("{column} needs a value: it is NOT NULL and has no default.");
        return Err(TransferError::BadMapping { column: column.clone(), why: "needsValue".into() }.into_error(message));
    }
    let fed: Vec<(ColumnInfo, usize)> = ask.columns.iter().zip(&matching.applied).filter_map(|(c, (_, from))| from.map(|f| (c.clone(), f))).collect();
    if fed.is_empty() {
        let names = read.columns.clone();
        return Err(TransferError::NoColumns { file_columns: names }
            .into_error(format!("No column of the file matches a column of {}.", ask.table.display())));
    }
    let key: Vec<usize> = ask.key.iter().map(|k| fed.iter().position(|(c, _)| &c.name == k)).collect::<Option<Vec<_>>>().unwrap_or_default();
    let same_key = match (key.is_empty(), ask.same_key) {
        (true, _) => Same::Stop,
        (false, Some(s)) => s,
        (false, None) => return Err(bad("`sameKey` is required: the file gives the table's key (\"stop\", \"update\" or \"skip\")")),
    };
    let detected = read.sniffed;
    let read_as = ReadAs {
        decimal: match ask.decimal {
            Some(Decimal::Comma) => CoreDecimal::Comma,
            Some(Decimal::Point) => CoreDecimal::Point,
            None => detected.decimal,
        },
        dates: match ask.dates {
            Some(DateOrder::Dmy) => CoreDateOrder::Dmy,
            Some(DateOrder::Mdy) => CoreDateOrder::Mdy,
            Some(DateOrder::Ymd) => CoreDateOrder::Ymd,
            None => detected.dates,
        },
    };
    let plan = ImportPlan {
        path: ask.path.clone(),
        kind: ask.kind,
        delimiter: ask.delimiter.or((ask.kind == FileKind::Csv).then(|| detected.delimiter.byte())),
        read_as,
        table: ask.table.clone(),
        file_columns: read.columns.clone(),
        refuse_nul: !ask.nul_ok,
        columns: fed,
        key,
        same_key,
    };
    let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
    let gate = dbee_driver::ApplyGate::default();
    let canceller = conn.canceller();
    // A stop marks the gate cancelled and cancels the statement that runs (one waiting for a lock
    // included); the import then rolls back. Once the gate let the COMMIT start, nothing is sent.
    let outcome = {
        let mut run = std::pin::pin!(import_rows(&conn, &plan, &gate, &progress));
        tokio::select! {
            r = &mut run => r,
            () = async {
                stop.stopped().await;
                if gate.cancel() {
                    let _ = canceller.cancel().await;
                }
                std::future::pending::<()>().await
            } => Err(ImportFailed::Cancelled),
        }
    };
    drop(conn);
    let (counts, warnings) = outcome.map_err(|f| import_failed(&ask, f))?;
    let warnings: Vec<Json> = warnings
        .iter()
        .map(|c| json!({ "code": "sequenceNotAdvanced", "object": c, "message": format!("The sequence of {c} was not moved past the imported values: this user may not change it.") }))
        .collect();
    Ok(json!({
        "inserted": counts.inserted,
        "updated": counts.updated,
        "skipped": counts.skipped,
        "rows": counts.inserted.saturating_add(counts.updated).saturating_add(counts.skipped),
        "warnings": warnings,
    }))
}

/// An import that wrote nothing, as `table.import` answers it.
fn import_failed(ask: &ImportAsk, f: dbee_transfer::import::ImportFailed) -> EngineError {
    use dbee_transfer::import::ImportFailed as F;
    match f {
        F::Read(e) => file_refused(&ask.path, &e),
        F::Value(p) => TransferError::BadValue { row: p.row, line: p.line, column: p.column.clone(), value: String::new() }
            .into_error(format!("Row {}: {}: {}. Nothing was imported.", p.row, p.column, p.message)),
        F::SameKey { row, line, key } => {
            let named: serde_json::Map<String, Json> = key.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            let words: Vec<String> = key.iter().map(|(k, v)| format!("{k} {}", v.as_deref().unwrap_or("NULL"))).collect();
            TransferError::SameKey { row, line: Some(line), key: Json::Object(named) }.into_error(format!(
                "Row {row}: {} already has a row with {}. Nothing was imported.",
                ask.table.display(),
                words.join(", ")
            ))
        }
        F::Server { row, rows, column, error, .. } => {
            let at = match (row, &column) {
                (Some(r), Some(c)) => format!("Row {r}, column {c}: "),
                (Some(r), None) => format!("Row {r}: "),
                (None, _) => format!("Rows {} to {}: ", rows.0, rows.1),
            };
            let base = db_failed(&error);
            let mut data = base.data();
            if let Some(m) = data.as_object_mut() {
                m.insert("row".into(), json!(row));
                m.insert("rows".into(), json!([rows.0, rows.1]));
                m.insert("column".into(), json!(column));
            }
            EngineError::Db { code: base.code(), message: format!("{at}{base} Nothing was imported."), data }
        }
        F::Db(e) => db_failed(&e),
        F::Cancelled => crate::transfers::cancelled(),
    }
}

fn new_table_import(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let connection = needed_connection(s, params)?;
    if dialog_param(params)? {
        let schema = dialog_schema(s, params, connection)?;
        return Ok(open_tab(s, connection, ImportInto::NewTable { schema }));
    }
    target(params, false)?;
    needed_path(s, params, "path")?;
    p::opt_str(params, "table")?;
    read_params(params)?;
    new_columns_param(params)?;
    p::bool_or(params, "addId", false)?;
    Err(comes_later())
}

/// Opens or focuses the import tab into `into`: `{tab}`.
fn open_tab(s: &mut Session, connection: ConnectionId, into: ImportInto) -> Outcome {
    let tab = s.state.open_import(connection, into);
    Outcome::Done(json!({ "tab": tab }))
}

/// The tab `params` names, which must be `connection`'s.
fn named_tab<'a>(s: &'a Session, params: &Json, connection: ConnectionId) -> Result<Option<&'a Tab>, EngineError> {
    let Some(id) = p::opt_tab_id(params, "tab")? else { return Ok(None) };
    let tab = s.state.tab(id).ok_or_else(|| bad(format!("no tab {} is open", id.0)))?;
    if tab.connection() != Some(connection) {
        return Err(bad(format!("tab {} is another connection's", id.0)));
    }
    Ok(Some(tab))
}

/// The table `table.import {dialog: true}` opens the page for: `schema` and `table`, the named
/// tab's table, or the active table tab's. It must be a table of the catalog: a view takes no rows.
fn dialog_table(s: &Session, params: &Json, connection: ConnectionId) -> Result<TableRef, EngineError> {
    let table = match (named_tab(s, params, connection)?, p::opt_str(params, "schema")?, p::opt_str(params, "table")?) {
        (_, Some(schema), Some(name)) => TableRef { schema: schema.to_owned(), name: name.to_owned() },
        (_, Some(_), None) | (_, None, Some(_)) => return Err(bad("`schema` and `table` go together")),
        (Some(Tab::Table(t)), None, None) => t.table.clone(),
        (Some(Tab::Import(ImportTab { into: ImportInto::Table(t), .. })), None, None) => t.clone(),
        (Some(_), None, None) => return Err(bad("the tab shows no table: give `schema` and `table`")),
        (None, None, None) => match s.state.active_tab() {
            Some(Tab::Table(t)) if t.connection == connection => t.table.clone(),
            _ => return Err(super::disabled(super::table::NO_TABLE_TAB)),
        },
    };
    let catalog = super::table::catalog(s, Which::Id(connection))?;
    let info = super::table::lookup(&catalog, &table)?;
    match info.kind {
        RelKind::Table | RelKind::PartitionedTable => Ok(table),
        RelKind::View | RelKind::MaterializedView => Err(bad(format!("`{}` is a view: rows cannot be imported into it", table.display()))),
        RelKind::ForeignTable => Err(bad(format!("`{}` is a foreign table: rows cannot be imported into it", table.display()))),
    }
}

/// The schema `schema.importNewTable {dialog: true}` opens the page for: `schema`, the named
/// tab's schema, or the catalog's first schema to show. It must be in the catalog.
fn dialog_schema(s: &Session, params: &Json, connection: ConnectionId) -> Result<String, EngineError> {
    let catalog = super::table::catalog(s, Which::Id(connection))?;
    let schema = match (p::opt_str(params, "schema")?, named_tab(s, params, connection)?) {
        (Some(schema), _) => schema.to_owned(),
        (None, Some(Tab::Table(t))) => t.table.schema.clone(),
        (None, Some(Tab::Import(i))) => match &i.into {
            ImportInto::Table(t) => t.schema.clone(),
            ImportInto::NewTable { schema } => schema.clone(),
        },
        (None, _) => catalog
            .default_schema
            .clone()
            .or_else(|| catalog.schemas.iter().find(|sc| !sc.system).map(|sc| sc.name.clone()))
            .ok_or_else(|| bad("`schema` is required: the connection lists none"))?,
    };
    if !catalog.schemas.iter().any(|sc| sc.name == schema) {
        return Err(bad(format!("there is no schema `{schema}` (refresh the schema if it is new)")));
    }
    Ok(schema)
}

/// `document.inspect`'s `import`: the active import tab, its target and its draft.
pub(crate) fn summary(i: &ImportTab) -> Json {
    let into = match &i.into {
        ImportInto::Table(t) => json!({ "schema": t.schema, "table": t.name }),
        ImportInto::NewTable { schema } => json!({ "schema": schema, "newTable": true }),
    };
    json!({
        "tab": i.id,
        "connection": i.connection,
        "into": into,
        "draft": i.draft.as_deref(),
        "previewing": i.previewing,
        "running": i.running,
        "seq": i.seq,
    })
}

/// The numbers previews take, one after another in the session's life.
static PREVIEW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `columns` as the matching takes it.
fn given_columns(params: &Json) -> Result<Vec<(String, Source)>, EngineError> {
    let Some(items) = p::opt_array(params, "columns")? else { return Ok(Vec::new()) };
    items
        .iter()
        .map(|item| {
            let table = p::str(item, "table")?.to_owned();
            let from = match item.get("from") {
                None | Some(Json::Null) => Source::Default,
                Some(Json::String(name)) => Source::Name(name.clone()),
                Some(v) => Source::Index(v.as_u64().and_then(|i| usize::try_from(i).ok()).unwrap_or(usize::MAX)),
            };
            Ok((table, from))
        })
        .collect()
}

fn core_read_as(f: &Formats) -> ReadAs {
    ReadAs {
        decimal: match f.decimal {
            Decimal::Point => CoreDecimal::Point,
            Decimal::Comma => CoreDecimal::Comma,
        },
        dates: match f.dates {
            DateOrder::Ymd => CoreDateOrder::Ymd,
            DateOrder::Dmy => CoreDateOrder::Dmy,
            DateOrder::Mdy => CoreDateOrder::Mdy,
        },
    }
}

fn formats_of(s: &Sniffed, bom: bool, kind: FileKind) -> Formats {
    Formats {
        delimiter: (kind == FileKind::Csv).then(|| char::from(s.delimiter.byte())),
        decimal: match s.decimal {
            CoreDecimal::Point => Decimal::Point,
            CoreDecimal::Comma => Decimal::Comma,
        },
        dates: match s.dates {
            CoreDateOrder::Ymd => DateOrder::Ymd,
            CoreDateOrder::Dmy => DateOrder::Dmy,
            CoreDateOrder::Mdy => DateOrder::Mdy,
        },
        dates_ambiguous: s.dates_ambiguous,
        bom,
    }
}

/// A refused mapping as `import.preview` answers it.
fn mapping_refused(b: &BadMapping) -> EngineError {
    let column = &b.column;
    let message = match b.why {
        "noSuchColumn" => format!("The table has no column {column}."),
        "twice" => format!("{column} is given twice."),
        "noSuchFileColumn" => format!("The file has no such column for {column}."),
        "ambiguousFileColumn" => format!("Two columns of the file have the name given for {column}."),
        _ => format!("{column} is generated: it takes no value from the file."),
    };
    TransferError::BadMapping { column: column.clone(), why: b.why.to_owned() }.into_error(message)
}

/// Everything the preview's job needs, taken from the session when it starts.
struct PreviewPlan {
    seq: u64,
    path: PathBuf,
    kind: FileKind,
    delimiter: Option<u8>,
    decimal: Option<Decimal>,
    dates: Option<DateOrder>,
    keep: usize,
    table: TableRef,
    columns: Vec<ColumnInfo>,
    key: Option<Vec<String>>,
    given: Vec<(String, Source)>,
    fold: bool,
}

fn preview(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let tab = p::tab_id(params, "tab")?;
    let path = needed_path(s, params, "path")?;
    read_params(params)?;
    columns_param(params)?;
    new_columns_param(params)?;
    p::bool_or(params, "addId", false)?;
    let keep = p::opt_usize(params, "rows")?.unwrap_or(PREVIEW_ROWS);
    if keep == 0 || keep > PREVIEW_MAX_ROWS {
        return Err(bad(format!("`rows` must be 1 to {PREVIEW_MAX_ROWS}")));
    }
    let import = import_tab(s, tab)?.clone();
    // Armed, the fakes' canned draft answers instead.
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    // Files in other encodings, and the preview of a new table, are read in later versions.
    if p::opt_str(params, "encoding")?.is_some_and(|e| e != "utf-8") {
        return Err(comes_later());
    }
    let ImportInto::Table(table) = &import.into else { return Err(comes_later()) };
    let delimiter = match p::opt_str(params, "delimiter")? {
        None => None,
        Some(d) => Some(
            u8::try_from(u32::from(d.chars().next().unwrap_or(',')))
                .ok()
                .filter(u8::is_ascii)
                .ok_or_else(|| bad("`delimiter` must be an ASCII character"))?,
        ),
    };
    let decimal = p::opt_str(params, "decimal")?.map(|d| if d == "comma" { Decimal::Comma } else { Decimal::Point });
    let dates = p::opt_str(params, "dates")?.map(|d| match d {
        "dmy" => DateOrder::Dmy,
        "mdy" => DateOrder::Mdy,
        _ => DateOrder::Ymd,
    });
    let kind = match p::opt_str(params, "format")? {
        Some("json") => FileKind::Json,
        Some("jsonl") => FileKind::Jsonl,
        Some(_) => FileKind::Csv,
        None => FileKind::of_path(&path),
    };
    let catalog = super::table::catalog(s, Which::Id(import.connection))?;
    let info = super::table::lookup(&catalog, table)?;
    let key = (!info.primary_key.is_empty()).then(|| info.primary_key.clone());
    let dialect = s.state.dialect(Which::Id(import.connection));
    let seq = PREVIEW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed).saturating_add(1);
    let plan = PreviewPlan {
        seq,
        path,
        kind,
        delimiter,
        decimal,
        dates,
        keep,
        table: table.clone(),
        columns: info.columns.iter().filter(|c| !c.hidden).cloned().collect(),
        key,
        given: given_columns(params)?,
        fold: dialect.column_key("A") == dialect.column_key("a"),
    };
    let stop = Arc::new(crate::jobs::Stop::default());
    let open = crate::transfers::side::open_side_connection(s, import.connection, dbee_driver::Purpose::Transfer, Arc::clone(&stop))?;
    let stopped = Arc::clone(&stop);
    let job = s.spawn_stoppable_job("import.preview", stop, async move {
        // A stop drops the preview where it is: its side connection goes with it, and the server
        // ends the transaction that held the temporary table.
        let r = tokio::select! {
            r = preview_job(open, plan) => r,
            () = stopped.stopped() => Err(crate::transfers::cancelled()),
        };
        let apply: crate::Apply = Box::new(move |s: &mut Session| {
            let draft = r?;
            let answer = serde_json::to_value(&draft).map_err(|e| EngineError::Internal { id: "import.preview".into(), msg: e.to_string() })?;
            if let Some(Tab::Import(i)) = s.state.tab_mut(tab)
                && i.seq == draft.seq
            {
                i.draft = Some(Arc::new(draft));
            }
            Ok(answer)
        });
        apply
    });
    if let Some(Tab::Import(i)) = s.state.tab_mut(tab) {
        i.previewing = Some(job);
        i.seq = seq;
    }
    Ok(Outcome::Started(job))
}

/// The preview's job: the file read on a blocking thread, matched, converted, and its first rows
/// stored in a temporary table on a side connection of its own, which the job drops at its end.
async fn preview_job(
    open: impl std::future::Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    plan: PreviewPlan,
) -> Result<ImportDraft, EngineError> {
    let (path, kind, delimiter, keep) = (plan.path.clone(), plan.kind, plan.delimiter, plan.keep);
    let read = crate::transfers::blocking(move || read_file(&path, kind, delimiter, keep)).await?;
    let read = read.map_err(|e| file_refused(&plan.path, &e))?;
    let bytes = std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0);
    let detected = formats_of(&read.sniffed, read.bom, kind);
    let mut used = detected.clone();
    if let Some(d) = plan.delimiter {
        used.delimiter = Some(char::from(d));
    }
    if let Some(d) = plan.decimal {
        used.decimal = d;
    }
    if let Some(d) = plan.dates {
        used.dates = d;
    }
    let matching = match_columns(&read.columns, &plan.columns, &plan.given, plan.fold).map_err(|b| mapping_refused(&b))?;
    let mut encoding = if read.bom { EncodingFound::Utf8Bom } else { EncodingFound::Utf8 };
    let mut problems = Vec::new();
    if let Some(e) = &read.error {
        if e.kind == dbee_core::formats::read::ReadErrorKind::NotUtf8 {
            encoding = EncodingFound::NotUtf8 { line: e.line, byte: e.byte };
        } else {
            problems.push(CellProblem {
                row: e.row.unwrap_or(read.records.saturating_add(1)),
                line: Some(e.line),
                byte: Some(e.byte),
                column: String::new(),
                message: e.what(),
            });
        }
    }
    // The columns that take a value from the file, with where it comes from.
    let fed: Vec<(&ColumnInfo, usize)> = plan.columns.iter().zip(&matching.applied).filter_map(|(c, (_, from))| from.map(|f| (c, f))).collect();
    let (values, converted_problems) = converted(&read.rows, &fed, core_read_as(&used));
    problems.extend(converted_problems.into_iter().map(|p| CellProblem {
        row: p.row,
        line: p.line,
        byte: None,
        column: p.column,
        message: p.message,
    }));
    let mut stored_rows: Vec<Vec<Option<String>>> = vec![Vec::new(); values.len()];
    if !fed.is_empty() && !values.is_empty() {
        let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
        let fed_columns: Vec<&ColumnInfo> = fed.iter().map(|(c, _)| *c).collect();
        let stored = preview_on(&conn, &plan.table, &fed_columns, &values).await.map_err(|e| db_failed(&e))?;
        drop(conn);
        for (i, column, message) in stored.refused {
            if let Some((row, line, _)) = read.rows.get(i)
                && problems.len() < dbee_transfer::import::MAX_PROBLEMS
            {
                problems.push(CellProblem { row: *row, line: Some(*line), byte: None, column: column.unwrap_or_default(), message });
            }
        }
        stored_rows = stored.rows;
    }
    problems.sort_by_key(|p| p.row);
    problems.truncate(dbee_transfer::import::MAX_PROBLEMS);
    // One value per `applied` entry: the stored value of its column, NULL where it takes none.
    let rows = stored_rows
        .into_iter()
        .map(|stored| {
            let mut it = stored.into_iter();
            matching.applied.iter().map(|(_, from)| if from.is_some() { it.next().flatten() } else { None }).collect()
        })
        .collect();
    let first = read.rows.first().map(|(_, _, v)| v.clone()).unwrap_or_default();
    Ok(ImportDraft {
        seq: plan.seq,
        path: plan.path.clone(),
        bytes,
        format: match kind {
            FileKind::Csv => FileFormat::Csv,
            FileKind::Json => FileFormat::Json,
            FileKind::Jsonl => FileFormat::Jsonl,
        },
        detected,
        used,
        file_columns: read
            .columns
            .iter()
            .enumerate()
            .map(|(index, name)| FileColumn { index, name: name.clone(), example: first.get(index).and_then(|v| v.text()).map(str::to_owned) })
            .collect(),
        table_columns: plan
            .columns
            .iter()
            .map(|c| TableColumn {
                name: c.name.clone(),
                type_label: c.label().to_owned(),
                not_null: c.not_null,
                has_default: c.has_default,
                generated: c.generated == dbee_core::Generated::Expression,
                key: plan.key.as_ref().is_some_and(|k| k.contains(&c.name)),
            })
            .collect(),
        by_name: matching.by_name.iter().map(|(t, f)| Mapping { table: t.clone(), from: *f }).collect(),
        applied: matching.applied.iter().map(|(t, f)| Mapping { table: t.clone(), from: *f }).collect(),
        unused: matching.unused,
        needs_value: matching.needs_value,
        encoding,
        scan: Scan { records: Some(read.records), complete: read.complete && read.error.is_none(), problems },
        key: plan.key,
        same_key: None,
        new_table: None,
        rows,
    })
}

/// A file the preview cannot read at all: `file` when it cannot be opened, else `badFile`.
fn file_refused(path: &std::path::Path, e: &ReadError) -> EngineError {
    match &e.kind {
        dbee_core::formats::read::ReadErrorKind::Io(os) => {
            TransferError::File { path: path.to_owned(), os: os.clone() }.into_error(format!("The file cannot be opened: {os}."))
        }
        _ => TransferError::BadFile { path: path.to_owned(), row: e.row, line: Some(e.line), message: e.to_string() }
            .into_error(format!("The file cannot be read: {e}.")),
    }
}

/// The import tab `id`.
pub(crate) fn import_tab(s: &Session, id: TabId) -> Result<&ImportTab, EngineError> {
    match s.state.tab(id) {
        Some(Tab::Import(i)) => Ok(i),
        Some(_) => Err(bad(format!("tab {} is not an import tab", id.0))),
        None => Err(bad(format!("no tab {} is open", id.0))),
    }
}

/// `{job?}` as every transfer's cancel takes it, or `{tab}`: the import running from that import
/// tab, else its preview (`{job, sent}`; nothing running is `{job: null, sent: false}`).
fn cancel(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let Some(tab) = p::opt_tab_id(params, "tab")? else { return crate::transfers::cancel(s, params, false) };
    let (running, previewing) = import_tab(s, tab).map(|i| (i.running, i.previewing))?;
    if let Some(job) = running {
        return crate::transfers::cancel(s, &json!({ "job": job }), false);
    }
    Ok(Outcome::Done(match previewing {
        Some(job) => json!({ "job": job, "sent": s.jobs.stop(job).unwrap_or(false) }),
        None => json!({ "job": null, "sent": false }),
    }))
}
