//! Export Database…: `database.export`'s `exportDatabase` dialog, from the File menu
//! (and on MySQL and MariaDB a schema row's menu).
//!
//! Title `Export database`; a text line naming the connection and the database with its table
//! count; WHAT (STRUCTURE AND DATA, STRUCTURE, DATA); SCOPE (WHOLE DATABASE, TABLES) with, on
//! PostgreSQL, FORMAT (ARCHIVE, SQL) beside it; on PostgreSQL with SQL, "Keep owners and grants";
//! with TABLES the check list, none ticked at first; FILE with CHOOSE, the engine's name for the
//! file (`shop-2026-12-05-1432.dump`, `.sql` for SQL) until a name is typed; then the tool line, read from the
//! connection's `ToolState` (`database.findTools` runs each time the dialog opens): `Runs
//! pg_dump 18.7 (/usr/lib/postgresql/18/bin).`, under it the state's `tlsNote` in grey when it has
//! one (MySQL and MariaDB through SSH under verify-full: what the tool checks), and `The file will
//! need PostgreSQL tools 17 or newer to read it.` when the dialog data says `needsTool17`. SQLite
//! has no tool, and neither WHAT, SCOPE nor FORMAT: a line says the file is a copy of the whole
//! database, which SQLite makes (`VACUUM INTO`), and FILE ends in `.sqlite`.
//!
//! Without a fitting tool the tool block stands in the tool line's place: what
//! is needed and for which server, what was found and why each does not fit, how to install the
//! right one (the distribution's package with COPY; the vendor's when the distribution's is too
//! old; the package it replaces; a plain sentence on a system dbee does not know), and LOOK
//! AGAIN, which searches again. The Flatpak build shows one line instead (the sandbox line), and
//! a refusal known before the run its two lines. CHOOSE TOOL… beside LOOK AGAIN asks for the folder
//! the tool is in and sends it to `database.setTool`; a picked tool's line has CHANGE (the same
//! picker) and SEARCH AGAIN (the pick forgotten); a refused pick is said first. EXPORT is off with the reason on
//! hover. A run that answers `toolMissing` or `toolRefused`, at once or later as the job's error,
//! shows the same block in this dialog, reopened with the choices made: the export may look for
//! its tool only once it runs, so these can come after the dialog has closed.
//!
//! The outcome is the export's notice ([`crate::transfers::ended`]).
//!
//! Automation ids: `dialog-text`, `dialog-what` (value `both`, `structure`, `data`) and its
//! segments `dialog-what-<id>`, `dialog-scope` (`whole`, `tables`) and `dialog-scope-<id>`,
//! `dialog-format` (`archive`, `sql`) and `dialog-format-<id>`, `dialog-format-unfit` (value: why the
//! chosen format can't be written with the tool, and what it needs), `dialog-keep-owners`,
//! `dialog-tables-*` (the check list), `dialog-file`, `dialog-file-error`, `dialog-file-note`,
//! `dialog-choose`, `dialog-tool` (value `{state, tool, version, path}`, state `asking`,
//! `found`, `picked`, `missing`, `sandboxed`, `refused`), `dialog-tls-note` (value: the sentence),
//! `dialog-needs-tool17`, `dialog-refused`
//! (value `{code, why, whatToDo}`), the block's `dialog-tool-found` (value: the `Found:` lines),
//! `dialog-install` (value: the line), `dialog-install-note` (value: the repository and conflict
//! lines), `dialog-copy-install`, `dialog-look-again`, `dialog-choose-tool`, `dialog-tool-change` and
//! `dialog-tool-search-again` (a picked tool), `dialog-tool-pick-refused` (value: why `database.setTool`
//! refused the pick), `dialog-sandboxed` (value: the line), `dialog-sqlite-copy` (SQLite: value
//! the line), `dialog-ok`, `dialog-cancel`.

use std::path::{Path, PathBuf};

use dbee_config::DbKind;
use dbee_engine::{EngineError, JobId, Json};
use serde_json::json;

use crate::automation::Tags;
use crate::components::button::{BoxButton, TextButton};
use crate::components::check_list::{self, CheckList, Item as ListItem};
use crate::components::checkbox::Checkbox;
use crate::components::dialog::{self, Button};
use crate::components::dropdown::Dropdown;
use crate::components::input::{Input, label};
use crate::components::menu::Item;
use crate::components::segmented::Segmented;
use crate::components::tooltip::Hint;
use crate::connections::tilde;
use crate::export_dialog::{FileField, REPLACES, SHORT_WINDOW, TICK_ONE, default_folder, note_line};
use crate::picker::{self, Ask, Wanted};
use crate::theme::size::{BUTTON_GAP, CHECK_LIST_ROWS, CHECK_LIST_SHORT_ROWS, DIALOG_BODY_GAP, FIELD_GAP};
use crate::theme::{self, Text, Words};
use crate::tree::thousands;

/// WHAT's segments: its param and its words.
const WHAT: [(&str, &str); 3] = [("both", "Structure and data"), ("structure", "Structure"), ("data", "Data")];
const SCOPE: [(&str, &str); 2] = [("whole", "Whole database"), ("tables", "Tables")];
const FORMAT: [(&str, &str); 2] = [("archive", "Archive"), ("sql", "SQL")];
/// The hovers of WHAT's and FORMAT's segments, and of Keep owners.
const STRUCTURE_HOVER: &str = "Tables, views, functions and the rest, without rows.";
const DATA_HOVER: &str = "Rows only, for tables that already exist where it goes.";
const ARCHIVE_HOVER: &str = "PostgreSQL's custom archive (.dump): compressed, and an import can pick tables from it.";
const SQL_HOVER: &str = "Plain SQL (.sql): readable, imported whole.";
const KEEP_OWNERS_HOVER: &str = "Off: the file makes no owners and no GRANTs, so it imports anywhere. On: for a backup going back to this server.";
/// The line under the list when every table is ticked.
const ONLY_TABLES: &str = "Only tables: views, functions and other objects are left out.";
/// What a SQLite database's export writes, in the place of WHAT and SCOPE.
const SQLITE_COPY: &str = "The file is a copy of the whole database, made by SQLite.";
/// The line under the tool line when the tool is 17 or newer.
/// Why EXPORT is off while a MySQL or MariaDB connection without a default database has none chosen.
const CHOOSE_DATABASE: &str = "Choose the database to export.";
/// DATABASE's width.
const DATABASE_W: f32 = 320.0;
const NEEDS_17: &str = "The file will need PostgreSQL tools 17 or newer to read it.";
/// SCOPE and FORMAT side by side, 16 apart; SCOPE's column as wide as its segments, so the
/// labels over them do not stretch the dialog past its 440.
const PAIR_GAP: f32 = 16.0;
const SCOPE_W: f32 = 192.0;
const FORMAT_W: f32 = 120.0;
/// The gap over the tool line, after FILE's kept error room.
const TOOL_GAP: f32 = 12.0;
/// The gap between the tool block's parts.
const BLOCK_GAP: f32 = 8.0;
/// At most this many `Found:` lines; the whole list on hover.
const FOUND_LINES: usize = 3;

/// The tool, as the dialog knows it this frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Tool {
    /// SQLite: SQLite copies the file itself.
    None,
    /// `database.findTools` runs (or has not run yet).
    Asking,
    /// A `ToolState` as the engine serializes it: the connection's (`State::tools`), or the data
    /// of a `toolMissing` (the same shape) or a `toolRefused` (`{refusal}`) the export answered.
    Known(Json),
    /// The search could not run: its reason.
    Failed(String),
}

/// The export database dialog's state.
#[derive(Debug)]
pub(crate) struct DatabaseForm {
    connection: Json,
    kind: Option<DbKind>,
    /// The connection's name and the database, for the text line, the file name and the notice.
    connection_name: String,
    database: String,
    /// DATABASE's choices: the server's databases, when the connection names none (MySQL and
    /// MariaDB); empty when the dialog opened on a database.
    databases: Vec<String>,
    /// Every table: schema and name.
    tables: Vec<(String, String)>,
    ticked: Vec<bool>,
    what: &'static str,
    whole: bool,
    archive: bool,
    keep_owners: bool,
    needs_17: bool,
    /// FILE; `typed`: a name was typed or picked, so the dialog no longer names the file.
    file: FileField,
    folder: PathBuf,
    /// The engine's name for the file (`shop-2026-12-05-1432.dump`), without its extension.
    suggested: String,
    /// DATABASE picked this database: the engine is to be asked for its tables and file name.
    pub(crate) to_ask: Option<String>,
    /// The `database.findTools` job the dialog started.
    pub(crate) looking: Option<JobId>,
    /// The dialog has started its search for the tool.
    pub(crate) searched: bool,
    /// What the export answered about the tool (`toolMissing`, `toolRefused`), shown over the
    /// connection's `ToolState` until LOOK AGAIN searches again.
    told: Option<Json>,
    /// The server, as the block names it: `PostgreSQL 18.7`.
    server: String,
    /// The keyboard was put on WHAT, once ([`crate::export_dialog::first_focus`]).
    focused: bool,
    /// CHOOSE TOOL… and CHANGE.
    pub(crate) tool_pick: ToolPick,
}

/// What the dialog asked for this frame.
pub(crate) enum Act {
    None,
    Cancel,
    Export(Json),
    /// LOOK AGAIN: search for the tool again.
    LookAgain,
    /// COPY: this install line to the clipboard.
    Copy(String),
    /// CHOOSE TOOL… or CHANGE: open the picker for the tool's folder.
    ChooseTool,
    /// `database.setTool` with this folder (a pick), or none (SEARCH AGAIN: the pick is forgotten).
    SetTool(Option<PathBuf>),
}

impl DatabaseForm {
    /// The form for `database.export`'s dialog data `data` on a connection of `kind` named
    /// `connection_name` to `server` (`PostgreSQL 18.7`); `database` is the connection's when the
    /// data names none; `allowed` the isolated run's folders.
    pub(crate) fn new(
        data: &Json,
        kind: Option<DbKind>,
        (connection_name, server): (&str, &str),
        database: &str,
        allowed: Option<Vec<PathBuf>>,
    ) -> DatabaseForm {
        let tables: Vec<(String, String)> = data["tables"]
            .as_array()
            .map(|t| t.iter().filter_map(|t| Some((t["schema"].as_str()?.to_owned(), t["table"].as_str()?.to_owned()))).collect())
            .unwrap_or_default();
        let named = data["database"].as_str().filter(|d| !d.is_empty());
        // A MySQL or MariaDB connection without a default database: the user chooses one, none is
        // guessed.
        let choose = named.is_none() && matches!(kind, Some(DbKind::MySql | DbKind::MariaDb));
        let database = if choose { "" } else { named.unwrap_or(database) }.to_owned();
        let databases: Vec<String> = match choose {
            true => data["databases"].as_array().map(|d| d.iter().filter_map(|d| d.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
            false => Vec::new(),
        };
        let mut form = DatabaseForm {
            connection: data["connection"].clone(),
            kind,
            connection_name: connection_name.to_owned(),
            database,
            databases,
            ticked: vec![false; tables.len()],
            tables,
            what: "both",
            whole: true,
            archive: kind == Some(DbKind::Postgres),
            keep_owners: false,
            needs_17: data["needsTool17"] == true,
            file: FileField::default().within(allowed),
            folder: data["folder"].as_str().map(PathBuf::from).or_else(default_folder).unwrap_or_default(),
            suggested: String::new(),
            to_ask: None,
            looking: None,
            searched: false,
            told: None,
            server: server.to_owned(),
            focused: false,
            tool_pick: ToolPick::default(),
        };
        let named = data["suggested"].as_str().filter(|n| !n.is_empty() && !n.contains(['/', '\\'])).map(str::to_owned);
        let named = named.unwrap_or_else(|| file_part(&form.database));
        form.suggested = named.strip_suffix(".dump").or_else(|| named.strip_suffix(".sql")).unwrap_or(&named).to_owned();
        form.name_file();
        form
    }

    /// DATABASE shows: the dialog opened on a MySQL or MariaDB connection without a database.
    fn chooses_database(&self) -> bool {
        matches!(self.kind, Some(DbKind::MySql | DbKind::MariaDb)) && (self.database.is_empty() || !self.databases.is_empty())
    }

    /// DATABASE chose `database`: the params name it, and the engine is asked for its tables and
    /// its file name ([`DatabaseForm::answered`]); until then the list of tables is empty.
    fn choose_database(&mut self, database: &str) {
        if self.database != database {
            self.tables.clear();
            self.ticked.clear();
        }
        self.database = database.to_owned();
        self.to_ask = Some(database.to_owned());
    }

    /// The engine's dialog data for the database DATABASE chose: its tables, and FILE's name
    /// unless one was typed. `false` when `data` is of another database or connection (a pick
    /// made since), and the form is left as it is.
    pub(crate) fn answered(&mut self, data: &Json) -> bool {
        let of = data["database"].as_str().filter(|d| !d.is_empty());
        if !self.chooses_database() || of != Some(self.database.as_str()) || data["connection"] != self.connection {
            return false;
        }
        self.tables = data["tables"]
            .as_array()
            .map(|t| t.iter().filter_map(|t| Some((t["schema"].as_str()?.to_owned(), t["table"].as_str()?.to_owned()))).collect())
            .unwrap_or_default();
        self.ticked = vec![false; self.tables.len()];
        if let Some(named) = data["suggested"].as_str().filter(|n| !n.is_empty() && !n.contains(['/', '\\'])) {
            self.suggested = named.strip_suffix(".dump").or_else(|| named.strip_suffix(".sql")).unwrap_or(named).to_owned();
            self.name_file();
        }
        true
    }

    fn postgres(&self) -> bool {
        self.kind == Some(DbKind::Postgres)
    }

    /// SQLite: the file is a copy of the whole database, with nothing to choose.
    fn sqlite(&self) -> bool {
        self.kind == Some(DbKind::Sqlite)
    }

    /// The connection's id the commands name.
    pub(crate) fn connection(&self) -> &Json {
        &self.connection
    }

    /// The tool the dialog's family needs, by name: `pg_dump`, `mysqldump`, `mariadb-dump`.
    fn tool_name(&self) -> &'static str {
        match self.kind {
            Some(DbKind::MySql) => "mysqldump",
            Some(DbKind::MariaDb) => "mariadb-dump",
            _ => "pg_dump",
        }
    }

    /// The tool's family, as `database.setTool` names it.
    pub(crate) fn family(&self) -> &'static str {
        match self.kind {
            Some(DbKind::MySql) => "mysql",
            Some(DbKind::MariaDb) => "mariadb",
            _ => "postgres",
        }
    }

    /// The tables ticked.
    fn picked(&self) -> Vec<&(String, String)> {
        self.tables.iter().zip(&self.ticked).filter(|(_, t)| **t).map(|(n, _)| n).collect()
    }

    /// FILE: the engine's name in the folder, its extension the format's, unless a name was typed.
    fn name_file(&mut self) {
        if self.file.typed {
            return;
        }
        let ext = match self.kind {
            Some(DbKind::Sqlite) => "sqlite",
            Some(DbKind::Postgres) if self.archive => "dump",
            _ => "sql",
        };
        self.file.text = tilde(&self.folder.join(format!("{}.{ext}", self.suggested)).display().to_string());
        self.file.forget();
    }

    /// The params EXPORT runs `database.export` with, or why it cannot run yet (said under FILE).
    fn params(&mut self) -> Result<Json, &'static str> {
        if self.chooses_database() && self.database.is_empty() {
            return Err(CHOOSE_DATABASE);
        }
        let path = self.file.whole()?;
        let mut params = json!({ "connection": self.connection, "path": path, "force": self.file.there() });
        if !self.sqlite() {
            params["what"] = json!(self.what);
        }
        if matches!(self.kind, Some(DbKind::MySql | DbKind::MariaDb)) {
            params["database"] = json!(self.database);
        }
        if self.postgres() {
            params["format"] = json!(if self.archive { "archive" } else { "sql" });
            if !self.archive {
                params["keepOwners"] = json!(self.keep_owners);
            }
        }
        if !self.whole {
            let tables: Vec<Json> = self.picked().iter().map(|(schema, table)| json!({ "schema": schema, "table": table })).collect();
            params["tables"] = Json::Array(tables);
        }
        Ok(params)
    }

    /// The export answered `code` with `data` about the tool, at once or as its job's error: the
    /// dialog shows it (`toolMissing`: the block; `toolRefused`: the refusal line) until LOOK
    /// AGAIN. `false` for any other code.
    pub(crate) fn told(&mut self, code: &str, data: &Json) -> bool {
        self.told = match code {
            "toolMissing" => Some(data.clone()),
            "toolRefused" => Some(json!({ "refusal": data })),
            _ => return false,
        };
        true
    }

    /// LOOK AGAIN: what the export said is forgotten and the search runs again.
    pub(crate) fn look_again(&mut self) {
        self.told = None;
        self.tool_pick.refused = None;
        self.searched = false;
        self.looking = None;
    }

    /// EXPORT was refused at once with `e`: an error about the file shows under FILE, one about
    /// the tool in the tool's place, and the dialog stays (`true`); any other is not the
    /// dialog's (`false`).
    pub(crate) fn refused(&mut self, e: &EngineError) -> bool {
        match e {
            EngineError::Db { code, data, .. } if self.told(code, data) => true,
            _ => self.file.refused(e),
        }
    }

    fn ask(&self) -> Ask {
        let path = self.file.path();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (words, ext): (&str, &'static [&'static str]) = match self.kind {
            Some(DbKind::Sqlite) => ("SQLite", &["sqlite", "db"]),
            Some(DbKind::Postgres) if self.archive => ("PostgreSQL archive", &["dump"]),
            _ => ("SQL", &["sql"]),
        };
        Ask {
            title: "Export database to",
            wanted: Wanted::Save { name },
            dir: path.parent().map(Path::to_path_buf),
            filters: vec![(words.to_owned(), ext)],
        }
    }
}

/// `name` fit for a file name: a path separator becomes `_`.
fn file_part(name: &str) -> String {
    name.replace(['/', '\\'], "_")
}

/// The tool line's state for `ui.inspect`, and what stands in its place: the line (body, danger
/// when it stops the export), a second grey line, the tool block, and why EXPORT is off.
pub(crate) struct ToolSays {
    state: &'static str,
    value: Json,
    line: Option<(Words, bool)>,
    second: Option<String>,
    block: Option<Block>,
    pub(crate) off: Option<String>,
    /// What `database.setTool` refused the user's last pick with: the first line, in danger.
    pick_refused: Option<String>,
}

impl ToolSays {
    /// With what `database.setTool` refused the last pick with, said first.
    pub(crate) fn refused_pick(mut self, why: Option<&str>) -> ToolSays {
        self.pick_refused = why.map(str::to_owned);
        self
    }
}

/// CHOOSE TOOL… and CHANGE: the picker asking for the tool's folder, and what
/// `database.setTool` refused the last pick with, until the next pick or LOOK AGAIN.
#[derive(Debug, Default)]
pub(crate) struct ToolPick {
    ticket: Option<u64>,
    pub(crate) refused: Option<String>,
}

impl ToolPick {
    /// The folder picked, in the frame it came; what is said about a picker that gave nothing
    /// back stands where a refusal would.
    pub(crate) fn picked(&mut self, pickers: &mut picker::Pickers) -> Option<PathBuf> {
        let answer = self.ticket.and_then(|t| pickers.take(t))?;
        self.ticket = None;
        match answer {
            picker::Answer::Picked(path) => {
                self.refused = None;
                Some(path)
            }
            other => {
                if let Some(words) = picker::said(&other) {
                    self.refused = Some(words.to_owned());
                }
                None
            }
        }
    }

    /// Opens the picker for the folder of `tool`, or says why it did not open.
    pub(crate) fn choose(&mut self, pickers: &mut picker::Pickers, tool: &str, ctx: &egui::Context) {
        match picker::open(pickers, tool_ask(tool), ctx) {
            Ok(ticket) => self.ticket = Some(ticket),
            Err(words) => self.refused = Some(words),
        }
    }
}

/// The picker CHOOSE TOOL… and CHANGE open: a folder, the one the tool is in.
pub(crate) fn tool_ask(tool: &str) -> Ask {
    let title = match tool {
        "pg_restore" => "Choose the folder that has pg_restore",
        "mysqldump" => "Choose the folder that has mysqldump",
        "mariadb-dump" => "Choose the folder that has mariadb-dump",
        _ => "Choose the folder that has pg_dump",
    };
    Ask { title, wanted: Wanted::Folder, dir: None, filters: Vec::new() }
}

/// The tool block: what was found, and how to install the right tool.
#[derive(Debug, PartialEq)]
pub(crate) struct Block {
    /// One per entry of `found`, with its reason (`None found.` for none).
    found: Vec<Words>,
    install: Option<Install>,
}

/// The block's install part, one of four cases.
#[derive(Debug, PartialEq)]
pub(crate) enum Install {
    /// A, B and C: the label over the line with COPY; for B a line before it naming the
    /// distribution's package and the vendor's repository; for C a line after it naming the
    /// package it replaces.
    Line { label: String, before: Option<Words>, line: String, after: Option<Words> },
    /// D: a system dbee doesn't know: what to install, said plainly.
    Sentence(String),
}

impl Install {
    /// What `dialog-install-note` reports: the lines around the install line.
    fn note(&self) -> Option<String> {
        match self {
            Install::Line { before, after, .. } => {
                let lines: Vec<String> = before.iter().chain(after).map(ToString::to_string).collect();
                (!lines.is_empty()).then(|| lines.join("\n"))
            }
            Install::Sentence(_) => None,
        }
    }
}

/// `PostgreSQL`, `MySQL` or `MariaDB` for a `ToolState.family` or a package's name.
fn product(name: &str) -> &'static str {
    match name {
        n if n.contains("mariadb") => "MariaDB",
        n if n.contains("mysql") => "MySQL",
        _ => "PostgreSQL",
    }
}

/// A tool's folder by the path rule (`~` for the home).
fn folder_of(path: &str) -> String {
    Path::new(path).parent().map(|p| tilde(&p.display().to_string())).unwrap_or_default()
}

/// The `Found:` lines of a `ToolState`'s `found`: `Found: pg_dump 14.25 (/usr/lib/postgresql/14/bin),
/// older than 18.`, each its `why.message` as the engine words it.
fn found_lines(found: &Json) -> Vec<Words> {
    let items = found.as_array().map(Vec::as_slice).unwrap_or_default();
    if items.is_empty() {
        return vec![Words::from("None found.")];
    }
    items
        .iter()
        .map(|f| {
            let text = |k: &str| f[k].as_str().unwrap_or_default();
            // Not run, so its version is not known: why in plain words, the path beside it.
            let why = match f["why"]["code"].as_str() {
                Some("notTrusted") => ", not run: others can write to it or to its folder".to_owned(),
                _ => f["why"]["message"].as_str().filter(|w| !w.is_empty()).map(|w| format!(", {}", w.trim_end_matches('.'))).unwrap_or_default(),
            };
            let version = match text("version") {
                "" => " (".to_owned(),
                v => format!(" {v} ("),
            };
            Words::from("Found: ").name(text("tool")).plain(version).name(folder_of(text("path"))).plain(format!("){why}."))
        })
        .collect()
}

/// The install part of `install` (`ToolState.install`) for a tool of at least `at_least`.
fn install_part(install: &Json, at_least: &str) -> Option<Install> {
    let line = install["line"].as_str().map(str::trim).filter(|l| !l.is_empty())?;
    // The engine's rule: a sentence ends with a full stop, a command never does.
    if line.ends_with('.') {
        return Some(Install::Sentence(line.to_owned()));
    }
    let os = format!("{} {}", install["os"].as_str().unwrap_or_default(), install["osVersion"].as_str().unwrap_or_default()).trim().to_owned();
    let repository = install["repository"]["name"].as_str().filter(|_| install["repository"]["needed"] == true);
    let before = repository.map(|repo| {
        let from = format!("From the {repo}:");
        // `mysql-client 8.4`: the distribution's package and what it gives.
        match install["distroGives"].as_str().and_then(|g| g.trim().rsplit_once(' ')) {
            Some((package, gives)) => {
                let whose = if os.is_empty() { "The distribution's ".to_owned() } else { format!("{os}'s ") };
                Words::from(whose).name(package).plain(format!(" gives {gives}, older than {at_least}. {from}"))
            }
            None => Words::from(from),
        }
    });
    let after = install["conflicts"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(|c| Words::from("It replaces ").name(c).plain(format!(": {}'s tools go with it.", product(c))));
    let label = match (&before, os.is_empty()) {
        (None, false) => format!("Install on {os}"),
        _ => "Install".to_owned(),
    };
    Some(Install::Line { label, before, line: line.to_owned(), after })
}

pub(crate) fn tool_says(tool: &Tool, name: &str, server: &str) -> ToolSays {
    let blank = |state| ToolSays {
        state,
        value: json!({ "state": state, "tool": name }),
        line: None,
        second: None,
        block: None,
        off: None,
        pick_refused: None,
    };
    match tool {
        Tool::None => blank("none"),
        Tool::Asking => ToolSays {
            line: Some((Words::from("Looking for ").name(name).plain("…"), false)),
            off: Some(format!("Looking for {name}.")),
            ..blank("asking")
        },
        Tool::Failed(why) => ToolSays {
            line: Some((Words::from("dbee couldn't look for ").name(name).plain(format!(": {}.", why.trim().trim_end_matches('.'))), true)),
            off: Some(format!("dbee couldn't look for {name}.")),
            ..blank("failed")
        },
        Tool::Known(t) => {
            let needed = t["needs"]["tool"].as_str().filter(|n| !n.is_empty()).unwrap_or(name);
            let at_least = t["needs"]["atLeast"].as_str().unwrap_or_default();
            let needs = format!("dbee needs {needed} {at_least} or newer.");
            // The Flatpak build: its own line, whatever else it carries.
            if t["sandboxed"] == true {
                let words = format!(
                    "Exporting and importing a {} database needs the .deb, .rpm or AppImage build of dbee.",
                    product(t["family"].as_str().unwrap_or(name))
                );
                return ToolSays { line: Some((Words::from(words), false)), off: Some(needs), ..blank("sandboxed") };
            }
            let r = &t["refusal"];
            if r.is_object() {
                let (why, what) = (r["why"]["message"].as_str().unwrap_or_default(), r["whatToDo"]["message"].as_str().unwrap_or_default());
                return ToolSays {
                    value: json!({ "code": r["why"]["code"], "why": why, "whatToDo": what }),
                    line: Some((Words::from(why), true)),
                    second: Some(what.to_owned()),
                    off: Some(why.to_owned()),
                    ..blank("refused")
                };
            }
            let c = &t["chosen"];
            match c["path"].as_str() {
                Some(path) => {
                    let state = if c["picked"] == true { "picked" } else { "found" };
                    let (tool, version) = (c["tool"].as_str().unwrap_or(name), c["version"].as_str().unwrap_or_default());
                    ToolSays {
                        state,
                        value: json!({ "state": state, "tool": tool, "version": version, "path": path }),
                        line: Some((Words::from("Runs ").name(tool).plain(format!(" {version} (")).name(folder_of(path)).plain(")."), false)),
                        // What the tool checks otherwise than dbee's own connection.
                        second: t["tlsNote"]["message"].as_str().map(str::to_owned),
                        ..blank(state)
                    }
                }
                None => {
                    let first = Words::from("dbee needs ").name(needed).plain(format!(" {at_least} or newer"));
                    let first = if server.is_empty() { first.plain(".") } else { first.plain(format!(" for {server}.")) };
                    ToolSays {
                        line: Some((first, true)),
                        block: Some(Block { found: found_lines(&t["found"]), install: install_part(&t["install"], at_least) }),
                        off: Some(needs),
                        ..blank("missing")
                    }
                }
            }
        }
    }
}

/// What a file of `format` written by the chosen tool will need to be read, as the tool state's
/// `formats[].restoreNeeds` says: `Some(None)` when any version reads it, `None` when the state
/// says nothing about it (no tool chosen yet).
fn restore_needs(tool: &Tool, format: &str) -> Option<Option<String>> {
    let Tool::Known(t) = tool else { return None };
    let f = t["formats"].as_array()?.iter().find(|f| f["format"] == format)?;
    let needs = f.get("restoreNeeds")?;
    Some(match (needs["tool"].as_str(), needs["atLeast"].as_str()) {
        (Some(tool), Some(at_least)) => Some(format!("The file will need {tool} {at_least} or newer to read it.")),
        _ => None,
    })
}

/// Why the chosen `format` (`archive`, `sql`) can't be written with the tool as `tool` knows it
/// (`ToolState.formats`: per format whether the chosen tool makes it, and what it needs):
/// `Plain SQL needs pg_dump 14.19 or newer.` `None` when it fits, or nothing says.
fn format_unfit(tool: &Tool, format: &str) -> Option<String> {
    let Tool::Known(t) = tool else { return None };
    let f = t["formats"].as_array()?.iter().find(|f| f["format"] == format)?;
    if f["fits"] != false {
        return None;
    }
    let what = if format == "sql" { "Plain SQL" } else { "An archive" };
    let needs = &f["needs"];
    match (needs["tool"].as_str(), needs["atLeast"].as_str()) {
        (Some(tool), Some(at_least)) => Some(format!("{what} needs {tool} {at_least} or newer.")),
        _ => Some(format!("{what} can't be written with the tool found.")),
    }
}

/// The tool line, or what stands in its place, with the lines under it; under FILE (`TOOL_GAP`
/// above it) unless it stops the export, when it comes first in the body.
pub(crate) fn tool_part(ui: &mut egui::Ui, says: &ToolSays, needs: Option<&str>, tags: &mut Tags, asked: &mut Act) {
    let Some((words, danger)) = &says.line else { return };
    let t = theme::tokens(ui.ctx());
    if says.off.is_none() || says.state == "asking" {
        ui.add_space(TOOL_GAP);
    }
    if let Some(why) = &says.pick_refused {
        let r = ui.add(egui::Label::new(Text::Body.rich(why.as_str()).color(t.danger)).wrap());
        tags.tag_value("dialog-tool-pick-refused", &r, why.as_str());
        ui.add_space(FIELD_GAP);
    }
    let job = if *danger { words.job(t.danger) } else { words.small_job(t.text_muted) };
    let r = ui.add(egui::Label::new(job).wrap());
    tags.tag_value("dialog-tool", &r, says.value.clone());
    match says.state {
        "refused" => tags.tag_value("dialog-refused", &r, says.value.clone()),
        "sandboxed" => tags.tag_value("dialog-sandboxed", &r, words.to_string()),
        _ => {}
    }
    if let Some(second) = &says.second {
        let r = ui.add(egui::Label::new(Text::Small.rich(second.as_str()).color(t.text_muted)).wrap());
        if matches!(says.state, "found" | "picked") {
            tags.tag_value("dialog-tls-note", &r, second.as_str());
        }
    }
    if says.state == "picked" {
        ui.add_space(FIELD_GAP);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = BUTTON_GAP;
            let change = ui.add(TextButton::new("Change"));
            tags.tag("dialog-tool-change", &change);
            let again = ui.add(TextButton::new("Search again")).hint("Forget the folder chosen, and look for the tool where dbee looks.");
            tags.tag("dialog-tool-search-again", &again);
            if change.clicked() {
                *asked = Act::ChooseTool;
            } else if again.clicked() {
                *asked = Act::SetTool(None);
            }
        });
    }
    if let Some(b) = &says.block {
        match block(ui, b, tags) {
            Act::None => {}
            act => *asked = act,
        }
    }
    if let Some(needs) = needs.filter(|_| says.off.is_none()) {
        let r = ui.add(egui::Label::new(Text::Small.rich(needs).color(t.text_muted)).wrap());
        tags.tag_value("dialog-needs-tool17", &r, needs);
    }
}

/// Draws the tool block's `Found:` lines and install part, after its first line; returns what was
/// asked of it (LOOK AGAIN, COPY).
fn block(ui: &mut egui::Ui, b: &Block, tags: &mut Tags) -> Act {
    let t = theme::tokens(ui.ctx());
    let mut act = Act::None;
    ui.add_space(FIELD_GAP);
    let whole: Vec<String> = b.found.iter().map(ToString::to_string).collect();
    let r = ui
        .vertical(|ui| {
            for line in b.found.iter().take(FOUND_LINES) {
                ui.add(egui::Label::new(line.small_job(t.text_muted)).wrap());
            }
        })
        .response
        .hint(whole.join("\n"));
    tags.tag_value("dialog-tool-found", &r, whole.join("\n"));
    match &b.install {
        Some(Install::Sentence(line)) => {
            ui.add_space(BLOCK_GAP);
            let r = ui.add(egui::Label::new(Text::Body.rich(line.as_str()).color(t.text)).wrap());
            tags.tag_value("dialog-install", &r, line.as_str());
        }
        Some(part @ Install::Line { label: words, before, line, after }) => {
            ui.add_space(BLOCK_GAP);
            let note = ui
                .vertical(|ui| {
                    if let Some(before) = before {
                        ui.add(egui::Label::new(before.small_job(t.text_muted)).wrap());
                        ui.add_space(BLOCK_GAP);
                    }
                    label(ui, words, |_| {});
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = BUTTON_GAP;
                        let copy_w = BoxButton::outline("Copy").width(ui);
                        // Read-only: the field shows the line, and what is typed is not kept.
                        let mut shown = line.clone();
                        let input = Input::data(&mut shown)
                            .id(egui::Id::new("dialog-install"))
                            .desired_width((ui.available_width() - BUTTON_GAP - copy_w).max(0.0));
                        let r = ui.add(input).hint(line.as_str());
                        tags.tag_value("dialog-install", &r, line.as_str());
                        let copy = ui.add(BoxButton::outline("Copy"));
                        tags.tag("dialog-copy-install", &copy);
                        if copy.clicked() {
                            act = Act::Copy(line.clone());
                        }
                    });
                    if let Some(after) = after {
                        ui.add_space(FIELD_GAP);
                        ui.add(egui::Label::new(after.small_job(t.text_muted)).wrap());
                    }
                })
                .response;
            if let Some(n) = part.note() {
                tags.tag_value("dialog-install-note", &note, n);
            }
        }
        None => {}
    }
    ui.add_space(BLOCK_GAP);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = BUTTON_GAP;
        let again = ui.add(TextButton::new("Look again"));
        tags.tag("dialog-look-again", &again);
        let choose = ui.add(TextButton::new("Choose tool…")).hint("Choose the folder the tool is in.");
        tags.tag("dialog-choose-tool", &choose);
        if again.clicked() {
            act = Act::LookAgain;
        } else if choose.clicked() {
            act = Act::ChooseTool;
        }
    });
    act
}

/// The text line's count of the tables the export can take, ending its sentence: `, 1 table.`,
/// `, 1,204 tables.`
fn tables_said(n: usize) -> String {
    match n {
        1 => ", 1 table.".to_owned(),
        n => format!(", {} tables.", thousands(n as u64)),
    }
}

/// DATABASE: the server's databases, none chosen until the user picks one (the connection names
/// none). `dialog-database`'s value is the database chosen, `null` before.
fn database_part(ui: &mut egui::Ui, form: &mut DatabaseForm, tags: &mut Tags) {
    label(ui, "Database", |_| {});
    let shown = if form.database.is_empty() { "Choose a database" } else { form.database.as_str() };
    let mut chosen: Option<String> = None;
    let combo = Dropdown::new("dbee-export-database", shown).width(DATABASE_W).muted(form.database.is_empty()).list_height(320.0).show(ui, |ui| {
        for (i, d) in form.databases.iter().enumerate() {
            let r = ui.add(Item::new(d).choice(Some(*d == form.database)));
            tags.tag_value_as(&format!("dialog-database-{i}"), &r, d.as_str(), true);
            if r.clicked() {
                chosen = Some(d.clone());
                ui.close();
            }
        }
    });
    let value = if form.database.is_empty() { Json::Null } else { json!(form.database) };
    tags.tag_value("dialog-database", &combo.response, value);
    if let Some(d) = chosen {
        form.choose_database(&d);
    }
}

/// Draws the dialog for `form` with the tool as the window knows it, and acts on it.
pub(crate) fn draw(ctx: &egui::Context, form: &mut DatabaseForm, tool: &Tool, pickers: &mut picker::Pickers, tags: &mut Tags) -> Act {
    if form.file.picked(pickers) {
        form.file.typed = true;
    }
    let short = ctx.content_rect().height() < SHORT_WINDOW;
    let there = form.file.there();
    let says = tool_says(tool, form.tool_name(), &form.server).refused_pick(form.tool_pick.refused.as_deref());
    let first = says.off.is_some() && says.state != "asking";
    let format = if form.archive { "archive" } else { "sql" };
    let unfit = if says.off.is_none() && form.postgres() { format_unfit(tool, format) } else { None };
    // What the file will need to be read: the chosen tool's word for the format, else the dialog's.
    let needs = restore_needs(tool, format).unwrap_or_else(|| form.needs_17.then(|| NEEDS_17.to_owned()));
    let mut asked = form.tool_pick.picked(pickers).map_or(Act::None, |path| Act::SetTool(Some(path)));
    let mut choose = false;
    let mut entered = false;
    let text = match form.database.is_empty() {
        true => Words::default().name(form.connection_name.as_str()).plain(": choose its database."),
        false => Words::default().name(form.connection_name.as_str()).plain(" · ").name(form.database.as_str()).plain(tables_said(form.tables.len())),
    };
    let id = egui::Id::new("dbee-dialog").with("exportDatabase");
    let t = theme::tokens(ctx);
    let shown = dialog::Dialog::new(id, "Export database")
        .text(text.clone())
        .body(|ui, buttons| {
            ui.spacing_mut().item_spacing.y = 0.0;
            // What stops the export comes first, under the text line, so it is in view in a short
            // window too; the line naming the tool that runs stays under FILE.
            if first {
                tool_part(ui, &says, needs.as_deref(), tags, &mut asked);
                ui.add_space(DIALOG_BODY_GAP);
            }
            if form.chooses_database() {
                database_part(ui, form, tags);
                ui.add_space(DIALOG_BODY_GAP);
            }
            let before = (form.what, form.whole, form.archive, form.picked().len());
            if form.sqlite() {
                let r = ui.add(egui::Label::new(Text::Small.rich(SQLITE_COPY).color(t.text_muted)).wrap());
                tags.tag_value("dialog-sqlite-copy", &r, SQLITE_COPY);
                ui.add_space(DIALOG_BODY_GAP);
            } else {
                label(ui, "What", |_| {});
                let mut what = form.what;
                let seg = Segmented::caps(&mut what, &WHAT).show(ui);
                tags.tag_value("dialog-what", &seg.row, form.what);
                // The keyboard starts on the chosen WHAT.
                if crate::export_dialog::first_focus(ui, &mut form.focused)
                    && let Some(r) = WHAT.iter().position(|(w, _)| *w == form.what).and_then(|i| seg.segments.get(i))
                {
                    r.request_focus();
                }
                for ((w, _), r) in WHAT.iter().zip(&seg.segments) {
                    let r = match *w {
                        "structure" => r.clone().hint(STRUCTURE_HOVER),
                        "data" => r.clone().hint(DATA_HOVER),
                        _ => r.clone(),
                    };
                    tags.tag(&format!("dialog-what-{w}"), &r);
                }
                form.what = what;
                ui.add_space(DIALOG_BODY_GAP);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = PAIR_GAP;
                    ui.vertical(|ui| {
                        ui.set_max_width(SCOPE_W);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        label(ui, "Scope", |_| {});
                        let mut scope = if form.whole { "whole" } else { "tables" };
                        let seg = Segmented::caps(&mut scope, &SCOPE).show(ui);
                        tags.tag_value("dialog-scope", &seg.row, if form.whole { "whole" } else { "tables" });
                        for ((s, _), r) in SCOPE.iter().zip(&seg.segments) {
                            tags.tag(&format!("dialog-scope-{s}"), r);
                        }
                        form.whole = scope == "whole";
                    });
                    if form.postgres() {
                        ui.vertical(|ui| {
                            ui.set_max_width(FORMAT_W);
                            ui.spacing_mut().item_spacing.y = 0.0;
                            label(ui, "Format", |_| {});
                            let mut format = if form.archive { "archive" } else { "sql" };
                            let seg = Segmented::caps(&mut format, &FORMAT).show(ui);
                            tags.tag_value("dialog-format", &seg.row, if form.archive { "archive" } else { "sql" });
                            for ((f, _), r) in FORMAT.iter().zip(&seg.segments) {
                                let r = r.clone().hint(if *f == "archive" { ARCHIVE_HOVER } else { SQL_HOVER });
                                tags.tag(&format!("dialog-format-{f}"), &r);
                            }
                            form.archive = format == "archive";
                        });
                    }
                });
            }
            if let Some(why) = &unfit {
                ui.add_space(FIELD_GAP);
                let r = ui.add(egui::Label::new(Text::Small.rich(why.as_str()).color(t.danger)).wrap());
                tags.tag_value("dialog-format-unfit", &r, why.as_str());
            }
            if form.postgres() && !form.archive {
                ui.add_space(DIALOG_BODY_GAP);
                let r = ui.add(Checkbox::new(&mut form.keep_owners, "Keep owners and grants")).hint(KEEP_OWNERS_HOVER);
                tags.tag_value("dialog-keep-owners", &r, form.keep_owners);
            }
            if !form.whole {
                ui.add_space(DIALOG_BODY_GAP);
                // Schemas are names of their own on PostgreSQL; elsewhere the table alone.
                let with_schema = form.postgres();
                let items: Vec<ListItem<'_>> =
                    form.tables.iter().map(|(schema, table)| ListItem { schema: with_schema.then_some(schema.as_str()), name: table }).collect();
                let rows = if short { CHECK_LIST_SHORT_ROWS } else { CHECK_LIST_ROWS };
                let list = CheckList::new("export-database-tables", "Tables", &items, &mut form.ticked).rows(rows).show(ui);
                check_list::tag(tags, "dialog-tables", &items, &form.ticked, &list);
                if !form.ticked.is_empty() && !form.ticked.contains(&false) {
                    ui.add_space(FIELD_GAP);
                    ui.add(egui::Label::new(crate::theme::Text::Small.rich(ONLY_TABLES).color(t.text_muted)).wrap());
                }
            }
            if before != (form.what, form.whole, form.archive, form.picked().len()) {
                form.name_file();
            }
            ui.add_space(DIALOG_BODY_GAP);
            label(ui, "File", |_| {});
            let row = form.file.row(ui, "dialog-file", tags);
            if row.changed {
                form.file.typed = true;
                form.file.error = None;
            }
            entered = row.entered;
            choose = row.choose;
            if form.file.error.is_none() {
                note_line(ui, there.then_some(REPLACES), short, "dialog-file-note", tags);
            }
            if !first {
                tool_part(ui, &says, needs.as_deref(), tags, &mut asked);
            }
            buttons[0].enabled = !form.file.text.trim().is_empty()
                && (form.whole || form.ticked.contains(&true))
                && says.off.is_none()
                && unfit.is_none()
                && !(form.chooses_database() && form.database.is_empty());
        })
        .buttons([Button::primary("Export", "dialog-ok"), Button::outline("Cancel", "dialog-cancel")])
        .enter_presses_main()
        .show(ctx);
    let why_off = if form.chooses_database() && form.database.is_empty() {
        Some(CHOOSE_DATABASE.to_owned())
    } else if !form.whole && !form.ticked.contains(&true) {
        Some(TICK_ONE.to_owned())
    } else {
        says.off.clone().or_else(|| unfit.clone())
    };
    crate::dialogs::tagged_off(tags, &shown, &text, why_off.as_deref());
    let live = shown.buttons.first().is_some_and(|(b, _)| b.enabled);
    let enter = entered || shown.entered;
    if choose {
        let ask = form.ask();
        form.file.choose(pickers, ask, ctx);
    }
    let export = |form: &mut DatabaseForm| match form.params() {
        Ok(params) => Act::Export(params),
        Err(why) => {
            form.file.say(why.to_owned());
            Act::None
        }
    };
    if matches!(asked, Act::ChooseTool) {
        form.tool_pick.choose(pickers, form.tool_name(), ctx);
        asked = Act::None;
    }
    match shown.pressed {
        Some(1) => Act::Cancel,
        Some(0) => export(form),
        _ if enter && live => export(form),
        _ => asked,
    }
}

/// The tool for `form`: what the export answered about it, until LOOK AGAIN; asking while the
/// dialog's own `database.findTools` runs (`running`; it runs each time the dialog opens, so a
/// tool installed meanwhile is found), else the connection's `ToolState`, else why it could not
/// look (`failed`).
pub(crate) fn tool_of(form: &DatabaseForm, state: &dbee_engine::State, running: bool, failed: Option<&str>) -> Tool {
    if form.kind == Some(DbKind::Sqlite) {
        return Tool::None;
    }
    if let Some(told) = &form.told {
        return Tool::Known(told.clone());
    }
    let id = form.connection.as_u64().map(dbee_engine::ConnectionId);
    match state.tools.iter().find(|(c, _)| Some(*c) == id) {
        _ if running => Tool::Asking,
        Some((_, t)) => Tool::Known(serde_json::to_value(t).unwrap_or(Json::Null)),
        None if failed.is_none() => Tool::Asking,
        None => Tool::Failed(failed.unwrap_or_default().to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> Json {
        json!({ "connection": 1, "database": "shop", "folder": "/tmp/x", "needsTool17": false, "tool": null, "suggested": null,
                "tables": [{ "schema": "public", "table": "orders" }, { "schema": "public", "table": "customers" }, { "schema": "public", "table": "events" }] })
    }

    fn name(form: &DatabaseForm) -> String {
        form.file.text.strip_prefix("/tmp/x/").unwrap_or_default().to_owned()
    }

    /// FILE is the engine's suggested name in the folder, `.sql` for the SQL format; nothing the
    /// dialog chooses renames it, and a typed name stays.
    #[test]
    fn the_file_is_the_engines_suggested_name() {
        let mut d = data();
        d["suggested"] = json!("shop-2026-12-05-1432.dump");
        let mut form = DatabaseForm::new(&d, Some(DbKind::Postgres), ("Shop live", "PostgreSQL 18.7"), "", None);
        assert_eq!(name(&form), "shop-2026-12-05-1432.dump");
        form.archive = false;
        form.what = "structure";
        form.whole = false;
        form.ticked = vec![true, false, false];
        form.name_file();
        assert_eq!(name(&form), "shop-2026-12-05-1432.sql", "SQL: the extension only");
        form.archive = true;
        form.name_file();
        assert_eq!(name(&form), "shop-2026-12-05-1432.dump");
        form.file.typed = true;
        form.archive = false;
        form.name_file();
        assert_eq!(name(&form), "shop-2026-12-05-1432.dump", "a typed name stays");
        let sqlite = DatabaseForm::new(
            &json!({ "connection": 1, "database": null, "folder": "/tmp/x", "suggested": "shop-2026-12-05-1432.sql" }),
            Some(DbKind::Sqlite),
            ("shop.sqlite", ""),
            "shop",
            None,
        );
        assert_eq!(name(&sqlite), "shop-2026-12-05-1432.sqlite", "SQLite: a database file");
        let unnamed = DatabaseForm::new(&data(), Some(DbKind::Postgres), ("Shop live", ""), "", None);
        assert_eq!(name(&unnamed), "shop.dump", "no suggested name: the database's");
    }

    #[test]
    fn the_params_follow_the_choices() {
        let home = dbee_testkit::temp_home(None, None);
        let mut form = DatabaseForm::new(&data(), Some(DbKind::Postgres), ("Shop live", "PostgreSQL 18.7"), "", None);
        form.file.text = home.home.join("shop.dump").display().to_string();
        let p = form.params().unwrap();
        assert_eq!(
            (p["what"].clone(), p["format"].clone(), p.get("tables").cloned(), p.get("keepOwners").cloned()),
            (json!("both"), json!("archive"), None, None)
        );
        form.archive = false;
        form.keep_owners = true;
        form.whole = false;
        form.ticked = vec![false, true, false];
        let p = form.params().unwrap();
        assert_eq!((p["format"].clone(), p["keepOwners"].clone()), (json!("sql"), json!(true)));
        assert_eq!(p["tables"], json!([{ "schema": "public", "table": "customers" }]));
        assert!(p.get("database").is_none(), "PostgreSQL: the connection's database");
        form.file.text = home.home.join("nowhere").join("x.sql").display().to_string();
        assert_eq!(form.params(), Err(crate::export_dialog::NO_FOLDER));
    }

    /// SQLite exports a copy of the whole file: the params choose nothing but the file.
    #[test]
    fn a_sqlite_export_names_only_the_file() {
        let home = dbee_testkit::temp_home(None, None);
        let d = json!({ "connection": 1, "database": null, "folder": "/tmp/x", "tables": [{ "schema": "main", "table": "t" }] });
        let mut form = DatabaseForm::new(&d, Some(DbKind::Sqlite), ("shop.sqlite", ""), "shop", None);
        form.file.text = home.home.join("shop.sqlite").display().to_string();
        let p = form.params().unwrap();
        assert_eq!(p, json!({ "connection": 1, "path": home.home.join("shop.sqlite"), "force": false }));
        assert_eq!(form.ask().filters, vec![("SQLite".to_owned(), &["sqlite", "db"][..])]);
    }

    /// MySQL or MariaDB without a default database: the data names none and lists the server's
    /// databases. The dialog guesses none (not the connection's name), so EXPORT says to choose
    /// one first.
    #[test]
    fn without_a_database_the_dialog_guesses_none() {
        let home = dbee_testkit::temp_home(None, None);
        let d = json!({ "connection": 1, "database": null, "databases": ["scratch", "shop"], "folder": "/tmp/x", "needsTool17": false,
                        "tool": null, "suggested": null, "tables": [] });
        let mut form = DatabaseForm::new(&d, Some(DbKind::MySql), ("mysql80", "MySQL 8.0.40"), "mysql80", None);
        form.file.text = home.home.join("x.sql").display().to_string();
        assert_eq!(form.params(), Err("Choose the database to export."));
        assert!(form.chooses_database() && form.databases == ["scratch", "shop"], "DATABASE lists the server's databases");
        let mut d = d.clone();
        d["suggested"] = json!("database-2026-12-06-0156.sql");
        let mut form = DatabaseForm::new(&d, Some(DbKind::MariaDb), ("mariadbnew", "MariaDB 11.8"), "mariadbnew", None);
        form.folder = home.home.clone();
        form.choose_database("shop");
        assert_eq!(form.to_ask.as_deref(), Some("shop"), "the engine is asked for shop's tables and name");
        // The engine's answer for another database (a pick made since) changes nothing; shop's
        // brings its tables and FILE's name.
        let answer = |db: &str| {
            json!({ "connection": 1, "database": db, "databases": ["scratch", "shop"], "suggested": format!("{db}-2026-12-06-0157.sql"),
                    "tables": [{ "schema": db, "table": "orders" }, { "schema": db, "table": "customers" }] })
        };
        assert!(!form.answered(&answer("scratch")));
        assert!(form.tables.is_empty());
        assert!(form.answered(&answer("shop")));
        assert_eq!(form.tables.len(), 2);
        assert_eq!(
            form.params().map(|p| (p["database"].clone(), p["path"].clone())),
            Ok((json!("shop"), json!(home.home.join("shop-2026-12-06-0157.sql"))))
        );
        let named = DatabaseForm::new(&data(), Some(DbKind::MySql), ("mysql80", ""), "", None);
        assert!(!named.chooses_database(), "a database named: no DATABASE");
    }

    use dbee_engine::cmd::database::{InstallHint, Refusal, Repository, ToolFound, ToolNeed, ToolState};
    use dbee_engine::transfers::Words as EngineWords;

    /// A `ToolState` with no tool chosen, as the engine serializes it.
    fn missing(family: &str, tool: &str, at_least: &str, found: Vec<ToolFound>, install: Option<InstallHint>) -> Tool {
        let state = ToolState {
            family: family.into(),
            needs: ToolNeed { tool: tool.into(), at_least: at_least.into() },
            found,
            install,
            ..ToolState::default()
        };
        Tool::Known(serde_json::to_value(state).unwrap())
    }

    fn found(tool: &str, version: &str, path: &str, code: &str, why: &str) -> ToolFound {
        ToolFound { tool: tool.into(), version: version.into(), path: path.into(), fits: false, why: Some(EngineWords::new(code, why)) }
    }

    fn hint(line: &str, repository: Option<&str>, distro_gives: Option<&str>, conflicts: Option<&str>) -> Option<InstallHint> {
        Some(InstallHint {
            os: "Ubuntu".into(),
            os_version: "26.04".into(),
            line: line.into(),
            repository: repository.map(|r| Repository { name: r.into(), needed: true }),
            distro_gives: distro_gives.map(str::to_owned),
            conflicts: conflicts.map(str::to_owned),
        })
    }

    /// A search that failed is tagged `failed`, not `missing`: no tool was found missing, the
    /// search itself could not run.
    #[test]
    fn a_failed_tool_search_is_tagged_failed() {
        let says = tool_says(&Tool::Failed("the PATH could not be read".into()), "pg_dump", "PostgreSQL 18.7");
        assert_eq!(says.state, "failed");
        assert_eq!(says.value["state"], "failed");
        assert_eq!(says.off.as_deref(), Some("dbee couldn't look for pg_dump."), "EXPORT off, saying why");
        let line = says.line.map(|(w, _)| w.to_string());
        assert_eq!(line.as_deref(), Some("dbee couldn't look for pg_dump: the PATH could not be read."), "one full stop of its own");
        let twice = tool_says(&Tool::Failed("it timed out.".into()), "pg_dump", "PostgreSQL 18.7").line.map(|(w, _)| w.to_string());
        assert_eq!(twice.as_deref(), Some("dbee couldn't look for pg_dump: it timed out."), "never two");
    }

    /// A chosen tool with the state's `tlsNote` (MySQL and MariaDB through SSH under verify-full):
    /// the sentence stands in grey under the tool line; without one there is no second line.
    #[test]
    fn a_chosen_tool_s_tls_note_stands_under_its_line() {
        let chosen = dbee_engine::cmd::database::ToolChosen {
            tool: "mysqldump".into(),
            version: "26.10.0".into(),
            path: "/usr/bin/mysqldump".into(),
            picked: false,
        };
        let sentence = "Through SSH, mysqldump checks the certificate against the CA but cannot check the server's name.";
        let state = ToolState {
            family: "mysql".into(),
            chosen: Some(chosen),
            tls_note: Some(EngineWords::new("nameUnchecked", sentence)),
            ..ToolState::default()
        };
        let says = tool_says(&Tool::Known(serde_json::to_value(&state).unwrap()), "mysqldump", "MySQL 26.10.0");
        assert_eq!((says.state, says.second.as_deref(), says.off), ("found", Some(sentence), None));
        let plain = ToolState { tls_note: None, ..state };
        assert_eq!(tool_says(&Tool::Known(serde_json::to_value(&plain).unwrap()), "mysqldump", "MySQL 26.10.0").second, None);
    }

    /// Case A on Postgres: what is needed and for which server, what was found and why it does not
    /// fit, the distribution's line under `INSTALL ON UBUNTU 26.04`; EXPORT off with the need.
    #[test]
    fn the_tool_block_says_what_is_needed_found_and_to_install() {
        let pg14 = found("pg_dump", "14.25", "/usr/lib/postgresql/14/bin/pg_dump", "tooOld", "older than 18");
        let tool =
            missing("postgres", "pg_dump", "18", vec![pg14], hint("sudo apt install postgresql-client", None, Some("postgresql-client 18"), None));
        let says = tool_says(&tool, "pg_dump", "PostgreSQL 18.7");
        assert_eq!(says.state, "missing");
        assert_eq!(says.line.map(|(w, danger)| (w.to_string(), danger)), Some(("dbee needs pg_dump 18 or newer for PostgreSQL 18.7.".into(), true)));
        assert_eq!(says.off.as_deref(), Some("dbee needs pg_dump 18 or newer."));
        let block = says.block.unwrap();
        assert_eq!(
            block.found,
            [Words::from("Found: ").name("pg_dump").plain(" 14.25 (").name("/usr/lib/postgresql/14/bin").plain("), older than 18.")]
        );
        assert_eq!(
            block.install,
            Some(Install::Line {
                label: "Install on Ubuntu 26.04".into(),
                before: None,
                line: "sudo apt install postgresql-client".into(),
                after: None
            })
        );
        // Nothing found.
        let none = tool_says(&missing("postgres", "pg_dump", "18", vec![], None), "pg_dump", "");
        assert_eq!(none.block.map(|b| b.found), Some(vec![Words::from("None found.")]));
    }

    /// Ubuntu 26.04 against the newest servers: MySQL 26.10 needs the vendor's package, which
    /// replaces MariaDB's client; MariaDB 13.0 the other way round; a wrong family reads plainly in `Found:`.
    #[test]
    fn the_newest_servers_on_ubuntu_name_the_vendors_package_and_what_it_replaces() {
        let mariadb_tool = found("mysqldump", "11.8.3", "/usr/bin/mysqldump", "otherFamily", "MariaDB's tool, not MySQL's");
        let mysql = missing(
            "mysql",
            "mysqldump",
            "26.10",
            vec![mariadb_tool],
            hint("sudo apt install mysql-community-client", Some("MySQL APT Repository"), Some("mysql-client 8.4"), Some("mariadb-client")),
        );
        let block = tool_says(&mysql, "mysqldump", "MySQL 26.10.0").block.unwrap();
        assert_eq!(block.found[0].to_string(), "Found: mysqldump 11.8.3 (/usr/bin), MariaDB's tool, not MySQL's.");
        let Some(Install::Line { label, before, line, after }) = block.install else { panic!("a line") };
        assert_eq!((label.as_str(), line.as_str()), ("Install", "sudo apt install mysql-community-client"));
        assert_eq!(
            before,
            Some(Words::from("Ubuntu 26.04's ").name("mysql-client").plain(" gives 8.4, older than 26.10. From the MySQL APT Repository:"))
        );
        assert_eq!(after, Some(Words::from("It replaces ").name("mariadb-client").plain(": MariaDB's tools go with it.")));
        let mariadb = missing(
            "mariadb",
            "mariadb-dump",
            "13.0",
            vec![],
            hint("sudo apt install mariadb-client", Some("MariaDB Package Repository"), Some("mariadb-client 11.8"), Some("mysql-client")),
        );
        let Some(Install::Line { before, after, .. }) = tool_says(&mariadb, "mariadb-dump", "MariaDB 13.0.1").block.unwrap().install else {
            panic!("a line")
        };
        assert_eq!(before.unwrap().to_string(), "Ubuntu 26.04's mariadb-client gives 11.8, older than 13.0. From the MariaDB Package Repository:");
        assert_eq!(after.unwrap().to_string(), "It replaces mysql-client: MySQL's tools go with it.");
        // A MySQL 8.4 server with MariaDB's client installed: A + C.
        let a_c = missing(
            "mysql",
            "mysqldump",
            "8.4",
            vec![],
            hint("sudo apt install mysql-client", None, Some("mysql-client 8.4"), Some("mariadb-client")),
        );
        let Some(Install::Line { label, before, after, .. }) = tool_says(&a_c, "mysqldump", "").block.unwrap().install else { panic!("a line") };
        assert_eq!((label.as_str(), before, after.is_some()), ("Install on Ubuntu 26.04", None, true));
    }

    /// Case D: a system dbee does not know gives a sentence, drawn as it is, with nothing to copy.
    #[test]
    fn an_unknown_system_says_what_to_install_in_a_sentence() {
        let mut d = hint("Install the PostgreSQL 18 client tools.", None, None, None);
        if let Some(h) = d.as_mut() {
            h.os = "arch".into();
            h.os_version = String::new();
        }
        let block = tool_says(&missing("postgres", "pg_dump", "18", vec![], d), "pg_dump", "").block.unwrap();
        assert_eq!(block.install, Some(Install::Sentence("Install the PostgreSQL 18 client tools.".into())));
    }

    /// The Flatpak build: its one line, whatever refusal comes with it (the engine sends both);
    /// a refusal: its two messages, EXPORT off with the first; no block for either.
    #[test]
    fn the_sandbox_and_a_refusal_stand_in_the_tool_lines_place() {
        let refusal = Refusal {
            why: EngineWords::new("sandboxed", "This build of dbee runs in a sandbox, where it cannot run pg_dump."),
            what_to_do: EngineWords::new("useAnotherBuild", "Use another build."),
        };
        let state = ToolState {
            family: "postgres".into(),
            needs: ToolNeed { tool: "pg_dump".into(), at_least: "18".into() },
            sandboxed: true,
            refusal: Some(refusal.clone()),
            ..ToolState::default()
        };
        let says = tool_says(&Tool::Known(serde_json::to_value(&state).unwrap()), "pg_dump", "");
        assert_eq!(says.state, "sandboxed");
        assert_eq!(says.value["state"], "sandboxed", "tagged as itself");
        assert_eq!(says.line.as_ref().map(|(_, danger)| *danger), Some(false), "drawn as a fact, not in the danger colour");
        assert_eq!(
            says.line.map(|(w, _)| w.to_string()).as_deref(),
            Some("Exporting and importing a PostgreSQL database needs the .deb, .rpm or AppImage build of dbee.")
        );
        assert!(says.block.is_none() && says.off.is_some());
        let refused = ToolState {
            sandboxed: false,
            refusal: Some(Refusal {
                why: EngineWords::new("verifyFullWithoutCa", "pg_dump 15.4 can't check the server's certificate without a CA file."),
                what_to_do: EngineWords::new("setCaFile", "Set a CA file in the connection."),
            }),
            ..state
        };
        let says = tool_says(&Tool::Known(serde_json::to_value(&refused).unwrap()), "pg_dump", "");
        assert_eq!(says.state, "refused");
        assert_eq!(
            says.value,
            json!({ "code": "verifyFullWithoutCa", "why": "pg_dump 15.4 can't check the server's certificate without a CA file.", "whatToDo": "Set a CA file in the connection." })
        );
        assert_eq!(says.second.as_deref(), Some("Set a CA file in the connection."));
        assert_eq!(says.off.as_deref(), Some("pg_dump 15.4 can't check the server's certificate without a CA file."));
    }

    /// A tool found but not run because others can change it: its path and why, no empty version.
    #[test]
    fn a_tool_others_can_change_is_listed_as_not_run() {
        let found = json!([
            { "tool": "pg_dump", "version": "", "path": "/opt/pg/bin/pg_dump",
              "why": { "code": "notTrusted", "message": "not run: /opt/pg/bin is writable by others" } },
            { "tool": "pg_dump", "version": "16.4", "path": "/usr/lib/postgresql/16/bin/pg_dump",
              "why": { "code": "tooOld", "message": "older than 18" } }
        ]);
        let lines: Vec<String> = found_lines(&found).iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "Found: pg_dump (/opt/pg/bin), not run: others can write to it or to its folder.",
                "Found: pg_dump 16.4 (/usr/lib/postgresql/16/bin), older than 18."
            ]
        );
    }

    /// CHOOSE TOOL… and CHANGE ask for the folder the tool is in; the folder picked comes back
    /// once, for `database.setTool`, and a new pick clears what the last one was refused with.
    #[test]
    fn a_folder_picked_for_the_tool_comes_back_once() {
        assert_eq!(tool_ask("pg_restore").wanted, Wanted::Folder);
        assert_eq!(tool_ask("pg_restore").title, "Choose the folder that has pg_restore");
        let ctx = egui::Context::default();
        let mut conn = crate::connections::ConnScreen::new(false);
        let mut pickers = picker::Pickers::default();
        let (tx, p) = picker::Picker::for_test(picker::Target::Screen(5), "x");
        pickers.open = Some(p);
        let mut pick = ToolPick { ticket: Some(5), refused: Some("`/opt/x/pg_dump` is 14.25, older than 18.".into()) };
        tx.send(Some(PathBuf::from("/opt/pg/bin"))).unwrap();
        picker::poll(&mut pickers, &mut conn, &ctx);
        assert_eq!(pick.picked(&mut pickers), Some(PathBuf::from("/opt/pg/bin")));
        assert!(pick.refused.is_none(), "the last refusal goes with a new pick");
        assert_eq!(pick.picked(&mut pickers), None, "once");
    }

    /// A pick `database.setTool` refused is the first line where the tool is said, in danger
    /// colour, over whatever the search found.
    #[test]
    fn a_refused_pick_is_said_first() {
        let t = Tool::Known(json!({ "needs": { "tool": "pg_dump", "atLeast": "18" }, "chosen": null, "found": [] }));
        let says = tool_says(&t, "pg_dump", "").refused_pick(Some("`/opt/x/pg_dump` is 14.25, older than 18."));
        assert_eq!(says.pick_refused.as_deref(), Some("`/opt/x/pg_dump` is 14.25, older than 18."));
        assert_eq!(tool_says(&t, "pg_dump", "").refused_pick(None).pick_refused, None);
    }

    #[test]
    fn one_table_is_said_in_the_singular() {
        assert_eq!(tables_said(1), ", 1 table.");
        assert_eq!(tables_said(0), ", 0 tables.");
        assert_eq!(tables_said(1204), ", 1,204 tables.");
    }

    /// The engine says per format whether the chosen tool makes it: one that doesn't is said
    /// under FORMAT with what it needs; one that does, or a state without `formats`, says nothing.
    #[test]
    fn a_format_the_tool_cannot_write_says_what_it_needs() {
        let t = Tool::Known(json!({ "formats": [
            { "format": "archive", "fits": true, "needs": { "tool": "pg_dump", "atLeast": "14" } },
            { "format": "sql", "fits": false, "needs": { "tool": "pg_dump", "atLeast": "14.19" } } ] }));
        assert_eq!(format_unfit(&t, "sql").as_deref(), Some("Plain SQL needs pg_dump 14.19 or newer."));
        assert_eq!(format_unfit(&t, "archive"), None);
        assert_eq!(format_unfit(&Tool::Known(json!({ "chosen": null })), "sql"), None, "no formats: nothing said");
        assert_eq!(format_unfit(&Tool::Asking, "sql"), None);
    }

    /// The chosen tool's word on what its file needs to be read wins over the dialog's: per format,
    /// the tool and version, or nothing when any version reads it.
    #[test]
    fn what_the_file_needs_comes_from_the_chosen_tool() {
        let t = Tool::Known(json!({ "formats": [
            { "format": "archive", "fits": true, "restoreNeeds": { "tool": "pg_restore", "atLeast": "17" } },
            { "format": "sql", "fits": true, "restoreNeeds": null } ] }));
        assert_eq!(restore_needs(&t, "archive"), Some(Some("The file will need pg_restore 17 or newer to read it.".to_owned())));
        assert_eq!(restore_needs(&t, "sql"), Some(None), "any version reads it");
        assert_eq!(restore_needs(&Tool::Known(json!({ "formats": [{ "format": "sql", "fits": true }] })), "sql"), None, "not said");
        assert_eq!(restore_needs(&Tool::Asking, "sql"), None);
    }

    /// A refusal's case is its words' code: a refusal with no `code` of its own is tagged by
    /// `why.code`.
    #[test]
    fn a_refusal_is_tagged_by_its_words_code() {
        let t =
            json!({ "refusal": { "why": { "code": "verifyFullWithoutCa", "message": "w" }, "whatToDo": { "code": "setCaFile", "message": "d" } } });
        let says = tool_says(&Tool::Known(t), "pg_dump", "");
        assert_eq!(says.state, "refused");
        assert_eq!(says.value["code"], "verifyFullWithoutCa");
    }

    /// What the export answers about the tool shows in the dialog until LOOK AGAIN: `toolMissing`'s
    /// data is a `ToolState`, `toolRefused`'s a refusal.
    #[test]
    fn what_the_export_says_of_the_tool_shows_until_look_again() {
        let mut form = DatabaseForm::new(&data(), Some(DbKind::Postgres), ("Shop live", "PostgreSQL 18.7"), "", None);
        form.searched = true;
        let Tool::Known(state) = missing("postgres", "pg_dump", "18", vec![], None) else { panic!() };
        let e = EngineError::Db { code: "toolMissing", message: "no pg_dump".into(), data: state.clone() };
        assert!(form.refused(&e), "the dialog stays");
        assert_eq!(form.told, Some(state));
        let refusal = json!({ "code": "verifyFullWithoutCa", "why": { "code": "verifyFullWithoutCa", "message": "w" }, "whatToDo": { "code": "setCaFile", "message": "d" } });
        assert!(form.told("toolRefused", &refusal));
        assert_eq!(tool_says(&Tool::Known(form.told.clone().unwrap()), "pg_dump", "").state, "refused");
        assert!(!form.told("toolFailed", &json!({})), "not about the tool");
        form.look_again();
        assert!(form.told.is_none() && !form.searched, "LOOK AGAIN searches again");
    }
}
