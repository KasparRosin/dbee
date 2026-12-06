//! Import Database…: `database.import`'s `importDatabase` dialog, from the File menu and the
//! tree's database row.
//!
//! Title `Import database`; a text line naming the connection and the database the file goes
//! into; FILE with CHOOSE (a file to read: `.dump`, `.backup`, `.sql` and `.gz` on PostgreSQL,
//! `.sql` and `.gz` elsewhere, then all files). Each file FILE settles on is read by
//! `database.inspectFile`, and its facts say what the file is in one grey line under FILE
//! (`Archive of shop from PostgreSQL 18.7, made 2026-12-04 14:32: 48 tables.`, `Plain SQL,
//! gzip-compressed, of shop from PostgreSQL 18.7.`, `… Data only.`), with a second one when it
//! comes from a newer server. Under them one plain line says the file's statements run with every
//! right of the account dbee signs in as, so it is trusted as a program is. A file that does not fit, or is cut short, says why under FILE
//! instead, and the main button is off.
//!
//! INTO (NEW DATABASE, REPLACE) starts with nothing chosen. NEW DATABASE asks for NAME (on SQLite
//! a FILE to make); REPLACE says in a sentence what it drops and makes again, and what it keeps,
//! and turns the main button into a danger REPLACE that Enter presses only when it has the
//! keyboard. An archive lists its tables, all ticked; "Keep owners and grants" is off, and greyed
//! for a file that names none. Only a PostgreSQL archive needs a tool (`pg_restore`): its line,
//! block, sandbox or refusal line stand under the rest, as Export Database… draws them.
//!
//! Automation ids: `dialog-text`, `dialog-file`, `dialog-file-error`, `dialog-file-what-to-do`,
//! `dialog-choose`, `dialog-file-facts` (value: the line, or `reading`), `dialog-older-target`, `dialog-trust`,
//! `dialog-into` (value `new`, `replace` or null) and `dialog-into-new`, `dialog-into-replace`,
//! `dialog-name`, `dialog-target-file`, `dialog-replace-sentence`, `dialog-replace-kept`,
//! `dialog-tables-*`, `dialog-tables-unread` (an archive whose table list dbee can't read),
//! `dialog-keep-owners`, the tool's ids as Export Database… has them,
//! `dialog-ok` (value `{label, style}`), `dialog-cancel`.

use std::path::{Path, PathBuf};

use dbee_config::DbKind;
use dbee_engine::{EngineError, JobId, Json};
use serde_json::json;

use crate::automation::Tags;
use crate::components::check_list::{self, CheckList, Item as ListItem};
use crate::components::checkbox::Checkbox;
use crate::components::dialog::{self, Button};
use crate::components::input::{Field, Input, label};
use crate::components::segmented::Segmented;
use crate::components::tooltip::Hint;
use crate::connections::tilde;
use crate::database_dialogs::{Act, Tool, ToolPick, tool_part, tool_says};
use crate::export_dialog::{FileField, SHORT_WINDOW, TICK_ONE, default_folder};
use crate::picker::{self, Ask, Wanted};
use crate::theme::size::{CHECK_LIST_ROWS, CHECK_LIST_SHORT_ROWS, DIALOG_BODY_GAP, FIELD_GAP};
use crate::theme::{self, Text, Words};
use crate::tree::thousands;

/// INTO's segments: its param and its words.
const INTO: [(Option<&str>, &str); 2] = [(Some("new"), "New database"), (Some("replace"), "Replace")];
const NEW_HOVER: &str = "Makes a new database and imports the file into it. The open one isn't touched.";
/// Why the main button is off until INTO is chosen.
const CHOOSE_INTO: &str = "Choose where the file goes.";
const CHOOSE_FILE: &str = "Choose a file to import.";
const NO_NAME: &str = "A name can't be empty.";
/// The line under the list when a table is left out.
const ONLY_TABLES: &str = "Only tables: views, functions and other objects are left out.";
/// In place of TABLES for an archive whose table list dbee can't read.
const TABLES_UNREAD: &str = "dbee can't pick tables from this archive: it imports the whole file.";
const KEPT: &str = "Foreign keys from other tables and the grants here are kept.";
const KEPT_MYSQL: &str =
    "Foreign keys from other tables, the grants and the definers here are kept; each replaced table takes the file's AUTO_INCREMENT counter.";
const OWNERS_PG: &str =
    "Off: what the file makes belongs to you, and its GRANTs don't run. On: the file's owners and grants, which must exist on this server.";
const OWNERS_NONE: &str = "This file names no owners or grants.";
const OWNERS_MYSQL: &str = "Off: new views, routines and triggers get you as their definer. On: the file's definers, which must exist here, and your login needs the privilege to create objects for them.";
const OWNERS_REPLACE: &str = "What the file replaces keeps the owners and grants it has here.";
/// NAME's width.
const NAME_W: f32 = 240.0;

/// The import database dialog's state.
#[derive(Debug)]
pub(crate) struct ImportForm {
    connection: Json,
    kind: Option<DbKind>,
    /// The connection's name, the database the file goes into, and the server (`PostgreSQL 18.7`).
    connection_name: String,
    database: String,
    server: String,
    file: FileField,
    folder: PathBuf,
    /// FILE as last read by `database.inspectFile`, the job reading it, and what it answered.
    read: Option<String>,
    pub(crate) reading: Option<JobId>,
    facts: Option<Json>,
    /// Why the file could not be read.
    unread: Option<String>,
    into: Option<&'static str>,
    /// NEW DATABASE's name; `named`: one was typed, so the file's facts no longer name it.
    name: String,
    named: bool,
    /// NEW DATABASE on SQLite: the file to make.
    target: FileField,
    /// An archive's tables, and which are ticked.
    tables: Vec<(String, String)>,
    ticked: Vec<bool>,
    keep_owners: bool,
    /// The keyboard has been put on FILE.
    focused: bool,
    /// CHOOSE TOOL… and CHANGE.
    pub(crate) tool_pick: ToolPick,
    /// An interrupted replace of this database is listed (`State::leftovers`): REPLACE waits for
    /// its UNDO.
    pub(crate) interrupted: bool,
}

impl ImportForm {
    /// The form for `database.import`'s dialog data `data` on a connection of `kind` named
    /// `connection_name` to `server`; `database` the connection's when the data names none (on
    /// SQLite the file's stem), `open_file` the SQLite file open; `allowed` the isolated run's folders.
    pub(crate) fn new(
        data: &Json,
        kind: Option<DbKind>,
        (connection_name, server): (&str, &str),
        database: &str,
        open_file: Option<&Path>,
        allowed: Option<Vec<PathBuf>>,
    ) -> ImportForm {
        let folder = data["folder"].as_str().map(PathBuf::from).or_else(default_folder).unwrap_or_default();
        let database = data["database"].as_str().filter(|d| !d.is_empty()).unwrap_or(database).to_owned();
        let target = open_file
            .and_then(Path::parent)
            .map(|dir| tilde(&dir.join(format!("{}-import.sqlite", database)).display().to_string()))
            .unwrap_or_default();
        ImportForm {
            connection: data["connection"].clone(),
            kind,
            connection_name: connection_name.to_owned(),
            database,
            server: server.to_owned(),
            file: FileField::default().within(allowed.clone()),
            folder,
            read: None,
            reading: None,
            facts: None,
            unread: None,
            into: None,
            name: String::new(),
            named: false,
            target: FileField::new(target).within(allowed),
            tables: Vec::new(),
            ticked: Vec::new(),
            keep_owners: false,
            focused: false,
            tool_pick: ToolPick::default(),
            interrupted: false,
        }
    }

    pub(crate) fn connection(&self) -> &Json {
        &self.connection
    }

    /// The database the file goes into.
    pub(crate) fn database(&self) -> &str {
        &self.database
    }

    fn mysql(&self) -> bool {
        matches!(self.kind, Some(DbKind::MySql | DbKind::MariaDb))
    }

    fn sqlite(&self) -> bool {
        self.kind == Some(DbKind::Sqlite)
    }

    /// The path `database.inspectFile` should read now: FILE when it names a file not read yet
    /// and no read runs. A path the dialog may not look at is left to the engine to read.
    pub(crate) fn next_read(&mut self) -> Option<PathBuf> {
        let text = self.file.text.trim().to_owned();
        if text.is_empty() || self.reading.is_some() || self.read.as_deref() == Some(text.as_str()) {
            return None;
        }
        let path = self.file.whole().ok()?;
        (self.file.there() || !self.file.may_look(&path)).then_some(path)
    }

    /// The read of FILE started (`job`, or answered at once when `None`).
    pub(crate) fn reading(&mut self, job: Option<JobId>) {
        self.read = Some(self.file.text.trim().to_owned());
        self.reading = job;
        self.facts = None;
        self.unread = None;
    }

    /// LOOK AGAIN: FILE is read again, and with it the tool it needs.
    pub(crate) fn read_again(&mut self) {
        self.read = None;
        self.facts = None;
        self.unread = None;
        self.tables.clear();
        self.ticked.clear();
    }

    /// `database.inspectFile` of `path` answered `result`: kept when FILE still names it.
    pub(crate) fn inspected(&mut self, path: &str, result: &Result<Json, EngineError>) {
        self.reading = None;
        if self.file.path() != Path::new(path) {
            self.read = None;
            return;
        }
        match result {
            Ok(facts) => {
                self.tables = facts["tables"]
                    .as_array()
                    .map(|t| t.iter().filter_map(|t| Some((t["schema"].as_str()?.to_owned(), t["table"].as_str()?.to_owned()))).collect())
                    .unwrap_or_default();
                self.ticked = vec![true; self.tables.len()];
                if !self.named {
                    self.name = suggested_name(facts);
                }
                if facts["hasOwners"] != true {
                    self.keep_owners = false;
                }
                self.facts = Some(facts.clone());
            }
            Err(e) => self.unread = Some(crate::app::notice_text(e)),
        }
    }

    /// The tool the file needs, as its facts say: only a PostgreSQL archive names one.
    pub(crate) fn tool(&self) -> Tool {
        match self.facts.as_ref().map(|f| &f["tool"]) {
            Some(t) if t.is_object() => Tool::Known(t.clone()),
            _ => Tool::None,
        }
    }

    /// The tables ticked, when fewer than all.
    fn narrowed(&self) -> Option<Vec<Json>> {
        (self.ticked.contains(&false))
            .then(|| self.tables.iter().zip(&self.ticked).filter(|(_, t)| **t).map(|((s, t), _)| json!({ "schema": s, "table": t })).collect())
    }

    /// Why the main button is off, or `None` when it may run.
    fn off(&self) -> Option<String> {
        if self.file.text.trim().is_empty() {
            return Some(CHOOSE_FILE.to_owned());
        }
        if let Some(why) = &self.unread {
            return Some(why.clone());
        }
        let Some(facts) = &self.facts else { return Some(format!("Reading {}.", self.file_name())) };
        if let Some((why, _)) = file_error(facts) {
            return Some(why.to_string());
        }
        let Some(into) = self.into else { return Some(CHOOSE_INTO.to_owned()) };
        if into == "replace" && self.interrupted {
            return Some(format!("An earlier import into {} was interrupted: undo it first.", self.database));
        }
        if into == "new" && !self.sqlite() && self.name.trim().is_empty() {
            return Some(NO_NAME.to_owned());
        }
        if into == "new" && self.sqlite() && self.target.text.trim().is_empty() {
            return Some(CHOOSE_FILE.to_owned());
        }
        if !self.ticked.is_empty() && !self.ticked.contains(&true) {
            return Some(TICK_ONE.to_owned());
        }
        None
    }

    fn file_name(&self) -> String {
        self.file.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// The params IMPORT or REPLACE runs `database.import` with, or why not yet.
    pub(crate) fn params(&self) -> Result<Json, String> {
        if let Some(why) = self.off() {
            return Err(why);
        }
        let path = self.file.whole().map_err(str::to_owned)?;
        let into = self.into.unwrap_or("new");
        let mut params = json!({ "connection": self.connection, "path": path, "into": into });
        match (into, self.sqlite()) {
            ("new", true) => params["file"] = json!(self.target.whole().map_err(str::to_owned)?),
            ("new", false) => params["name"] = json!(self.name.trim()),
            _ if self.mysql() => params["database"] = json!(self.database),
            _ => {}
        }
        if let Some(tables) = self.narrowed() {
            params["tables"] = Json::Array(tables);
        }
        if !self.sqlite() {
            params["keepOwners"] = json!(self.keep_owners);
        }
        Ok(params)
    }

    /// IMPORT was refused at once with `e`: an error about a path shows under FILE and the
    /// dialog stays (`true`).
    pub(crate) fn refused(&mut self, e: &EngineError) -> bool {
        self.file.refused(e)
    }

    fn ask(&self) -> Ask {
        let exts: &'static [&'static str] = if self.kind == Some(DbKind::Postgres) { &["dump", "backup", "sql", "gz"] } else { &["sql", "gz"] };
        let dir = self.file.path().parent().filter(|p| p.is_dir()).map(Path::to_path_buf).or_else(|| Some(self.folder.clone()));
        Ask { title: "Import database from", wanted: Wanted::Open, dir, filters: vec![("Database files".to_owned(), exts)] }
    }
}

/// NEW DATABASE's name from a file's facts: its database and the day it was made, lowercased,
/// with `_` for what is not a letter or digit (`shop_2026_12_04`), cut to PostgreSQL's 63 bytes
/// on a character's edge; empty when the file names no database.
fn suggested_name(facts: &Json) -> String {
    let Some(db) = facts["source"]["database"].as_str().filter(|d| !d.is_empty()) else { return String::new() };
    let day = facts["made"].as_str().and_then(|m| m.get(..10)).unwrap_or_default();
    let raw = if day.is_empty() { db.to_owned() } else { format!("{db}_{day}") };
    let mut name = String::new();
    for c in raw.chars().flat_map(char::to_lowercase).map(|c| if c.is_alphanumeric() { c } else { '_' }) {
        if name.len() + c.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        name.push(c);
    }
    name
}

/// The longest name PostgreSQL keeps whole (`NAMEDATALEN` − 1), in bytes.
const MAX_NAME_BYTES: usize = 63;

/// The fact line: what the file is, from its facts.
pub(crate) fn fact_line(facts: &Json) -> Words {
    let text = |v: &Json| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let database = text(&facts["source"]["database"]);
    let from = match (text(&facts["source"]["engine"]), text(&facts["source"]["version"])) {
        (Some(e), Some(v)) => Some(format!("{e} {v}")),
        (Some(e), None) => Some(e),
        _ => None,
    };
    let gz = if facts["compressed"] == true { ", gzip-compressed" } else { "" };
    let mut w = match facts["kind"].as_str().unwrap_or_default() {
        "pgArchive" => Words::from(format!("Archive{gz}")),
        "sqliteSql" => Words::from(format!("Plain SQL{gz} for SQLite")),
        _ => Words::from(format!("Plain SQL{gz}")),
    };
    let known = !matches!(facts["kind"].as_str(), Some("sql" | "sqliteSql"));
    if known {
        if let Some(db) = database {
            // `Plain SQL, gzip-compressed, of shop`: the aside closes before the name.
            w = w.plain(if gz.is_empty() { " of " } else { ", of " }).name(db);
        }
        if let Some(from) = from {
            w = w.plain(format!(" from {from}"));
        }
    }
    if facts["kind"] == "pgArchive" {
        if let Some(made) = facts["made"].as_str().and_then(|m| m.get(..16)) {
            w = w.plain(format!(", made {made}"));
        }
        if let Some(n) = facts["objects"]["tables"].as_u64() {
            w = w.plain(format!(": {}", count(n, "table", "tables")));
        }
    }
    w = w.plain(".");
    if facts["dataOnly"] == true {
        w = w.plain(" Data only.");
    }
    w
}

/// An archive whose table list dbee could not read: it imports the whole file.
pub(crate) fn tables_unread(facts: &Json) -> bool {
    facts["kind"] == "pgArchive" && !facts["tables"].is_array()
}

/// `1 table`, `48 tables`.
fn count(n: u64, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{} {many}", thousands(n)) }
}

/// The grey line for a file from a newer server than this one (`olderTarget`).
fn older_line(facts: &Json, connection: &str) -> Option<Words> {
    let o = &facts["olderTarget"];
    let (file, server) = (o["file"].as_str()?, o["server"].as_str()?);
    // The same product on both sides reads as the server's version alone.
    let product = |s: &str| s.rsplit_once(' ').map(|(p, _)| p.to_owned());
    let runs = match (product(file), server.rsplit_once(' ')) {
        (Some(a), Some((b, v))) if a == b => v.to_owned(),
        _ => server.to_owned(),
    };
    Some(
        Words::from(format!("It comes from {file} and "))
            .name(connection)
            .plain(format!(" runs {runs}: dbee will try, and if it fails nothing changes.")),
    )
}

/// What a file that fits is trusted with: its statements run with every right of the account
/// that imports it (on SQLite, as written), as a program would.
fn trust_line(sqlite: bool, connection: &str) -> Words {
    let runs = if sqlite {
        Words::from("Its statements run as they are written.")
    } else {
        Words::from("Its statements run on ").name(connection).plain(" with every right of the account dbee signs in as.")
    };
    runs.plain(" Import only a file you trust, as you would run a program.")
}

/// What stops the file under FILE: the first line (danger) and what to do (small), from its facts.
pub(crate) fn file_error(facts: &Json) -> Option<(Words, Option<String>)> {
    if facts["fits"] == false {
        let why = facts["why"]["message"].as_str().filter(|w| !w.is_empty()).unwrap_or("This file can't go into this connection.");
        return Some((Words::from(why), facts["whatToDo"]["message"].as_str().map(str::to_owned)));
    }
    if facts["complete"] == false {
        let tool = facts["madeBy"]["tool"].as_str().filter(|t| !t.is_empty());
        let first = match tool {
            Some(t) => Words::from("This file is cut short: it lacks the last line ").name(t).plain(" writes."),
            None => Words::from("This file is cut short."),
        };
        return Some((first, Some("Export it again, or copy the whole file.".to_owned())));
    }
    None
}

/// REPLACE's sentence for a file with `facts` replacing `database`, `ticked` of its tables
/// when fewer than all.
pub(crate) fn replace_sentence(facts: &Json, database: &str, ticked: Option<usize>) -> Words {
    let archive = facts["kind"] == "pgArchive";
    let n = |k: &str| facts["objects"][k].as_u64().unwrap_or(0);
    if facts["dataOnly"] == true {
        let what = match (archive, ticked) {
            (_, Some(t)) => format!("the {} ticked", count(t as u64, "table", "tables")),
            (true, None) => format!("the {}", count(n("tables"), "table", "tables")),
            _ => "the tables".to_owned(),
        };
        return Words::from(format!("Empties {what} this file fills in "))
            .name(database)
            .plain(" and fills them from the file. Their structure stays.");
    }
    let what = match (archive, ticked) {
        (_, Some(t)) => format!("the {} ticked", count(t as u64, "table", "tables")),
        (true, None) => {
            let parts: Vec<String> = [("tables", "table", "tables"), ("views", "view", "views"), ("routines", "function", "functions")]
                .iter()
                .filter(|(k, ..)| n(k) > 0)
                .map(|(k, one, many)| count(n(k), one, many))
                .collect();
            format!("the {} the file brings", and_list(&parts))
        }
        _ => "the tables, views and functions this file makes".to_owned(),
    };
    let from = if archive || ticked.is_some() { " from " } else { " in " };
    Words::from(format!("Drops {what}{from}"))
        .name(database)
        .plain(", with their rows, and makes them again from the file. Everything else in ")
        .name(database)
        .plain(" stays.")
}

/// `a`, `a and b`, `a, b and c`.
pub(crate) fn and_list(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Draws the dialog for `form` and acts on it.
pub(crate) fn draw(ctx: &egui::Context, form: &mut ImportForm, pickers: &mut picker::Pickers, tags: &mut Tags) -> Act {
    if form.file.picked(pickers) {
        form.file.typed = true;
        form.read_again();
    }
    if form.target.picked(pickers) {
        form.target.typed = true;
    }
    let short = ctx.content_rect().height() < SHORT_WINDOW;
    let tool = form.tool();
    let says = tool_says(&tool, "pg_restore", &form.server).refused_pick(form.tool_pick.refused.as_deref());
    let mut asked = form.tool_pick.picked(pickers).map_or(Act::None, |path| Act::SetTool(Some(path)));
    let (mut choose, mut choose_target, mut entered) = (false, false, false);
    // What the file goes into: a new database (or file) on the connection, or the database
    // REPLACE replaces.
    let end = if form.server.is_empty() { ".".to_owned() } else { format!(", {}.", form.server) };
    let text = match form.into {
        Some("new") if form.sqlite() => Words::from("Into a new file").plain(end),
        Some("new") => Words::from("Into a new database on ").name(form.connection_name.as_str()).plain(end),
        _ => Words::from("Into ").name(form.database.as_str()).plain(" on ").name(form.connection_name.as_str()).plain(end),
    };
    let replace = form.into == Some("replace");
    let id = egui::Id::new("dbee-dialog").with("importDatabase");
    let t = theme::tokens(ctx);
    let main = if replace { Button::danger("Replace", "dialog-ok") } else { Button::primary("Import", "dialog-ok") };
    let mut shown_dialog = dialog::Dialog::new(id, "Import database").text(text.clone()).body(|ui, buttons| {
        ui.spacing_mut().item_spacing.y = 0.0;
        // A tool state that stops the import comes first, so a short window shows it too.
        let first = says.off.is_some();
        if first {
            tool_part(ui, &says, false, tags, &mut asked);
            ui.add_space(DIALOG_BODY_GAP);
        }
        label(ui, "File", |_| {});
        // FILE's own error (a path, the picker), else what stops the file.
        let facts_error = form.facts.as_ref().and_then(file_error);
        let stops = form.unread.clone().map(|u| (Words::from(u), None)).or(facts_error);
        let path_error = form.file.error.clone();
        if path_error.is_none() {
            form.file.error = stops.as_ref().map(|(w, _)| w.to_string());
        }
        let row = form.file.row(ui, "dialog-file", tags);
        if path_error.is_none() {
            form.file.error = None;
        }
        if !form.focused {
            form.focused = true;
            ui.ctx().memory_mut(|m| m.request_focus(egui::Id::new("dialog-file")));
        }
        if row.changed {
            form.file.typed = true;
            form.file.error = None;
            form.read_again();
        }
        entered |= row.entered;
        choose = row.choose;
        match (&stops, &form.facts) {
            (Some((_, Some(what))), _) if path_error.is_none() => {
                let r = ui.add(egui::Label::new(Text::Small.rich(what.as_str()).color(t.text_muted)).wrap());
                tags.tag_value("dialog-file-what-to-do", &r, what.as_str());
            }
            (None, Some(facts)) => {
                ui.add_space(4.0);
                let line = fact_line(facts);
                let r = ui.add(egui::Label::new(line.small_job(t.text_muted)).wrap());
                tags.tag_value("dialog-file-facts", &r, line.to_string());
                if let Some(older) = older_line(facts, &form.connection_name) {
                    let r = ui.add(egui::Label::new(older.small_job(t.text_muted)).wrap());
                    tags.tag_value("dialog-older-target", &r, older.to_string());
                }
                // Read before INTO and the main button: whose rights the file's statements run with.
                ui.add_space(FIELD_GAP);
                let trust = trust_line(form.sqlite(), &form.connection_name);
                let r = ui.add(egui::Label::new(trust.small_job(t.text)).wrap());
                tags.tag_value("dialog-trust", &r, trust.to_string());
            }
            (None, None) if form.reading.is_some() => {
                ui.add_space(4.0);
                let line = Words::from("Reading ").name(form.file_name()).plain("…");
                let r = ui.add(egui::Label::new(line.small_job(t.text_muted)).wrap());
                tags.tag_value("dialog-file-facts", &r, "reading");
            }
            _ => {}
        }
        ui.add_space(DIALOG_BODY_GAP);
        label(ui, "Into", |_| {});
        let mut into = form.into;
        let seg = Segmented::caps(&mut into, &INTO).show(ui);
        tags.tag_value("dialog-into", &seg.row, json!(form.into));
        for ((v, _), r) in INTO.iter().zip(&seg.segments) {
            let (tag, hover) = match *v {
                Some("new") => ("dialog-into-new", NEW_HOVER.to_owned()),
                _ => ("dialog-into-replace", format!("Drops what the file brings from {} and makes it again from the file.", form.database)),
            };
            let r = r.clone().hint(hover);
            tags.tag(tag, &r);
        }
        // NEW DATABASE just chosen: NAME comes into view, also in a short window.
        let to_name = into != form.into;
        form.into = into;
        match form.into {
            Some("new") if form.sqlite() => {
                ui.add_space(DIALOG_BODY_GAP);
                label(ui, "New file", |_| {});
                let row = form.target.row(ui, "dialog-target-file", tags);
                if row.changed {
                    form.target.typed = true;
                    form.target.error = None;
                }
                entered |= row.entered;
                choose_target = row.choose;
            }
            Some("new") => {
                ui.add_space(DIALOG_BODY_GAP);
                label(ui, "Name", |_| {});
                let empty = form.name.trim().is_empty() && form.named;
                let input = Input::data(&mut form.name).id(egui::Id::new("dialog-name")).desired_width(NAME_W).error(empty);
                let field = Field::unlabelled(input).error(empty.then_some(NO_NAME)).show(ui);
                if field.input.changed() {
                    form.named = true;
                }
                entered |= field.input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                tags.tag_value("dialog-name", &field.input, form.name.as_str());
                if to_name {
                    field.input.scroll_to_me(None);
                }
            }
            Some(_) => {
                ui.add_space(DIALOG_BODY_GAP);
                let narrowed = form.narrowed().map(|t| t.len());
                let facts = form.facts.clone().unwrap_or_default();
                let sentence = replace_sentence(&facts, &form.database, narrowed);
                let r = ui.add(egui::Label::new(sentence.job(t.text)).wrap());
                tags.tag_value("dialog-replace-sentence", &r, sentence.to_string());
                ui.add_space(FIELD_GAP);
                let kept = if form.mysql() { KEPT_MYSQL } else { KEPT };
                let r = ui.add(egui::Label::new(Text::Small.rich(kept).color(t.text_muted)).wrap());
                tags.tag_value("dialog-replace-kept", &r, kept);
            }
            None => {}
        }
        if !form.tables.is_empty() {
            ui.add_space(DIALOG_BODY_GAP);
            let items: Vec<ListItem<'_>> = form.tables.iter().map(|(s, n)| ListItem { schema: Some(s.as_str()), name: n }).collect();
            let rows = if short { CHECK_LIST_SHORT_ROWS } else { CHECK_LIST_ROWS };
            let list = CheckList::new("import-database-tables", "Tables", &items, &mut form.ticked).rows(rows).show(ui);
            check_list::tag(tags, "dialog-tables", &items, &form.ticked, &list);
            if form.ticked.contains(&false) && form.ticked.contains(&true) {
                ui.add_space(FIELD_GAP);
                ui.add(egui::Label::new(Text::Small.rich(ONLY_TABLES).color(t.text_muted)).wrap());
            }
        }
        if form.tables.is_empty() && form.facts.as_ref().is_some_and(tables_unread) {
            ui.add_space(DIALOG_BODY_GAP);
            let r = ui.add(egui::Label::new(Text::Small.rich(TABLES_UNREAD).color(t.text_muted)).wrap());
            tags.tag_value("dialog-tables-unread", &r, TABLES_UNREAD);
        }
        if !form.sqlite() && form.facts.is_some() {
            ui.add_space(DIALOG_BODY_GAP);
            let has_owners = form.facts.as_ref().is_some_and(|f| f["hasOwners"] == true);
            let r = ui.add_enabled(has_owners, Checkbox::new(&mut form.keep_owners, "Keep owners and grants"));
            let mut hover = if !has_owners {
                OWNERS_NONE.to_owned()
            } else if form.mysql() {
                OWNERS_MYSQL.to_owned()
            } else {
                OWNERS_PG.to_owned()
            };
            if replace && has_owners {
                hover = format!("{hover}\n{OWNERS_REPLACE}");
            }
            let r = if has_owners { r.hint(hover) } else { r.hint_disabled(hover) };
            tags.tag_value("dialog-keep-owners", &r, form.keep_owners);
        }
        if !first {
            tool_part(ui, &says, false, tags, &mut asked);
        }
        buttons[0].enabled = form.off().is_none() && says.off.is_none();
    });
    shown_dialog = shown_dialog.buttons([main, Button::outline("Cancel", "dialog-cancel")]);
    if !replace {
        shown_dialog = shown_dialog.enter_presses_main();
    }
    let shown = shown_dialog.show(ctx);
    if let Some(r) = &shown.text {
        tags.tag_value_as("dialog-text", r, text.to_string(), true);
    }
    let why_off = form.off().or_else(|| says.off.clone());
    for (button, r) in &shown.buttons {
        let r = match (&why_off, button.tag) {
            (Some(why), "dialog-ok") => r.clone().hint_disabled(why.as_str()),
            _ => r.clone(),
        };
        let value = if button.tag == "dialog-ok" {
            json!({ "label": button.label, "style": if replace { "danger" } else { "primary" } })
        } else {
            json!(button.label)
        };
        tags.tag_value_as(button.tag, &r, value, button.enabled);
    }
    let live = shown.buttons.first().is_some_and(|(b, _)| b.enabled);
    if choose {
        let ask = form.ask();
        form.file.choose(pickers, ask, ctx);
    }
    if choose_target {
        let dir = form.target.path().parent().map(Path::to_path_buf);
        let name = form.target.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let ask = Ask { title: "New SQLite file", wanted: Wanted::Save { name }, dir, filters: vec![("SQLite".to_owned(), &["sqlite", "db"])] };
        form.target.choose(pickers, ask, ctx);
    }
    // Enter in a field presses IMPORT; REPLACE only when it has the keyboard (the dialog's own).
    let enter = (entered && !replace) || shown.entered;
    let run = |form: &ImportForm| match form.params() {
        Ok(params) => Act::Export(params),
        Err(_) => Act::None,
    };
    if matches!(asked, Act::ChooseTool) {
        form.tool_pick.choose(pickers, "pg_restore", ctx);
        asked = Act::None;
    }
    match shown.pressed {
        Some(1) => Act::Cancel,
        Some(0) => run(form),
        _ if enter && live => run(form),
        _ => asked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive() -> Json {
        json!({ "kind": "pgArchive", "compressed": false, "source": { "engine": "PostgreSQL", "version": "18.7", "database": "shop" },
                "madeBy": { "tool": "pg_dump", "version": "18.7" }, "made": "2026-12-04 14:32:00", "complete": true, "hasDrops": true,
                "hasOwners": true, "dataOnly": false, "fits": true, "why": null, "whatToDo": null, "tool": null,
                "objects": { "tables": 48, "views": 3, "routines": 2, "triggers": 0, "events": 0 },
                "tables": [{ "schema": "public", "table": "orders" }] })
    }

    /// An archive whose table list dbee could not read lists nothing and says it imports whole;
    /// one that lists its tables, and a plain file, do not say it.
    #[test]
    fn an_archive_without_its_table_list_says_it_imports_whole() {
        let mut unread = archive();
        unread.as_object_mut().unwrap().remove("tables");
        assert!(tables_unread(&unread));
        assert!(!tables_unread(&archive()));
        assert!(!tables_unread(&plain()));
    }

    fn plain() -> Json {
        json!({ "kind": "pgSql", "compressed": false, "source": { "engine": "PostgreSQL", "version": "18.7", "database": "shop" },
                "madeBy": { "tool": "pg_dump", "version": "18.7" }, "made": null, "complete": true, "hasDrops": true, "hasOwners": true,
                "dataOnly": false, "fits": true, "why": null, "whatToDo": null, "tool": null })
    }

    #[test]
    fn the_fact_line_says_what_the_file_is() {
        assert_eq!(fact_line(&archive()).to_string(), "Archive of shop from PostgreSQL 18.7, made 2026-12-04 14:32: 48 tables.");
        assert_eq!(fact_line(&plain()).to_string(), "Plain SQL of shop from PostgreSQL 18.7.");
        let mut gz = plain();
        gz["compressed"] = json!(true);
        gz["dataOnly"] = json!(true);
        assert_eq!(fact_line(&gz).to_string(), "Plain SQL, gzip-compressed, of shop from PostgreSQL 18.7. Data only.");
        let mysql = json!({ "kind": "mysqlSql", "source": { "engine": "MySQL", "version": "8.0.46", "database": "app-db-1" } });
        assert_eq!(fact_line(&mysql).to_string(), "Plain SQL of app-db-1 from MySQL 8.0.46.");
        assert_eq!(fact_line(&json!({ "kind": "sqliteSql" })).to_string(), "Plain SQL for SQLite.");
        assert_eq!(fact_line(&json!({ "kind": "sql" })).to_string(), "Plain SQL.");
    }

    #[test]
    fn a_newer_servers_file_says_it_will_be_tried() {
        let mut f = archive();
        f["olderTarget"] = json!({ "file": "PostgreSQL 18", "server": "PostgreSQL 14" });
        assert_eq!(
            older_line(&f, "Shop local").map(|w| w.to_string()).as_deref(),
            Some("It comes from PostgreSQL 18 and Shop local runs 14: dbee will try, and if it fails nothing changes.")
        );
        f["olderTarget"] = json!({ "file": "MariaDB 13", "server": "MySQL 8.0" });
        assert!(older_line(&f, "x").is_some_and(|w| w.to_string().contains("runs MySQL 8.0:")));
        assert!(older_line(&archive(), "x").is_none());
    }

    #[test]
    fn a_file_that_does_not_fit_or_is_cut_short_says_why() {
        let mut f = plain();
        f["complete"] = json!(false);
        let (why, what) = file_error(&f).unwrap();
        assert_eq!(why.to_string(), "This file is cut short: it lacks the last line pg_dump writes.");
        assert_eq!(what.as_deref(), Some("Export it again, or copy the whole file."));
        let mut f = plain();
        f["fits"] = json!(false);
        f["why"] = json!({ "code": "otherEngine", "message": "This file is a MySQL dump; this connection is PostgreSQL." });
        f["whatToDo"] = json!({ "code": "useOtherConnection", "message": "Import it into a MySQL connection." });
        let (why, what) = file_error(&f).unwrap();
        assert_eq!(why.to_string(), "This file is a MySQL dump; this connection is PostgreSQL.");
        assert_eq!(what.as_deref(), Some("Import it into a MySQL connection."));
        let mut f = plain();
        f["complete"] = json!(null);
        assert!(file_error(&f).is_none(), "a file with no known trailer says nothing");
    }

    #[test]
    fn the_replace_sentence_has_three_forms() {
        assert_eq!(
            replace_sentence(&archive(), "shop", None).to_string(),
            "Drops the 48 tables, 3 views and 2 functions the file brings from shop, with their rows, and makes them again from the file. Everything else in shop stays."
        );
        assert_eq!(
            replace_sentence(&archive(), "shop", Some(2)).to_string(),
            "Drops the 2 tables ticked from shop, with their rows, and makes them again from the file. Everything else in shop stays."
        );
        assert_eq!(
            replace_sentence(&plain(), "shop", None).to_string(),
            "Drops the tables, views and functions this file makes in shop, with their rows, and makes them again from the file. Everything else in shop stays."
        );
        let mut data = plain();
        data["dataOnly"] = json!(true);
        assert_eq!(
            replace_sentence(&data, "shop", None).to_string(),
            "Empties the tables this file fills in shop and fills them from the file. Their structure stays."
        );
    }

    #[test]
    fn new_databases_name_comes_from_the_files_database_and_day() {
        assert_eq!(suggested_name(&archive()), "shop_2026_12_04");
        assert_eq!(suggested_name(&plain()), "shop");
        assert_eq!(suggested_name(&json!({ "source": { "database": "App-DB" } })), "app_db");
        assert_eq!(suggested_name(&json!({ "source": null })), "");
        assert_eq!(suggested_name(&json!({ "source": { "database": "Ärger" } })), "ärger", "every letter lowercased");
        let long = suggested_name(&json!({ "source": { "database": "é".repeat(40) }, "made": "2026-12-04T14:32:00Z" }));
        assert!(long.len() <= 63 && long.chars().all(|c| c == 'é'), "cut at 63 bytes on a character: {long}");
    }

    #[test]
    fn the_params_follow_the_choices() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("shop.dump");
        form.file.text = path.display().to_string();
        assert_eq!(form.next_read(), None, "no file there yet");
        std::fs::write(&path, b"PGDMP").unwrap();
        form.file.forget();
        assert_eq!(form.next_read(), Some(path.clone()));
        form.reading(None);
        assert_eq!(form.next_read(), None, "read once");
        form.inspected(&path.display().to_string(), &Ok(archive()));
        assert_eq!(form.params(), Err(CHOOSE_INTO.to_owned()), "nothing chosen at first");
        form.into = Some("new");
        let p = form.params().unwrap();
        assert_eq!((p["into"].clone(), p["name"].clone(), p["keepOwners"].clone()), (json!("new"), json!("shop_2026_12_04"), json!(false)));
        assert!(p.get("tables").is_none(), "every table: no list");
        form.into = Some("replace");
        let p = form.params().unwrap();
        assert!(p.get("name").is_none() && p.get("database").is_none(), "PostgreSQL replaces the open database");
        form.ticked = vec![false];
        assert_eq!(form.params(), Err(TICK_ONE.to_owned()));
    }

    /// While an interrupted replace of this database waits for UNDO, REPLACE is off with the
    /// reason; NEW DATABASE is not.
    #[test]
    fn replace_waits_for_the_undo_of_an_interrupted_one() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "app-db-1", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::MySql), ("App", "MySQL 8.4.3"), "", None, None);
        let path = home.home.join("app.sql");
        std::fs::write(&path, b"-- MySQL dump").unwrap();
        form.file.text = path.display().to_string();
        form.inspected(&path.display().to_string(), &Ok(plain()));
        form.into = Some("replace");
        assert!(form.params().is_ok(), "nothing listed: REPLACE may run");
        form.interrupted = true;
        assert_eq!(form.params(), Err("An earlier import into app-db-1 was interrupted: undo it first.".to_owned()));
        form.into = Some("new");
        form.name = "app_copy".into();
        assert!(form.params().is_ok(), "a new database is not held up");
    }
}
