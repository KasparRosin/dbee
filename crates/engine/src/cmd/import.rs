//! Import of one CSV, JSON or JSON Lines file into an existing or a new table:
//! `table.import`, `schema.importNewTable`, `import.preview`, and `import.cancel`, which
//! also stops a preview and a `database.import`.
//!
//! Import is a page: `dialog: true` on `table.import` and `schema.importNewTable` opens or
//! focuses an **import tab** ([`ImportTab`]) and returns `{tab}`, and each `import.preview` on it
//! replaces the tab's draft ([`ImportDraft`]).
//!
//! A file is read in the encoding the user chose (`encoding`), else in the one its first bytes say
//! (UTF-8 or UTF-16; Windows-1252 and Windows-1257 are never guessed), decoded to UTF-8 before
//! the readers and their caps see it.
//!
//! The preview of a file into a table reads the file, matches its columns with the table's
//! (`badMapping` refuses a matching), converts the first rows and stores them in a temporary
//! table on a side connection, which is rolled back: the draft shows the values as the server
//! stored them, and the target is left as it was. Into a new table, the preview suggests the
//! table's name, its columns' names and types and its key from the file, takes the page's
//! changes (`newColumns`, `addId`, `table`), says each column's own problem, and stores the first
//! rows in a temporary table of the chosen types.

use std::path::PathBuf;
use std::sync::Arc;

use dbee_core::TableRef;
use serde::{Deserialize, Serialize};

use dbee_core::{RelKind, TableInfo};
use serde_json::json;

use dbee_core::ColumnInfo;
use dbee_core::formats::convert::ReadAs;
pub use dbee_core::formats::convert::{DateOrder, Decimal};
use dbee_core::formats::encoding::Encoding;
use dbee_core::formats::read::{ReadError, ReadErrorKind};
use dbee_core::formats::sniff::Sniffed;
use dbee_sql::Dialect;
use dbee_sql::ddl;
use dbee_transfer::import::{
    BadMapping, FileKind, FileRead, KeyCheck, KeysToCheck, NewScan, Source, converted, match_columns, preview_new_on, preview_on, read_file,
    read_file_seeing, scan_for_new_table,
};

use super::{CommandSpec, bad, connected, dialog_param, needed_connection, needed_path, p, writable};
use crate::transfers::{TransferError, db_failed};
use crate::{ConnectionId, EngineError, JobId, Json, Outcome, Session, Tab, TabId, Which};

pub(crate) const SPECS: &[CommandSpec] = &[
    CommandSpec {
        id: "table.import",
        label: "Import into Table…",
        menu: &["File"],
        shortcut: None,
        params: "{tab? | schema + table, connection?, path, format?: \"csv\" | \"json\" | \"jsonl\", encoding?, delimiter?, decimal?: \"point\" | \"comma\", dates?: \"ymd\" | \"dmy\" | \"mdy\", columns?: [{table, from: name | index | null}], sameKey?: \"stop\" | \"update\" | \"skip\", stamp?, dialog?}",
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
        params: "{tab? | schema, connection?, path, table?, format?, encoding?, delimiter?, decimal?, dates?, newColumns?: [{from, name, type, key?, include?}], addId?, stamp?, dialog?}",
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
        params: "{tab, path, format?, encoding?, delimiter?, decimal?, dates?, columns?, newColumns?, addId?, table?, rows?: 1–100 (20)}",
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

/// What a preview found. `Deserialize` reads a draft a test gives (the window's unit tests), every
/// field left out being its default.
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
    /// The name match, as the engine tells column names apart (ignoring the case of ASCII letters
    /// on MySQL, MariaDB and SQLite, exactly on PostgreSQL): what the page opens with.
    pub by_name: Vec<Mapping>,
    /// What this preview used.
    pub applied: Vec<Mapping>,
    /// File columns no table column takes.
    pub unused: Vec<usize>,
    /// NOT NULL columns without default and without source: IMPORT stays off.
    pub needs_value: Vec<String>,
    /// Table columns whose name the file has more than once and that the caller gave no `from`:
    /// by name they take neither column.
    pub twice_in_file: Vec<String>,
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
    /// The `encoding` param's values, to choose from.
    pub encodings: Vec<String>,
    /// The file as this preview found it, taken before it was read: given back as `stamp`,
    /// `table.import` and `schema.importNewTable` refuse a file that is no longer it.
    pub stamp: Option<String>,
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
    /// The name of the file column it comes from.
    pub from: String,
    /// The place of that file column in the file (0-based, as `fileColumns[].index`): it tells
    /// apart two file columns of one name. Without it, `from` must name one file column only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    pub name: String,
    pub r#type: String,
    pub key: bool,
    pub include: bool,
    /// Why the table cannot be made with this column as it is; left out of the JSON when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<ColumnProblem>,
}

/// A new table's column that cannot be made as it is: `code` is `nameTwice` (another included
/// column, or the added id, has a name the engine takes as the same) or `keyNotUnique` (a key
/// column whose values repeat or are missing in the rows read).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ColumnProblem {
    pub code: String,
    pub message: String,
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
    /// UTF-16 with a byte order mark, in either order.
    Utf16,
    /// UTF-16 without a byte order mark, detected or chosen.
    #[serde(rename = "utf16le")]
    Utf16Le,
    #[serde(rename = "utf16be")]
    Utf16Be,
    Windows1252,
    Windows1257,
    /// Not valid UTF-8, and no `encoding` was given: where the first bad byte is. `cut`
    /// (`"character"`) when the file ends in the middle of a character instead: a cut file.
    NotUtf8 {
        line: u64,
        byte: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cut: Option<Cut>,
    },
}

/// What the file ends in the middle of, when it was cut: a character of its encoding, or a quoted
/// CSV value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Cut {
    Character,
    QuotedField,
}

impl Cut {
    /// What a read error says the file was cut in; `None` when it was not cut.
    pub fn of(kind: &ReadErrorKind) -> Option<Cut> {
        match kind {
            ReadErrorKind::Cut(_) => Some(Cut::Character),
            ReadErrorKind::OpenQuote => Some(Cut::QuotedField),
            _ => None,
        }
    }
}

/// Whether a read stopped where the text stopped being UTF-8, or where the file's end cut a UTF-8
/// character: the draft's `encoding` says so, not its problems.
fn stops_utf8(kind: &ReadErrorKind) -> bool {
    matches!(kind, ReadErrorKind::NotUtf8 | ReadErrorKind::Cut("UTF-8"))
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
    /// The file ends in the middle of a character or of a quoted value here: it was cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<Cut>,
}

// ---- params -------------------------------------------------------------------------------------

pub const PREVIEW_MAX_ROWS: usize = 100;
/// The rows a preview converts when `rows` is not given.
pub const PREVIEW_ROWS: usize = 20;

/// The encodings an import reads (its `encoding` param).
pub const ENCODINGS: &[&str] = &["utf-8", "utf-16", "utf-16le", "utf-16be", "windows-1252", "windows-1257"];

/// The encoding the `encoding` param names; `None` detects it.
fn chosen_encoding(params: &Json) -> Result<Option<Encoding>, EngineError> {
    Ok(p::opt_one_of(params, "encoding", ENCODINGS)?.and_then(Encoding::named))
}

/// What a draft says the file was read in: UTF-16 with or without its mark; UTF-8 with its mark,
/// or where it stopped being UTF-8.
fn encoding_found(read: &FileRead) -> EncodingFound {
    match read.encoding.encoding {
        Encoding::Utf8 => match &read.error {
            Some(e) if stops_utf8(&e.kind) => EncodingFound::NotUtf8 { line: e.line, byte: e.byte, cut: Cut::of(&e.kind) },
            _ if read.bom => EncodingFound::Utf8Bom,
            _ => EncodingFound::Utf8,
        },
        Encoding::Utf16 | Encoding::Utf16Le | Encoding::Utf16Be if read.encoding.bom => EncodingFound::Utf16,
        Encoding::Utf16 | Encoding::Utf16Le => EncodingFound::Utf16Le,
        Encoding::Utf16Be => EncodingFound::Utf16Be,
        Encoding::Windows1252 => EncodingFound::Windows1252,
        Encoding::Windows1257 => EncodingFound::Windows1257,
    }
}

/// [`ENCODINGS`], as a draft lists them.
fn encodings() -> Vec<String> {
    ENCODINGS.iter().map(|e| (*e).to_owned()).collect()
}

/// `enabled` of the imports: on a connection that may write, with no other transfer on it.
fn import_enabled(s: &Session) -> Result<(), String> {
    writable(s)?;
    crate::transfers::none_running(s)
}

/// How a file is read, as the params say: `None` takes what the file looks like.
#[derive(Clone, Debug)]
struct FileSettings {
    /// `format`, or the file name's extension.
    kind: FileKind,
    /// `delimiter`: one ASCII character.
    delimiter: Option<u8>,
    decimal: Option<Decimal>,
    dates: Option<DateOrder>,
    encoding: Option<Encoding>,
}

/// The file settings of an import or a preview of `path`: format, encoding, delimiter, decimal
/// mark, date order. A delimiter that is not one ASCII character is refused.
fn read_params(params: &Json, path: &std::path::Path) -> Result<FileSettings, EngineError> {
    let kind = match p::opt_one_of(params, "format", &["csv", "json", "jsonl"])? {
        Some("json") => FileKind::Json,
        Some("jsonl") => FileKind::Jsonl,
        Some(_) => FileKind::Csv,
        None => FileKind::of_path(path),
    };
    let delimiter = match p::opt_str(params, "delimiter")? {
        None => None,
        Some(d) => {
            let mut chars = d.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii() => u8::try_from(c).ok(),
                (Some(_), None) => return Err(bad("`delimiter` must be an ASCII character")),
                _ => return Err(bad("`delimiter` must be one character")),
            }
        }
    };
    let decimal = match p::opt_one_of(params, "decimal", &["point", "comma"])? {
        Some("comma") => Some(Decimal::Comma),
        Some(_) => Some(Decimal::Point),
        None => None,
    };
    let dates = match p::opt_one_of(params, "dates", &["ymd", "dmy", "mdy"])? {
        Some("dmy") => Some(DateOrder::Dmy),
        Some("mdy") => Some(DateOrder::Mdy),
        Some(_) => Some(DateOrder::Ymd),
        None => None,
    };
    Ok(FileSettings { kind, delimiter, decimal, dates, encoding: chosen_encoding(params)? })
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
    // Nothing is stored before the job starts: a refusal of the file, the database or the
    // connection says so, as the job's own failures do.
    start_table_import(s, params, connection).map_err(|e| with_outcome(e, ROLLED_BACK))
}

/// `table.import` past its dialog: the job started, or why it was not.
fn start_table_import(s: &mut Session, params: &Json, connection: ConnectionId) -> Result<Outcome, EngineError> {
    target(params, true)?;
    let path = needed_path(s, params, "path")?;
    let file = read_params(params, &path)?;
    columns_param(params)?;
    let same_key = match p::opt_one_of(params, "sameKey", &["stop", "update", "skip"])? {
        Some("update") => Some(dbee_transfer::import::SameKey::Update),
        Some("skip") => Some(dbee_transfer::import::SameKey::Skip),
        Some(_) => Some(dbee_transfer::import::SameKey::Stop),
        None => None,
    };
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
    still_previewed(params, &path)?;
    let dialect = s.state.dialect(Which::Id(connection));
    let ask = ImportAsk {
        path: path.clone(),
        file,
        table: table.clone(),
        columns: info.columns.iter().filter(|c| !c.hidden).cloned().collect(),
        key: info.primary_key.clone(),
        given: given_columns(params)?,
        fold: dialect.column_key("A") == dialect.column_key("a"),
        nul_ok: dialect.literal("\0").is_ok(),
        same_key,
        scan_bytes: s.scan_bytes.unwrap_or(dbee_transfer::import::SCAN_BYTES),
    };
    let stop = Arc::new(crate::jobs::Stop::default());
    let progress = Arc::new(dbee_driver::transfer::Progress::new(None, None, None));
    let open = crate::transfers::side::open_side_connection(s, connection, dbee_driver::Purpose::Transfer, Arc::clone(&stop))?;
    let work = import_job(open, ask, Arc::clone(&stop), Arc::clone(&progress));
    let work = async move { work.await.map_err(|e| with_outcome(e, ROLLED_BACK)) };
    let imported = table.clone();
    let from = tab.map_or(crate::transfers::TransferFrom::Table(table), crate::transfers::TransferFrom::Tab);
    // The table has new rows and maybe a moved sequence: the catalog is read again, then its open
    // table tabs show the rows it has now (a tab with staged edits, or showing STRUCTURE, stays as
    // it is).
    let then = move |s: &mut Session| {
        let again = imported.clone();
        let reload = move |s: &mut Session| super::table::reload_tabs_of(s, connection, &again);
        if let Err(e) = super::connection::refresh_then(s, connection, reload) {
            log::info!("the catalog was not read again after an import: {}", e.code());
            super::table::reload_tabs_of(s, connection, &imported);
        }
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
    file: FileSettings,
    table: TableRef,
    columns: Vec<ColumnInfo>,
    key: Vec<String>,
    given: Vec<(String, Source)>,
    fold: bool,
    /// The engine stores a NUL in text.
    nul_ok: bool,
    same_key: Option<dbee_transfer::import::SameKey>,
    /// How far the import's own scan of the file reads ([`dbee_transfer::import::SCAN_BYTES`]).
    scan_bytes: u64,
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
    use dbee_transfer::import::{ImportPlan, SameKey as Same};
    let (path, kind, delimiter) = (ask.path.clone(), ask.file.kind, ask.file.delimiter);
    let (encoding, scan_bytes) = (ask.file.encoding, ask.scan_bytes);
    let read = crate::transfers::blocking(move || read_file_seeing(&path, kind, delimiter, PREVIEW_ROWS, encoding, scan_bytes, None)).await?;
    let read = read.map_err(|e| file_refused(&ask.path, &e))?;
    if let Some(e) = &read.error {
        return Err(file_refused(&ask.path, e));
    }
    let matching = match_columns(&read.columns, &ask.columns, &ask.given, ask.fold).map_err(|b| mapping_refused(&b))?;
    if let Some(column) = matching.twice_in_file.first() {
        let message = format!("The file has more than one column named {column}: give `columns` to say which one {column} takes.");
        return Err(TransferError::BadMapping { column: column.clone(), why: "ambiguousFileColumn".into() }.into_error(message));
    }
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
    let read_as = ReadAs { decimal: ask.file.decimal.unwrap_or(detected.decimal), dates: ask.file.dates.unwrap_or(detected.dates) };
    let plan = ImportPlan {
        create: None,
        path: ask.path.clone(),
        kind: ask.file.kind,
        delimiter: ask.file.delimiter.or((ask.file.kind == FileKind::Csv).then(|| detected.delimiter.byte())),
        encoding: read.encoding.encoding,
        read_as,
        table: ask.table.clone(),
        file_columns: read.columns.clone(),
        refuse_nul: !ask.nul_ok,
        columns: fed,
        key,
        same_key,
    };
    let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
    let outcome = rows_until_ended(&conn, &plan, &stop, &progress).await;
    drop(conn);
    let (counts, warnings) = outcome.map_err(|f| import_failed(&ask, f))?;
    let warnings: Vec<Json> = warnings
        .iter()
        .map(|w| {
            let c = &w.column;
            let message = if w.not_owned {
                format!("The import did not move the sequence that {c}'s default takes values from: {c} does not own it. Move it past the imported values (setval) before rows are added without {c}.")
            } else {
                format!("The sequence of {c} was not moved past the imported values: this user may not change it.")
            };
            json!({ "code": "sequenceNotAdvanced", "object": c, "message": message })
        })
        .collect();
    Ok(json!({
        "inserted": counts.inserted,
        "updated": counts.updated,
        "skipped": counts.skipped,
        "rows": counts.inserted.saturating_add(counts.updated).saturating_add(counts.skipped),
        "warnings": warnings,
    }))
}

/// [`dbee_transfer::import::import_rows`] on `conn` to its end. A stop marks the gate cancelled
/// and cancels the statement that runs (one waiting for a lock included); the import then rolls
/// back. A cancel request that reaches the server while no statement runs is lost, so it is sent
/// again after [`crate::jobs::CANCEL_AGAIN_AFTER`], then every [`crate::jobs::CANCEL_AGAIN_EVERY`],
/// until the import stops writing to roll back. Once the gate let the COMMIT start, nothing is
/// sent.
async fn rows_until_ended(
    conn: &Arc<dyn dbee_driver::Connection>,
    plan: &dbee_transfer::import::ImportPlan,
    stop: &crate::jobs::Stop,
    progress: &dbee_driver::transfer::Progress,
) -> Result<(dbee_transfer::import::Counts, Vec<dbee_transfer::import::SequenceLeft>), dbee_transfer::import::ImportFailed> {
    let gate = dbee_driver::ApplyGate::default();
    let canceller = conn.canceller();
    let mut run = std::pin::pin!(dbee_transfer::import::import_rows(conn, plan, &gate, progress));
    tokio::select! {
        r = &mut run => r,
        () = async {
            stop.stopped().await;
            let mut wait = crate::jobs::CANCEL_AGAIN_AFTER;
            while gate.cancel() {
                let _ = canceller.cancel().await;
                tokio::time::sleep(wait).await;
                wait = crate::jobs::CANCEL_AGAIN_EVERY;
            }
            std::future::pending::<()>().await
        } => Err(dbee_transfer::import::ImportFailed::Cancelled),
    }
}

/// An import that wrote nothing, as `table.import` answers it.
fn import_failed(ask: &ImportAsk, f: dbee_transfer::import::ImportFailed) -> EngineError {
    import_failed_of(&ask.table.display(), &ask.path, f, "")
}

/// An import into `table` from `path` that failed; `also`, when not empty, is said before the
/// closing "Nothing was imported.". Its data's `outcome` is `unknown` when the COMMIT's answer
/// was lost, else `rolledBack`.
fn import_failed_of(table: &str, path: &std::path::Path, f: dbee_transfer::import::ImportFailed, also: &str) -> EngineError {
    use dbee_transfer::import::ImportFailed as F;
    let e = match f {
        F::Read(e) => file_refused(path, &e),
        F::Value(p) | F::KeyMissing(p) => TransferError::BadValue { row: p.row, line: p.line, column: p.column.clone() }
            .into_error(format!("Row {}: {}: {}.{also} Nothing was imported.", p.row, p.column, p.message)),
        F::SameKey { row, line, key, first } => {
            let named: serde_json::Map<String, Json> = key.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            let words = key.iter().map(|(k, v)| format!("{k} {}", v.as_deref().unwrap_or("NULL"))).collect::<Vec<_>>().join(", ");
            let e = TransferError::SameKey { row, line: Some(line), key: Json::Object(named) };
            match first {
                Some((first_row, first_line)) => with_first_row(
                    e.into_error(format!(
                        "Rows {first_row} and {row} of the file (lines {first_line} and {line}) have the same {words}: keep one of them, or choose UPDATE or SKIP. Nothing was imported."
                    )),
                    first_row,
                    first_line,
                ),
                None => e.into_error(format!("Row {row}: {table} already has a row with {words}. Nothing was imported.")),
            }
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
            EngineError::Db { code: base.code(), message: format!("{at}{base}{also} Nothing was imported."), data }
        }
        F::Db(e) => db_failed(&e),
        F::NotDropped { first, .. } => import_failed_of(table, path, *first, also),
        F::Cancelled => crate::transfers::cancelled(),
        F::CommitUnknown(e) => {
            let base = db_failed(&e);
            let message = format!(
                "The connection failed while the import into {table} was committing ({base}): the rows may or may not be stored. Look at {table} before importing again."
            );
            with_outcome(EngineError::Db { code: base.code(), message, data: base.data() }, UNKNOWN)
        }
    };
    with_outcome(e, ROLLED_BACK)
}

/// `e`, a `sameKey` refusal, with `first: {row, line}` in its data: the file's earlier row of
/// the key.
fn with_first_row(e: EngineError, row: u64, line: u64) -> EngineError {
    match e {
        EngineError::Db { code, message, mut data } => {
            if let Some(o) = data.as_object_mut() {
                o.insert("first".into(), json!({ "row": row, "line": line }));
            }
            EngineError::Db { code, message, data }
        }
        other => other,
    }
}

/// `outcome` of a failed import: nothing was stored.
const ROLLED_BACK: &str = "rolledBack";
/// `outcome` of a failed import: the COMMIT's answer was lost, so the rows may or may not be stored.
const UNKNOWN: &str = "unknown";

/// `e` with `outcome` in its data, unless the data says one already.
fn with_outcome(e: EngineError, outcome: &str) -> EngineError {
    match e {
        EngineError::Db { code, message, mut data } => {
            if !data.is_object() {
                data = json!({});
            }
            if let Some(o) = data.as_object_mut() {
                o.entry("outcome").or_insert_with(|| json!(outcome));
            }
            EngineError::Db { code, message, data }
        }
        other => other,
    }
}

fn new_table_import(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let connection = needed_connection(s, params)?;
    if dialog_param(params)? {
        let schema = dialog_schema(s, params, connection)?;
        return Ok(open_tab(s, connection, ImportInto::NewTable { schema }));
    }
    // As for `table.import`: nothing is stored, the new table included, before the job starts.
    start_new_table_import(s, params, connection).map_err(|e| with_outcome(e, ROLLED_BACK))
}

/// `schema.importNewTable` past its dialog: the job started, or why it was not.
fn start_new_table_import(s: &mut Session, params: &Json, connection: ConnectionId) -> Result<Outcome, EngineError> {
    target(params, false)?;
    let path = needed_path(s, params, "path")?;
    let file = read_params(params, &path)?;
    new_columns_param(params)?;
    p::bool_or(params, "addId", false)?;
    let tab = named_tab(s, params, connection)?.map(Tab::id);
    let schema = dialog_schema(s, params, connection)?;
    let dialect = s.state.dialect(Which::Id(connection));
    let ask = NewAsk::of(params, dialect, &schema, &path, file)?;
    let name = ask.name.clone().unwrap_or_else(|| suggested_table_name(dialect, &path));
    if name.trim().is_empty() {
        return Err(bad("`table` must not be empty"));
    }
    // PostgreSQL stores a longer name cut (63 bytes) without a word; MySQL and MariaDB refuse one
    // over 64 characters. Either way the table would not be under the name the result gives.
    if dialect.name_with_suffix(&name, "") != name {
        let limit = if dialect == Dialect::Postgres {
            "PostgreSQL keeps at most 63 bytes of a name"
        } else {
            "MySQL and MariaDB take at most 64 characters in a name"
        };
        return Err(bad(format!("`table` is too long for the new table: {limit}")));
    }
    let catalog = super::table::catalog(s, Which::Id(connection))?;
    let same = |n: &str| if dialect == Dialect::MySql { n == name } else { ddl::name_key(dialect, n) == ddl::name_key(dialect, &name) };
    if let Some(there) = catalog.schemas.iter().filter(|sc| sc.name == schema).flat_map(|sc| &sc.tables).find(|t| same(&t.table.name)) {
        return Err(bad(format!("{} is already in {schema}: choose another name for the new table", there.table.name)));
    }
    if let Some(why) = crate::transfers::busy_reason(s, connection) {
        return Err(super::disabled(why));
    }
    still_previewed(params, &path)?;
    let ask = NewAsk { name: Some(name), scan_bytes: s.scan_bytes.unwrap_or(ask.scan_bytes), ..ask };
    let stop = Arc::new(crate::jobs::Stop::default());
    let progress = Arc::new(dbee_driver::transfer::Progress::new(None, None, None));
    let open = crate::transfers::side::open_side_connection(s, connection, dbee_driver::Purpose::Transfer, Arc::clone(&stop))?;
    let catalog: Arc<std::sync::Mutex<Option<dbee_core::Catalog>>> = Arc::default();
    let work = new_table_job(open, ask, Arc::clone(&stop), Arc::clone(&progress), Arc::clone(&catalog));
    let work = async move { work.await.map_err(|e| with_outcome(e, ROLLED_BACK)) };
    let from = tab.map_or(crate::transfers::TransferFrom::Schema(schema), crate::transfers::TransferFrom::Tab);
    let then = move |s: &mut Session| {
        // The catalog the job read after the table was made is the connection's when the result
        // arrives, so the table can be opened at once; without one it is read again.
        match catalog.lock().ok().and_then(|mut c| c.take()) {
            Some(read) => {
                if let Some(c) = s.state.connection_mut(Which::Id(connection)) {
                    c.catalog = Arc::new(read);
                }
            }
            None => {
                let _ = s.execute("schema.refresh", json!({ "connection": connection }));
            }
        }
    };
    let started = crate::transfers::Started { kind: crate::transfers::TransferKind::Import, connection, from, file: Some(path), stop, progress };
    let job = crate::transfers::start(s, "schema.importNewTable", started, |_| work, then);
    if let Some(Tab::Import(i)) = tab.and_then(|t| s.state.tab_mut(t)) {
        i.running = Some(job);
    }
    Ok(Outcome::Started(job))
}

/// What an import into a new table, or its preview, asks for: the file and how it is read, and
/// what the page changed of the suggestion.
#[derive(Clone, Debug)]
struct NewAsk {
    dialect: Dialect,
    schema: String,
    path: PathBuf,
    file: FileSettings,
    /// `table`: the table's name; `None` takes the suggested one.
    name: Option<String>,
    /// `newColumns`: `None` takes the suggested columns.
    columns: Option<Vec<NewColumn>>,
    /// `addId`: `None` adds the id when no column is the key.
    add_id: Option<bool>,
    /// How far the scan that checks the key reads ([`dbee_transfer::import::SCAN_BYTES`]).
    scan_bytes: u64,
}

impl NewAsk {
    fn of(params: &Json, dialect: Dialect, schema: &str, path: &std::path::Path, file: FileSettings) -> Result<NewAsk, EngineError> {
        let columns = match p::opt_array(params, "newColumns")? {
            None => None,
            Some(items) => Some(
                items
                    .iter()
                    .map(|c| {
                        let r#type = p::str(c, "type")?.to_owned();
                        if !ddl::is_choice(dialect, &r#type) {
                            return Err(bad(format!("`newColumns[].type` {:?} is not a type of this database's list (`typeChoices`)", r#type)));
                        }
                        Ok(NewColumn {
                            from: p::str(c, "from")?.to_owned(),
                            index: p::opt_usize(c, "index")?,
                            name: p::str(c, "name")?.to_owned(),
                            r#type,
                            key: p::bool_or(c, "key", false)?,
                            include: p::bool_or(c, "include", true)?,
                            problem: None,
                        })
                    })
                    .collect::<Result<Vec<_>, EngineError>>()?,
            ),
        };
        Ok(NewAsk {
            dialect,
            schema: schema.to_owned(),
            path: path.to_owned(),
            file,
            scan_bytes: dbee_transfer::import::SCAN_BYTES,
            name: p::opt_str(params, "table")?.map(str::to_owned),
            columns,
            add_id: params.get("addId").and_then(Json::as_bool),
        })
    }
}

/// The table name suggested for `path`: its name without the extension, cut to the engine's
/// limit; `imported` when that leaves nothing.
fn suggested_table_name(d: Dialect, path: &std::path::Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().trim().to_owned()).unwrap_or_default();
    let stem = d.name_with_suffix(&stem, "");
    if stem.trim().is_empty() { "imported".to_owned() } else { stem }
}

/// `base`, or it with `_2`, `_3`, … after it (cut to the engine's limit), the first that none of
/// `taken` is as the engine compares names.
fn free_name(d: Dialect, base: &str, taken: &[String]) -> String {
    let used = |n: &str| taken.iter().any(|t| ddl::name_key(d, t) == ddl::name_key(d, n));
    let mut name = d.name_with_suffix(base, "");
    let mut n = 1u32;
    while used(&name) {
        n = n.saturating_add(1);
        name = d.name_with_suffix(base, &format!("_{n}"));
    }
    name
}

/// The file read for a new table: the read, what each column holds, and how it was read.
struct NewRead {
    read: FileRead,
    scan: NewScan,
    detected: Formats,
    used: Formats,
}

/// Reads the file for a new table (on a blocking thread): first, when the caller did not say the
/// decimal mark and the date order, the file's start to guess them, then the scan with them.
async fn read_for_new_table(ask: &NewAsk, keep: usize) -> Result<NewRead, EngineError> {
    let (path, kind, delimiter) = (ask.path.clone(), ask.file.kind, ask.file.delimiter);
    let guessed = if ask.file.decimal.is_none() || ask.file.dates.is_none() {
        let encoding = ask.file.encoding;
        let first = crate::transfers::blocking(move || read_file(&path, kind, delimiter, keep, encoding)).await?;
        let first = first.map_err(|e| file_refused(&ask.path, &e))?;
        formats_of(&first.sniffed, first.bom, kind)
    } else {
        Formats::default()
    };
    let read_as =
        core_read_as(&Formats { decimal: ask.file.decimal.unwrap_or(guessed.decimal), dates: ask.file.dates.unwrap_or(guessed.dates), ..guessed });
    // The key columns the page chose, or (suggesting) the file's `id`.
    let check = match &ask.columns {
        Some(cols) => KeysToCheck { names: cols.iter().filter(|c| c.key && c.include).map(|c| c.from.clone()).collect(), id: false },
        None => KeysToCheck { names: Vec::new(), id: true },
    };
    let (path, d, scan_bytes, encoding) = (ask.path.clone(), ask.dialect, ask.scan_bytes, ask.file.encoding);
    let scanned =
        crate::transfers::blocking(move || scan_for_new_table(&path, kind, delimiter, keep, encoding, read_as, d, &check, scan_bytes)).await?;
    let (read, scan) = scanned.map_err(|e| file_refused(&ask.path, &e))?;
    let detected = formats_of(&read.sniffed, read.bom, kind);
    let mut used = detected.clone();
    if let Some(d) = ask.file.delimiter {
        used.delimiter = Some(char::from(d));
    }
    used.decimal = ask.file.decimal.unwrap_or(guessed.decimal);
    used.dates = ask.file.dates.unwrap_or(guessed.dates);
    Ok(NewRead { read, scan, detected, used })
}

/// The key and the column types dbee suggests for the file's columns, one per file column: the
/// file's first `id` whose values can be a key is the key (`None`: dbee adds its own).
fn suggested(d: Dialect, nr: &NewRead) -> (Option<usize>, Vec<String>) {
    let file = &nr.read.columns;
    let id_key = ddl::name_key(d, "id");
    let key = file.iter().enumerate().position(|(i, name)| {
        ddl::name_key(d, name) == id_key
            && nr.scan.keys.get(i).copied().flatten() == Some(KeyCheck::Unique)
            && nr.scan.guesses.get(i).is_some_and(|g| ddl::key_fits(d, g))
    });
    let guesses: Vec<(dbee_core::formats::infer::ColumnGuess, bool)> = (0..file.len())
        .map(|i| {
            let g = nr.scan.guesses.get(i).copied().unwrap_or(dbee_core::formats::infer::ColumnGuess {
                kind: dbee_core::formats::infer::Kind::Text,
                max_chars: 0,
                values: 0,
                nulls: 0,
                digits: Default::default(),
            });
            (g, key == Some(i))
        })
        .collect();
    (key, ddl::suggest(d, &guesses, nr.read.complete))
}

/// The new table the page shows: the suggestion from the file, or the page's columns, with each
/// included column's problem.
fn plan_new_table(ask: &NewAsk, nr: &NewRead) -> Result<NewTable, EngineError> {
    let d = ask.dialect;
    let file = &nr.read.columns;
    let id_key = ddl::name_key(d, "id");
    let (mut columns, add_id) = match &ask.columns {
        Some(given) => {
            let mut placed = given.clone();
            for c in &mut placed {
                c.index = Some(file_column_of(c, file)?);
            }
            let add_id = ask.add_id.unwrap_or_else(|| !given.iter().any(|c| c.key && c.include));
            (placed, add_id)
        }
        None => {
            let (key, types) = suggested(d, nr);
            let mut names: Vec<String> = Vec::new();
            for (i, header) in file.iter().enumerate() {
                let base = header.trim();
                let base = if base.is_empty() { format!("column_{}", i.saturating_add(1)) } else { base.to_owned() };
                let name = free_name(d, &base, &names);
                names.push(name);
            }
            let columns = file
                .iter()
                .zip(names)
                .zip(types)
                .enumerate()
                .map(|(i, ((from, name), r#type))| NewColumn {
                    from: from.clone(),
                    index: Some(i),
                    name,
                    r#type,
                    key: key == Some(i),
                    include: true,
                    problem: None,
                })
                .collect();
            (columns, key.is_none())
        }
    };
    let included: Vec<String> = columns.iter().filter(|c| c.include).map(|c| c.name.clone()).collect();
    let id_name = if included.iter().any(|n| ddl::name_key(d, n) == id_key) { free_name(d, "dbee_id", &included) } else { "id".to_owned() };
    // Each included column's own problem: a name met before (or the added id's), a key whose
    // values repeat or are missing.
    let mut seen: Vec<String> = if add_id { vec![ddl::name_key(d, &id_name)] } else { Vec::new() };
    for c in columns.iter_mut().filter(|c| c.include) {
        let k = ddl::name_key(d, &c.name);
        c.problem = if seen.contains(&k) {
            let how = match d {
                Dialect::Postgres => "",
                Dialect::MySql => ", as the database compares names (case does not count)",
                Dialect::Sqlite => ", as the database compares names (the case of A to Z does not count)",
            };
            Some(ColumnProblem { code: "nameTwice".into(), message: format!("Another column is named {}{how}.", c.name) })
        } else if c.key && !add_id {
            match c.index.and_then(|i| nr.scan.keys.get(i).copied().flatten()) {
                Some(KeyCheck::Twice { row }) => Some(ColumnProblem {
                    code: "keyNotUnique".into(),
                    message: format!("Row {row} repeats a value of {}: a key's values must all differ.", c.from),
                }),
                Some(KeyCheck::Empty { row }) => Some(ColumnProblem {
                    code: "keyNotUnique".into(),
                    message: format!("Row {row} has no value for {}: a key needs one in every row.", c.from),
                }),
                Some(KeyCheck::Unique) | None => None,
            }
        } else {
            None
        };
        seen.push(k);
    }
    Ok(NewTable {
        name: ask.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| suggested_table_name(d, &ask.path)),
        columns,
        add_id,
        id_name,
        type_choices: ddl::type_choices(d).iter().map(|t| (*t).to_owned()).collect(),
    })
}

/// The place in `file` of the file column `c` comes from: its `index` (whose column must be named
/// `from`, unless `from` is empty), else the one file column named `from`.
fn file_column_of(c: &NewColumn, file: &[String]) -> Result<usize, EngineError> {
    match c.index {
        Some(i) => match file.get(i) {
            Some(name) if c.from.is_empty() || *name == c.from => Ok(i),
            Some(name) => Err(bad(format!("`newColumns[].index` {i} is the file column {name:?}, not {:?}", c.from))),
            None => Err(bad(format!("`newColumns[].index`: the file has no column {i}"))),
        },
        None => {
            let mut hits = file.iter().enumerate().filter(|(_, f)| **f == c.from).map(|(i, _)| i);
            let first = hits.next().ok_or_else(|| bad(format!("`newColumns[].from`: the file has no column {:?}", c.from)))?;
            if hits.next().is_some() {
                return Err(bad(format!("`newColumns[].from`: the file has more than one column {:?}: give `index` to say which", c.from)));
            }
            Ok(first)
        }
    }
}

/// The included columns of `nt` as the engine's statements take them, each with its file column
/// (every column of `nt` has its `index`: [`plan_new_table`] gives it).
fn new_columns_of(d: Dialect, nt: &NewTable, file: &[String]) -> (Vec<ddl::NewColumn>, Vec<(ColumnInfo, usize)>) {
    let mut ddl_columns = Vec::new();
    let mut fed = Vec::new();
    for c in nt.columns.iter().filter(|c| c.include) {
        let Some(at) = c.index.filter(|i| *i < file.len()) else { continue };
        let column = ddl::NewColumn { name: c.name.clone(), type_sql: c.r#type.clone(), key: c.key && !nt.add_id };
        fed.push((ddl::column_info(d, &column), at));
        ddl_columns.push(column);
    }
    (ddl_columns, fed)
}

/// The job of `schema.importNewTable`: the file read and the table planned as the preview plans
/// it (a column's problem refuses the import, as `badMapping`), then the table made and filled in
/// one import ([`dbee_transfer::import::import_rows`]).
async fn new_table_job(
    open: impl std::future::Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    ask: NewAsk,
    stop: Arc<crate::jobs::Stop>,
    progress: Arc<dbee_driver::transfer::Progress>,
    catalog: Arc<std::sync::Mutex<Option<dbee_core::Catalog>>>,
) -> Result<Json, EngineError> {
    use dbee_transfer::import::{ImportPlan, SameKey as Same};
    let d = ask.dialect;
    let nr = read_for_new_table(&ask, PREVIEW_ROWS).await?;
    if let Some(e) = &nr.read.error {
        return Err(file_refused(&ask.path, e));
    }
    let nt = plan_new_table(&ask, &nr)?;
    if let Some(c) = nt.columns.iter().find(|c| c.include && c.name.trim().is_empty()) {
        return Err(bad(format!("the column from {:?} has no name", c.from)));
    }
    if let Some((c, p)) = nt.columns.iter().find_map(|c| c.problem.as_ref().map(|p| (c, p))) {
        return Err(TransferError::BadMapping { column: c.name.clone(), why: p.code.clone() }.into_error(p.message.clone()));
    }
    let (ddl_columns, fed) = new_columns_of(d, &nt, &nr.read.columns);
    if fed.is_empty() {
        return Err(TransferError::NoColumns { file_columns: nr.read.columns.clone() }.into_error("No column of the file is included.".to_owned()));
    }
    let table = TableRef { schema: ask.schema.clone(), name: nt.name.clone() };
    let create = ddl::create_table(d, &table, &ddl_columns, nt.add_id.then_some(nt.id_name.as_str()))
        .map_err(|e| bad(format!("the new table cannot be written as SQL: {e}")))?;
    let key: Vec<usize> = if nt.add_id { Vec::new() } else { ddl_columns.iter().enumerate().filter(|(_, c)| c.key).map(|(i, _)| i).collect() };
    let plan = ImportPlan {
        create: Some(create),
        path: ask.path.clone(),
        kind: ask.file.kind,
        delimiter: ask.file.delimiter.or((ask.file.kind == FileKind::Csv).then(|| nr.read.sniffed.delimiter.byte())),
        encoding: nr.read.encoding.encoding,
        read_as: core_read_as(&nr.used),
        table: table.clone(),
        file_columns: nr.read.columns.clone(),
        refuse_nul: d.literal("\0").is_err(),
        columns: fed,
        key,
        same_key: Same::Stop,
    };
    let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
    let outcome = rows_until_ended(&conn, &plan, &stop, &progress).await;
    // A failed column whose type is the one dbee suggested from a scan that did not read the
    // whole file.
    let partial = !nr.read.complete;
    let (_, suggestion) = suggested(d, &nr);
    let was_suggested = |name: &str| {
        nt.columns
            .iter()
            .find(|c| c.include && c.name == name)
            .is_some_and(|c| c.index.and_then(|i| suggestion.get(i)).is_some_and(|s| s.eq_ignore_ascii_case(&c.r#type)))
    };
    let (counts, _) = outcome.map_err(|f| {
        let also = failed_column(&f).filter(|c| partial && was_suggested(c)).map(|c| from_first_part(&c)).unwrap_or_default();
        new_table_failed(&table, &ask.path, f, &also)
    })?;
    // The catalog with the new table, read on this connection (a failed read leaves it to a refresh).
    if let Ok(Ok(read)) = tokio::time::timeout(CATALOG_READ, conn.load_catalog()).await
        && let Ok(mut slot) = catalog.lock()
    {
        *slot = Some(read);
    }
    drop(conn);
    Ok(json!({
        "table": table.name,
        "schema": table.schema,
        "inserted": counts.inserted,
        "updated": 0,
        "skipped": 0,
        "rows": counts.inserted,
        "warnings": [],
    }))
}

/// The longest the job of an import into a new table reads the catalog after it.
const CATALOG_READ: std::time::Duration = std::time::Duration::from_secs(30);

/// The column whose type a failed import puts in doubt: one with a value its type does not take.
fn failed_column(f: &dbee_transfer::import::ImportFailed) -> Option<String> {
    use dbee_transfer::import::ImportFailed as F;
    match f {
        F::Value(p) => Some(p.column.clone()),
        F::Server { column, .. } => column.clone(),
        F::NotDropped { first, .. } => failed_column(first),
        _ => None,
    }
}

/// What a failure at a value of `column` of a new table says when its types were suggested from
/// the part of the file the scan read, which was not all of it.
fn from_first_part(column: &str) -> String {
    format!(
        " dbee read only the first part of the file to suggest the type of column {column}: give it a type every value of the file fits (text takes any) and import again."
    )
}

/// An import into a new table that failed, as `schema.importNewTable` answers it: the table is
/// not there (rolled back, or dropped again), unless it could not be dropped, which the message
/// says and `data.leftTable` (`{schema, name}`) names. When the COMMIT's answer was lost, the
/// table and its rows may be there: `data.leftTable` names it too, with `outcome: "unknown"`.
/// `also`, when not empty, is said before the closing "Nothing was imported.".
fn new_table_failed(table: &TableRef, path: &std::path::Path, f: dbee_transfer::import::ImportFailed, also: &str) -> EngineError {
    use dbee_transfer::import::ImportFailed as F;
    let left = json!({ "schema": table.schema, "name": table.name });
    let e = match f {
        F::SameKey { row, line, key, first } => {
            let named: serde_json::Map<String, Json> = key.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            let words = key.iter().map(|(k, v)| format!("{k} {}", v.as_deref().unwrap_or("NULL"))).collect::<Vec<_>>().join(", ");
            let e = TransferError::SameKey { row, line: Some(line), key: Json::Object(named) };
            match first {
                Some((first_row, first_line)) => with_first_row(
                    e.into_error(format!(
                        "Rows {first_row} and {row} of the file (lines {first_line} and {line}) have the same {words}, and a key's values must all differ. No table was made."
                    )),
                    first_row,
                    first_line,
                ),
                None => e.into_error(format!("Row {row}: an earlier row has {words} too, and a key's values must all differ. No table was made.")),
            }
        }
        F::NotDropped { first, error } => {
            let base = new_table_failed(table, path, *first, also);
            // A cancel's "nothing was written or changed" is untrue of the table left behind.
            let said = base.to_string().replace("; nothing was written or changed.", ".");
            let message = format!("{said} The new table {} could not be dropped again ({error}): drop it by hand.", table.display());
            let mut data = base.data();
            if !data.is_object() {
                data = json!({});
            }
            if let Some(o) = data.as_object_mut() {
                o.insert("leftTable".into(), left);
            }
            EngineError::Db { code: base.code(), message, data }
        }
        F::CommitUnknown(e) => {
            let base = db_failed(&e);
            let name = table.display();
            let message = format!(
                "The connection failed while the import into the new table {name} was committing ({base}): the table and its rows may or may not be stored. Look for {name} before importing again."
            );
            let mut data = base.data();
            if !data.is_object() {
                data = json!({});
            }
            if let Some(o) = data.as_object_mut() {
                o.insert("leftTable".into(), left);
            }
            with_outcome(EngineError::Db { code: base.code(), message, data }, UNKNOWN)
        }
        other => import_failed_of(&table.display(), path, other, also),
    };
    with_outcome(e, ROLLED_BACK)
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
    match takes_no_rows(info.kind) {
        None => Ok(table),
        Some(what) => Err(bad(format!("`{}` is {what}: rows cannot be imported into it", table.display()))),
    }
}

/// What a relation of `kind` is when rows cannot be imported into it; `None` for a table.
fn takes_no_rows(kind: RelKind) -> Option<&'static str> {
    match kind {
        RelKind::Table | RelKind::PartitionedTable => None,
        RelKind::View => Some("a view"),
        RelKind::MaterializedView => Some("a materialized view"),
        RelKind::ForeignTable => Some("a foreign table"),
    }
}

/// Why rows cannot be imported into `info` (`orders_v is a view`), `None` when they can.
/// `table.import` refuses such a relation; a window asks before it offers the import on one.
pub fn import_refused(info: &TableInfo) -> Option<String> {
    takes_no_rows(info.kind).map(|what| format!("{} is {what}", info.table.name))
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
    ReadAs { decimal: f.decimal, dates: f.dates }
}

fn formats_of(s: &Sniffed, bom: bool, kind: FileKind) -> Formats {
    Formats {
        delimiter: (kind == FileKind::Csv).then(|| char::from(s.delimiter.byte())),
        decimal: s.decimal,
        dates: s.dates,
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
    file: FileSettings,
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
    let file = read_params(params, &path)?;
    columns_param(params)?;
    new_columns_param(params)?;
    p::bool_or(params, "addId", false)?;
    let keep = p::opt_usize(params, "rows")?.unwrap_or(PREVIEW_ROWS);
    if keep == 0 || keep > PREVIEW_MAX_ROWS {
        return Err(bad(format!("`rows` must be 1 to {PREVIEW_MAX_ROWS}")));
    }
    let import = import_tab(s, tab)?.clone();
    let table = match &import.into {
        ImportInto::Table(t) => t,
        ImportInto::NewTable { schema } => {
            let dialect = s.state.dialect(Which::Id(import.connection));
            let ask = NewAsk::of(params, dialect, schema, &path, file)?;
            // The preview scans as far as its import does.
            let ask = NewAsk { scan_bytes: s.scan_bytes.unwrap_or(ask.scan_bytes), ..ask };
            return new_table_preview(s, tab, import.connection, ask, keep);
        }
    };
    let catalog = super::table::catalog(s, Which::Id(import.connection))?;
    let info = super::table::lookup(&catalog, table)?;
    let key = (!info.primary_key.is_empty()).then(|| info.primary_key.clone());
    let dialect = s.state.dialect(Which::Id(import.connection));
    let seq = PREVIEW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed).saturating_add(1);
    let plan = PreviewPlan {
        seq,
        path,
        file,
        keep,
        table: table.clone(),
        columns: info.columns.iter().filter(|c| !c.hidden).cloned().collect(),
        key,
        given: given_columns(params)?,
        fold: dialect.column_key("A") == dialect.column_key("a"),
    };
    let stop = Arc::new(crate::jobs::Stop::default());
    let open = crate::transfers::side::open_side_connection(s, import.connection, dbee_driver::Purpose::Transfer, Arc::clone(&stop))?;
    Ok(spawn_preview(s, tab, seq, stop, preview_job(open, plan)))
}

/// The preview's job: the file read on a blocking thread, matched, converted, and its first rows
/// stored in a temporary table on a side connection of its own, which the job drops at its end.
async fn preview_job(
    open: impl std::future::Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    plan: PreviewPlan,
) -> Result<ImportDraft, EngineError> {
    let stamp = file_stamp(&plan.path);
    let (path, kind, delimiter, keep, encoding) = (plan.path.clone(), plan.file.kind, plan.file.delimiter, plan.keep, plan.file.encoding);
    let read = crate::transfers::blocking(move || read_file(&path, kind, delimiter, keep, encoding)).await?;
    let read = read.map_err(|e| file_refused(&plan.path, &e))?;
    let bytes = std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0);
    let detected = formats_of(&read.sniffed, read.bom, kind);
    let mut used = detected.clone();
    if let Some(d) = plan.file.delimiter {
        used.delimiter = Some(char::from(d));
    }
    if let Some(d) = plan.file.decimal {
        used.decimal = d;
    }
    if let Some(d) = plan.file.dates {
        used.dates = d;
    }
    let matching = match_columns(&read.columns, &plan.columns, &plan.given, plan.fold).map_err(|b| mapping_refused(&b))?;
    let encoding = encoding_found(&read);
    // The columns that take a value from the file, with where it comes from.
    let fed: Vec<(&ColumnInfo, usize)> = plan.columns.iter().zip(&matching.applied).filter_map(|(c, (_, from))| from.map(|f| (c, f))).collect();
    let (values, converted_problems) = converted(&read.rows, &fed, core_read_as(&used), plan.file.kind != FileKind::Csv);
    let mut problems = first_problems(&read, converted_problems);
    let mut stored_rows: Vec<Vec<Option<String>>> = vec![Vec::new(); values.len()];
    if !fed.is_empty() && !values.is_empty() {
        let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
        let fed_columns: Vec<&ColumnInfo> = fed.iter().map(|(c, _)| *c).collect();
        let stored = preview_on(&conn, &plan.table, &fed_columns, &values).await.map_err(|e| db_failed(&e))?;
        drop(conn);
        add_refused(&mut problems, stored.refused, &read);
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
    Ok(ImportDraft {
        stamp,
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
        file_columns: file_columns(&read),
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
        twice_in_file: matching.twice_in_file,
        encoding,
        encodings: encodings(),
        scan: Scan { records: Some(read.records), complete: read.complete && read.error.is_none(), problems },
        key: plan.key,
        same_key: None,
        new_table: None,
        rows,
    })
}

/// `import.preview` on a new-table tab: its job, which stores the draft on the tab as the
/// preview into a table does.
fn new_table_preview(s: &mut Session, tab: TabId, connection: ConnectionId, ask: NewAsk, keep: usize) -> Result<Outcome, EngineError> {
    let seq = PREVIEW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed).saturating_add(1);
    let stop = Arc::new(crate::jobs::Stop::default());
    let open = crate::transfers::side::open_side_connection(s, connection, dbee_driver::Purpose::Transfer, Arc::clone(&stop))?;
    Ok(spawn_preview(s, tab, seq, stop, new_preview_job(open, ask, seq, keep)))
}

/// The preview of a new table: the file read and scanned, the table planned, and the first rows
/// converted for the chosen types and stored in a temporary table of those types on a side
/// connection (left out while a column's name is met twice or empty: the server would refuse the
/// table). `rows` hold one value per file column, as stored; NULL for a column left out.
async fn new_preview_job(
    open: impl std::future::Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    ask: NewAsk,
    seq: u64,
    keep: usize,
) -> Result<ImportDraft, EngineError> {
    let d = ask.dialect;
    let stamp = file_stamp(&ask.path);
    let nr = read_for_new_table(&ask, keep).await?;
    let nt = plan_new_table(&ask, &nr)?;
    let bytes = std::fs::metadata(&ask.path).map(|m| m.len()).unwrap_or(0);
    let encoding = encoding_found(&nr.read);
    let (ddl_columns, fed) = new_columns_of(d, &nt, &nr.read.columns);
    let fed_refs: Vec<(&ColumnInfo, usize)> = fed.iter().map(|(c, i)| (c, *i)).collect();
    let (values, converted_problems) = converted(&nr.read.rows, &fed_refs, core_read_as(&nr.used), ask.file.kind != FileKind::Csv);
    let mut problems = first_problems(&nr.read, converted_problems);
    let can_make =
        nt.columns.iter().filter(|c| c.include).all(|c| !c.name.trim().is_empty() && c.problem.as_ref().is_none_or(|p| p.code != "nameTwice"));
    let mut stored_rows = values.clone();
    if can_make && !fed.is_empty() && !values.is_empty() {
        let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
        let columns: Vec<&ColumnInfo> = fed.iter().map(|(c, _)| c).collect();
        let stored = preview_new_on(&conn, &ask.schema, &ddl_columns, &columns, &values).await.map_err(|e| db_failed(&e))?;
        drop(conn);
        add_refused(&mut problems, stored.refused, &nr.read);
        stored_rows = stored.rows;
    }
    problems.sort_by_key(|p| p.row);
    problems.truncate(dbee_transfer::import::MAX_PROBLEMS);
    let width = nr.read.columns.len();
    let rows = stored_rows
        .into_iter()
        .map(|stored| {
            let mut row: Vec<Option<String>> = vec![None; width];
            for ((_, at), v) in fed.iter().zip(stored) {
                if let Some(slot) = row.get_mut(*at)
                    && slot.is_none()
                {
                    *slot = v;
                }
            }
            row
        })
        .collect();
    Ok(ImportDraft {
        stamp,
        seq,
        path: ask.path.clone(),
        bytes,
        format: match ask.file.kind {
            FileKind::Csv => FileFormat::Csv,
            FileKind::Json => FileFormat::Json,
            FileKind::Jsonl => FileFormat::Jsonl,
        },
        detected: nr.detected.clone(),
        used: nr.used.clone(),
        file_columns: file_columns(&nr.read),
        encoding,
        encodings: encodings(),
        scan: Scan { records: Some(nr.read.records), complete: nr.read.complete && nr.read.error.is_none(), problems },
        new_table: Some(nt),
        rows,
        ..ImportDraft::default()
    })
}

/// `import.preview`'s job on a side connection of its own, held by the tab; its draft is stored on
/// the tab when it is still the tab's newest preview (`seq`).
fn spawn_preview(
    s: &mut Session,
    tab: TabId,
    seq: u64,
    stop: Arc<crate::jobs::Stop>,
    work: impl std::future::Future<Output = Result<ImportDraft, EngineError>> + Send + 'static,
) -> Outcome {
    let stopped = Arc::clone(&stop);
    let job = s.spawn_stoppable_job("import.preview", stop, async move {
        // A stop drops the preview where it is: its side connection goes with it, and the server
        // ends the transaction that held the temporary table.
        let r = tokio::select! {
            r = work => r,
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
    Outcome::Started(job)
}

/// A preview's problems before its rows are stored: the read's error (unless it is one the
/// draft's `encoding` tells of, [`stops_utf8`]), then the values that could not be converted.
fn first_problems(read: &FileRead, unconverted: Vec<dbee_transfer::import::Problem>) -> Vec<CellProblem> {
    let mut problems = Vec::new();
    if let Some(e) = &read.error
        && !stops_utf8(&e.kind)
    {
        problems.push(CellProblem {
            row: e.row.unwrap_or(read.records.saturating_add(1)),
            line: Some(e.line),
            byte: Some(e.byte),
            column: String::new(),
            message: e.what(),
            cut: Cut::of(&e.kind),
        });
    }
    problems.extend(unconverted.into_iter().map(|p| CellProblem {
        row: p.row,
        line: p.line,
        byte: None,
        column: p.column,
        message: p.message,
        cut: None,
    }));
    problems
}

/// The rows of `read` the server refused in a preview's temporary table, added to `problems` while
/// they hold fewer than [`dbee_transfer::import::MAX_PROBLEMS`].
fn add_refused(problems: &mut Vec<CellProblem>, refused: Vec<(usize, Option<String>, String)>, read: &FileRead) {
    for (i, column, message) in refused {
        if let Some((row, line, _)) = read.rows.get(i)
            && problems.len() < dbee_transfer::import::MAX_PROBLEMS
        {
            problems.push(CellProblem { row: *row, line: Some(*line), byte: None, column: column.unwrap_or_default(), message, cut: None });
        }
    }
}

/// The file's columns as a draft gives them, each with its value in the first row read.
fn file_columns(read: &FileRead) -> Vec<FileColumn> {
    let first = read.rows.first().map(|(_, _, v)| v.clone()).unwrap_or_default();
    read.columns
        .iter()
        .enumerate()
        .map(|(index, name)| FileColumn { index, name: name.clone(), example: first.get(index).and_then(|v| v.text()).map(str::to_owned) })
        .collect()
}

/// The file at `path` as the system describes it: its device and inode, its length, and when its
/// content and its entry last changed; `None` when it cannot be read. Another file put in its
/// place, or a write to it, gives another stamp. Read from the file's metadata only, never its
/// bytes: a rewrite in place
/// to the same length within one tick of the file system's clock keeps the stamp.
fn file_stamp(path: &std::path::Path) -> Option<String> {
    std::fs::metadata(path).ok().map(|m| stamp_of(&m))
}

#[cfg(unix)]
fn stamp_of(m: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}:{}:{}:{}.{}:{}.{}", m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
}

#[cfg(not(unix))]
fn stamp_of(m: &std::fs::Metadata) -> String {
    let at = |t: std::io::Result<std::time::SystemTime>| t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos());
    format!("{}:{:?}:{:?}", m.len(), at(m.modified()), at(m.created()))
}

/// With `stamp` (a preview's), the file at `path` must still be the one previewed:
/// `fileChanged` when it is not.
fn still_previewed(params: &Json, path: &std::path::Path) -> Result<(), EngineError> {
    match p::opt_str(params, "stamp")? {
        Some(stamp) if file_stamp(path).as_deref() != Some(stamp) => {
            Err(TransferError::FileChanged { path: path.to_owned() }.into_error("The file changed since it was previewed. Look at it again."))
        }
        _ => Ok(()),
    }
}

/// A file the preview cannot read at all: `file` when it cannot be opened, else `badFile`.
fn file_refused(path: &std::path::Path, e: &ReadError) -> EngineError {
    match &e.kind {
        dbee_core::formats::read::ReadErrorKind::Io(os) => {
            TransferError::File { path: path.to_owned(), os: os.clone() }.into_error(format!("The file cannot be opened: {os}."))
        }
        _ => TransferError::BadFile { path: path.to_owned(), row: e.row, line: Some(e.line), message: e.to_string(), cut: Cut::of(&e.kind) }
            .into_error(format!("The file cannot be read: {e}.")),
    }
}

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

#[cfg(test)]
mod new_table_tests {
    use super::*;
    use dbee_transfer::import::{ImportFailed, Problem};

    /// A failed import whose new table could not be dropped again names that table in its data,
    /// and its message never says that nothing was written.
    #[test]
    fn a_new_table_not_dropped_again_is_named_in_the_data() {
        let table = TableRef { schema: "app".into(), name: "prices".into() };
        let path = std::path::Path::new("/tmp/prices.csv");
        let first = ImportFailed::Value(Problem { row: 3, line: Some(4), column: "price".into(), message: "\"x\" is not a number".into() });
        for first in [first, ImportFailed::Cancelled] {
            let f = ImportFailed::NotDropped { first: Box::new(first), error: dbee_driver::DbError::Other("lost".into()) };
            let e = new_table_failed(&table, path, f, "");
            assert_eq!(e.data()["leftTable"], json!({ "schema": "app", "name": "prices" }), "{e}");
            assert!(!e.to_string().contains("nothing was written"), "{e}");
        }
        let e = new_table_failed(&table, path, ImportFailed::Cancelled, "");
        assert!(e.data().get("leftTable").is_none(), "{e}");
    }
}

#[cfg(test)]
mod job_tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use dbee_core::{Catalog, ResultSet};
    use dbee_driver::{ApplyError, ApplyGate, BoxFuture, Cancel, Connection, DbError, DbFuture, Limits, ServerInfo, TransactionState};
    use dbee_transfer::import::{ImportFailed, ImportPlan, SameKey};

    use super::*;
    use crate::jobs::Stop;
    use crate::turns::tests::Quick;

    /// How [`Script`] answers a statement.
    enum Answer {
        /// An empty result.
        Done,
        /// This error.
        Fails(DbError),
        /// The stop is set as the statement starts. The statement ends `Cancelled` once this many
        /// cancel requests reached the connection: the ones before are lost, as a server loses a
        /// request that comes while no statement runs.
        StopsAfterCancels(usize),
        /// The stop is set as the statement starts; the statement ends with an empty result once the
        /// first cancel request came, which therefore stops nothing.
        StopsThenEnds,
        /// The stop is set as the statement starts; once the first cancel request came, the
        /// statement fails with the server's interrupt ([`interrupt`]), as a server answers it.
        Interrupted,
        /// An empty result after this long.
        Takes(Duration),
    }

    /// A connection that runs no SQL: it keeps each statement, answers it as `answer` says, and
    /// counts the cancel requests sent to it, also those that came while each statement ran.
    struct Script {
        quick: Quick,
        dialect: Dialect,
        ran: Mutex<Vec<String>>,
        met: Mutex<Vec<(String, usize)>>,
        stop: Arc<Stop>,
        answer: fn(&str) -> Answer,
    }

    impl Script {
        fn new(dialect: Dialect, stop: &Arc<Stop>, answer: fn(&str) -> Answer) -> Arc<Script> {
            Arc::new(Script { quick: Quick::default(), dialect, ran: Mutex::default(), met: Mutex::default(), stop: Arc::clone(stop), answer })
        }

        fn ran(&self) -> Vec<String> {
            self.ran.lock().map(|r| r.clone()).unwrap_or_default()
        }

        /// Each statement that ended, with the cancel requests that came while it ran.
        fn met(&self) -> Vec<(String, usize)> {
            self.met.lock().map(|m| m.clone()).unwrap_or_default()
        }

        async fn until_cancels(&self, n: usize) {
            while self.quick.cancels() < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    impl Connection for Script {
        fn info(&self) -> &ServerInfo {
            self.quick.info()
        }
        fn dialect(&self) -> Dialect {
            self.dialect
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn canceller(&self) -> Arc<dyn Cancel> {
            self.quick.canceller()
        }
        fn run<'a>(&'a self, sql: &'a str, _: Limits) -> DbFuture<'a, ResultSet> {
            Box::pin(async move {
                if let Ok(mut ran) = self.ran.lock() {
                    ran.push(sql.to_owned());
                }
                let before = self.quick.cancels();
                let answer = match (self.answer)(sql) {
                    Answer::Done => Ok(ResultSet::default()),
                    Answer::Fails(e) => Err(e),
                    Answer::StopsAfterCancels(n) => {
                        let _ = self.stop.stop();
                        self.until_cancels(n).await;
                        Err(DbError::Cancelled)
                    }
                    Answer::StopsThenEnds => {
                        let _ = self.stop.stop();
                        self.until_cancels(1).await;
                        Ok(ResultSet::default())
                    }
                    Answer::Interrupted => {
                        let _ = self.stop.stop();
                        self.until_cancels(1).await;
                        Err(interrupt())
                    }
                    Answer::Takes(d) => {
                        tokio::time::sleep(d).await;
                        Ok(ResultSet::default())
                    }
                };
                if let Ok(mut met) = self.met.lock() {
                    met.push((sql.to_owned(), self.quick.cancels().saturating_sub(before)));
                }
                answer
            })
        }
        fn run_untyped<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet> {
            self.run(sql, limits)
        }
        fn scalar_u64<'a>(&'a self, _: &'a str) -> DbFuture<'a, u64> {
            Box::pin(async { Err(DbError::Other("not in this test".into())) })
        }
        fn load_catalog(&self) -> DbFuture<'_, Catalog> {
            Box::pin(async { Ok(Catalog::default()) })
        }
        fn apply<'a>(&'a self, _: &'a [String], _: &'a ApplyGate) -> BoxFuture<'a, Result<u64, ApplyError>> {
            Box::pin(async { Err(ApplyError { index: 0, error: DbError::Other("not in this test".into()) }) })
        }
        fn transaction(&self) -> BoxFuture<'_, TransactionState> {
            Box::pin(async { TransactionState::Idle })
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    fn text(name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            type_sql: "text".into(),
            base_type: "text".into(),
            class: dbee_core::TypeClass::Text,
            not_null: false,
            has_default: false,
            generated: dbee_core::Generated::No,
            hidden: false,
            type_label: String::new(),
            operators: dbee_core::Operators::Unnamed,
        }
    }

    fn table() -> TableRef {
        TableRef { schema: "app".into(), name: "notes".into() }
    }

    /// `code,note` with two rows, in a folder of its own kept while the test runs.
    fn csv() -> (dbee_testkit::TempHome, PathBuf) {
        let dir = dbee_testkit::temp_home(None, None);
        let path = dir.home.join("notes.csv");
        std::fs::write(&path, "code,note\nA1,a\nB2,b\n").unwrap();
        (dir, path)
    }

    /// The import of [`csv`] into `app.notes (code, note)`, `code` its key when `keyed`.
    fn plan(path: &std::path::Path, keyed: bool, create: Option<&str>) -> ImportPlan {
        ImportPlan {
            create: create.map(str::to_owned),
            path: path.to_owned(),
            kind: FileKind::Csv,
            delimiter: Some(b','),
            encoding: Encoding::Utf8,
            read_as: ReadAs::default(),
            table: table(),
            file_columns: vec!["code".into(), "note".into()],
            refuse_nul: false,
            columns: vec![(text("code"), 0), (text("note"), 1)],
            key: if keyed { vec![0] } else { Vec::new() },
            same_key: if keyed { SameKey::Update } else { SameKey::Stop },
        }
    }

    fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    /// The import of [`csv`] through `table.import`'s job on `conn`.
    fn job(conn: &Arc<Script>, path: &std::path::Path, stop: &Arc<Stop>) -> Result<Json, EngineError> {
        job_into(conn, path, stop, vec![text("code"), text("note")])
    }

    /// [`job`] into a table of `columns`.
    fn job_into(conn: &Arc<Script>, path: &std::path::Path, stop: &Arc<Stop>, columns: Vec<ColumnInfo>) -> Result<Json, EngineError> {
        let ask = ImportAsk {
            path: path.to_owned(),
            file: FileSettings { kind: FileKind::Csv, delimiter: None, decimal: None, dates: None, encoding: None },
            table: table(),
            columns,
            key: Vec::new(),
            given: Vec::new(),
            fold: false,
            nul_ok: true,
            same_key: None,
            scan_bytes: dbee_transfer::import::SCAN_BYTES,
        };
        let conn: Arc<dyn Connection> = Arc::clone(conn) as Arc<dyn Connection>;
        let open = async move { Ok::<_, crate::transfers::side::SideError>(conn) };
        let progress = Arc::new(dbee_driver::transfer::Progress::new(None, None, None));
        block_on(import_job(open, ask, Arc::clone(stop), progress))
    }

    /// The import of [`csv`] into a new table `app.notes` through `schema.importNewTable`'s job on
    /// `conn`, a MySQL connection.
    fn new_job(conn: &Arc<Script>, path: &std::path::Path, stop: &Arc<Stop>) -> Result<Json, EngineError> {
        let ask = NewAsk {
            dialect: Dialect::MySql,
            schema: "app".into(),
            path: path.to_owned(),
            file: FileSettings { kind: FileKind::Csv, delimiter: None, decimal: None, dates: None, encoding: None },
            name: Some("notes".into()),
            columns: None,
            add_id: None,
            scan_bytes: dbee_transfer::import::SCAN_BYTES,
        };
        let conn: Arc<dyn Connection> = Arc::clone(conn) as Arc<dyn Connection>;
        let open = async move { Ok::<_, crate::transfers::side::SideError>(conn) };
        let progress = Arc::new(dbee_driver::transfer::Progress::new(None, None, None));
        block_on(new_table_job(open, ask, Arc::clone(stop), progress, Arc::new(Mutex::new(None))))
    }

    /// The server's answer to a statement a cancel request reached: Postgres's 57014.
    fn interrupt() -> DbError {
        DbError::Server(Box::new(dbee_driver::ServerError {
            code: "57014".into(),
            code_label: Some("SQLSTATE"),
            message: "canceling statement due to user request".into(),
            detail: None,
            hint: None,
            position: None,
            meaning: Some(dbee_driver::Meaning::Interrupted),
        }))
    }

    /// [`Answer::Interrupted`] for a statement that holds `at`, [`Answer::Done`] for any other.
    fn interrupts(at: &str, sql: &str) -> Answer {
        if sql.contains(at) { Answer::Interrupted } else { Answer::Done }
    }

    fn server_error() -> DbError {
        DbError::Server(Box::new(dbee_driver::ServerError {
            code: "40001".into(),
            code_label: None,
            message: "could not serialize access".into(),
            detail: None,
            hint: None,
            position: None,
            meaning: None,
        }))
    }

    /// A COMMIT whose answer was lost may have stored the rows: the failure says so, with
    /// `outcome: "unknown"`. A COMMIT the server refused, and a statement lost before it, stored
    /// nothing: `outcome: "rolledBack"`.
    #[test]
    fn a_commit_whose_answer_was_lost_says_the_rows_may_be_stored() {
        let (_dir, path) = csv();
        let stop = Arc::new(Stop::default());
        let conn = Script::new(Dialect::Postgres, &stop, |sql| if sql == "COMMIT" { Answer::Fails(DbError::ConnectionLost) } else { Answer::Done });
        let e = job(&conn, &path, &stop).unwrap_err();
        assert_eq!(e.data()["outcome"], "unknown", "{e} {}", e.data());
        assert!(e.to_string().contains("may or may not"), "{e}");
        assert!(e.to_string().contains("app.notes"), "{e}");
        assert!(!e.to_string().contains("Nothing was imported"), "{e}");
        let conn = Script::new(Dialect::Postgres, &stop, |sql| if sql == "COMMIT" { Answer::Fails(server_error()) } else { Answer::Done });
        let e = job(&conn, &path, &stop).unwrap_err();
        assert_eq!(e.data()["outcome"], "rolledBack", "{e} {}", e.data());
        let conn =
            Script::new(
                Dialect::Postgres,
                &stop,
                |sql| if sql.starts_with("INSERT") { Answer::Fails(DbError::ConnectionLost) } else { Answer::Done },
            );
        let e = job(&conn, &path, &stop).unwrap_err();
        assert_eq!(e.data()["outcome"], "rolledBack", "{e} {}", e.data());
    }

    /// On MySQL a new table's CREATE commits on its own. When the answer to the rows' COMMIT is
    /// lost, the table may hold them: it is not dropped, and the failure names it.
    #[test]
    fn a_new_table_whose_commit_answer_was_lost_is_kept_and_named() {
        let (_dir, path) = csv();
        let stop = Arc::new(Stop::default());
        let conn = Script::new(Dialect::MySql, &stop, |sql| if sql == "COMMIT" { Answer::Fails(DbError::ConnectionLost) } else { Answer::Done });
        let dyn_conn: Arc<dyn Connection> = Arc::clone(&conn) as Arc<dyn Connection>;
        let progress = dbee_driver::transfer::Progress::new(None, None, None);
        let plan = plan(&path, false, Some("CREATE TABLE `app`.`notes` (`code` text, `note` text)"));
        let f = block_on(rows_until_ended(&dyn_conn, &plan, &stop, &progress)).unwrap_err();
        assert!(!conn.ran().iter().any(|s| s.starts_with("DROP")), "{:?}", conn.ran());
        let e = new_table_failed(&table(), &path, f, "");
        assert_eq!(e.data()["outcome"], "unknown", "{e} {}", e.data());
        assert_eq!(e.data()["leftTable"], json!({ "schema": "app", "name": "notes" }), "{e}");
        assert!(e.to_string().contains("may or may not"), "{e}");
        assert!(!e.to_string().contains("Nothing was imported"), "{e}");
    }

    /// A cancel request the server lost (it came while no statement ran) is sent again while the
    /// import has not ended: an INSERT that waits for a lock is stopped by the next one.
    #[test]
    fn a_lost_cancel_request_is_sent_again() {
        let (_dir, path) = csv();
        let stop = Arc::new(Stop::default());
        let conn = Script::new(Dialect::Postgres, &stop, |sql| if sql.starts_with("INSERT") { Answer::StopsAfterCancels(2) } else { Answer::Done });
        let dyn_conn: Arc<dyn Connection> = Arc::clone(&conn) as Arc<dyn Connection>;
        let progress = dbee_driver::transfer::Progress::new(None, None, None);
        let plan = plan(&path, false, None);
        let ended = block_on(async { tokio::time::timeout(Duration::from_secs(15), rows_until_ended(&dyn_conn, &plan, &stop, &progress)).await });
        let ended = ended.unwrap_or_else(|_| panic!("the import still waits after 15 s: {:?}", conn.ran()));
        assert_eq!(ended.unwrap_err(), ImportFailed::Cancelled);
    }

    /// A stop that comes while the import is between two statements of a batch sends no further
    /// one: the batch's INSERT does not start.
    #[test]
    fn a_stop_between_two_statements_starts_no_other() {
        let (_dir, path) = csv();
        let stop = Arc::new(Stop::default());
        let conn = Script::new(Dialect::Postgres, &stop, |sql| if sql.starts_with("SELECT") { Answer::StopsThenEnds } else { Answer::Done });
        let dyn_conn: Arc<dyn Connection> = Arc::clone(&conn) as Arc<dyn Connection>;
        let progress = dbee_driver::transfer::Progress::new(None, None, None);
        let plan = plan(&path, true, None);
        let ended = block_on(async { tokio::time::timeout(Duration::from_secs(15), rows_until_ended(&dyn_conn, &plan, &stop, &progress)).await });
        assert_eq!(ended.map_err(|_| "still waits"), Ok(Err(ImportFailed::Cancelled)));
        let ran = conn.ran();
        assert!(ran.iter().any(|s| s.starts_with("SELECT")), "{ran:?}");
        assert!(!ran.iter().any(|s| s.starts_with("INSERT") || s.starts_with("UPDATE") || s.starts_with("SAVEPOINT")), "{ran:?}");
    }

    /// The cancel requests a stop sends again end when the import stops writing: none reaches the
    /// ROLLBACK that follows, nor, on MySQL, the DROP of the new table, however long they take.
    #[test]
    fn a_stop_sends_no_cancel_to_the_rollback_or_the_drop() {
        let (_dir, path) = csv();
        for (name, dialect, create) in [
            ("postgres", Dialect::Postgres, None),
            ("mysql new table", Dialect::MySql, Some("CREATE TABLE `app`.`notes` (`code` text, `note` text)")),
        ] {
            let stop = Arc::new(Stop::default());
            let conn = Script::new(dialect, &stop, |sql| {
                if sql.starts_with("INSERT") {
                    Answer::StopsAfterCancels(1)
                } else if sql == "ROLLBACK" || sql.starts_with("DROP") {
                    Answer::Takes(Duration::from_millis(2_500))
                } else {
                    Answer::Done
                }
            });
            let dyn_conn: Arc<dyn Connection> = Arc::clone(&conn) as Arc<dyn Connection>;
            let progress = dbee_driver::transfer::Progress::new(None, None, None);
            let plan = plan(&path, false, create);
            let ended = block_on(async { tokio::time::timeout(Duration::from_secs(15), rows_until_ended(&dyn_conn, &plan, &stop, &progress)).await });
            assert_eq!(ended.map_err(|_| "still waits"), Ok(Err(ImportFailed::Cancelled)), "{name}");
            let met = conn.met();
            let cleanup: Vec<&(String, usize)> = met.iter().filter(|(s, _)| s == "ROLLBACK" || s.starts_with("DROP")).collect();
            assert_eq!(cleanup.len(), if create.is_some() { 2 } else { 1 }, "{name}: {met:?}");
            assert!(cleanup.iter().all(|(_, cancels)| *cancels == 0), "{name}: a cancel request reached the clean-up: {met:?}");
        }
    }

    /// A stop while the sequences are moved past the imported values ends the import as stopped,
    /// not as a failure of the database.
    #[test]
    fn a_stop_while_the_sequences_move_ends_the_import_as_stopped() {
        let dir = dbee_testkit::temp_home(None, None);
        let path = dir.home.join("ids.csv");
        std::fs::write(&path, "id\n1\n2\n").unwrap();
        let stop = Arc::new(Stop::default());
        let conn = Script::new(Dialect::Postgres, &stop, |sql| if sql.contains("setval") { Answer::StopsAfterCancels(1) } else { Answer::Done });
        let dyn_conn: Arc<dyn Connection> = Arc::clone(&conn) as Arc<dyn Connection>;
        let progress = dbee_driver::transfer::Progress::new(None, None, None);
        let id = ColumnInfo { class: dbee_core::TypeClass::Number, type_sql: "integer".into(), base_type: "integer".into(), ..text("id") };
        let plan = ImportPlan { file_columns: vec!["id".into()], columns: vec![(id, 0)], ..plan(&path, false, None) };
        let ended = block_on(async { tokio::time::timeout(Duration::from_secs(15), rows_until_ended(&dyn_conn, &plan, &stop, &progress)).await });
        assert_eq!(ended.map_err(|_| "still waits"), Ok(Err(ImportFailed::Cancelled)), "{:?}", conn.ran());
        assert!(conn.ran().iter().any(|s| s.contains("setval")), "{:?}", conn.ran());
    }

    /// A stop whose cancel request reaches one of the import's first statements, which the server
    /// ends with its interrupt (as when the stop came while the job still opened its connection):
    /// the sequences' check, the transaction's start, MySQL's CREATE of a new table, and MySQL's
    /// start after that CREATE, when the table is dropped again (a CREATE that was stopped made
    /// nothing to drop). Each ends the import as stopped, and its command's job with `cancelled`.
    #[test]
    fn a_stop_that_interrupts_the_first_statements_ends_the_import_as_stopped() {
        // The statement, its dialect, `code` a number (its sequence is checked), the new table's
        // CREATE, the answer, and whether the table is dropped.
        type Case = (&'static str, Dialect, bool, Option<&'static str>, fn(&str) -> Answer, bool);
        let (_dir, path) = csv();
        let number = ColumnInfo { class: dbee_core::TypeClass::Number, type_sql: "integer".into(), base_type: "integer".into(), ..text("code") };
        let create = "CREATE TABLE `app`.`notes` (`code` text, `note` text)";
        let cases: [Case; 4] = [
            ("the sequences' check", Dialect::Postgres, true, None, |s| interrupts("has_sequence_privilege", s), false),
            ("BEGIN", Dialect::Postgres, false, None, |s| interrupts("BEGIN", s), false),
            ("MySQL's CREATE", Dialect::MySql, false, Some(create), |s| interrupts("CREATE", s), false),
            ("START TRANSACTION after the CREATE", Dialect::MySql, false, Some(create), |s| interrupts("START TRANSACTION", s), true),
        ];
        let mut wrong = Vec::new();
        for (name, dialect, numbered, create, answer, dropped) in cases {
            let first = if numbered { number.clone() } else { text("code") };
            let plan = ImportPlan { columns: vec![(first.clone(), 0), (text("note"), 1)], ..plan(&path, false, create) };
            let stop = Arc::new(Stop::default());
            let conn = Script::new(dialect, &stop, answer);
            let dyn_conn: Arc<dyn Connection> = Arc::clone(&conn) as Arc<dyn Connection>;
            let progress = dbee_driver::transfer::Progress::new(None, None, None);
            let ended = block_on(async { tokio::time::timeout(Duration::from_secs(15), rows_until_ended(&dyn_conn, &plan, &stop, &progress)).await });
            let ended = ended.map_err(|_| "still waits");
            let ran_drop = conn.ran().iter().any(|s| s.starts_with("DROP"));
            // The same stop in the command's job: `schema.importNewTable`'s for a new table.
            let stop = Arc::new(Stop::default());
            let again = Script::new(dialect, &stop, answer);
            let e = if create.is_some() { new_job(&again, &path, &stop) } else { job_into(&again, &path, &stop, vec![first, text("note")]) };
            let code = match &e {
                Err(e) => e.code(),
                Ok(_) => "finished",
            };
            if ended != Ok(Err(ImportFailed::Cancelled)) || ran_drop != dropped || code != "cancelled" {
                wrong.push(format!("{name}: {ended:?}, dropped {ran_drop}: {:?}; the job: {e:?}: {:?}", conn.ran(), again.ran()));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A preview sends its rows to PostgreSQL in one INSERT; only when the server refuses it, a
    /// row at a time under a savepoint each, to name each row it refuses and the column.
    #[test]
    fn a_preview_sends_its_rows_in_one_statement_first() {
        let stop = Arc::new(Stop::default());
        let (code, note) = (text("code"), text("note"));
        let rows: Vec<Vec<Option<String>>> = (0..20).map(|i| vec![Some(format!("C{i}")), Some("n".into())]).collect();
        let inserts = |c: &Script| c.ran().iter().filter(|s| s.starts_with("INSERT")).count();
        let conn = Script::new(Dialect::Postgres, &stop, |_| Answer::Done);
        let dyn_conn: Arc<dyn Connection> = conn.clone();
        let stored = block_on(dbee_transfer::import::preview_on(&dyn_conn, &table(), &[&code, &note], &rows)).unwrap();
        assert_eq!((inserts(conn.as_ref()), stored.refused.len()), (1, 0), "{:?}", conn.ran());
        // The server refuses `C3`: the rows again one at a time, then `C3`'s cells alone.
        let conn = Script::new(Dialect::Postgres, &stop, |s| {
            if s.starts_with("INSERT") && s.contains("'C3'") { Answer::Fails(server_error()) } else { Answer::Done }
        });
        let dyn_conn: Arc<dyn Connection> = conn.clone();
        let stored = block_on(dbee_transfer::import::preview_on(&dyn_conn, &table(), &[&code, &note], &rows)).unwrap();
        assert_eq!(stored.refused.iter().map(|(i, c, _)| (*i, c.clone())).collect::<Vec<_>>(), [(3, Some("code".to_owned()))]);
        assert_eq!(inserts(conn.as_ref()), 1 + 20 + 1, "{:?}", conn.ran());
    }
}
