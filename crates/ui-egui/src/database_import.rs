//! Import Database…: `database.import`'s `importDatabase` dialog, from the File menu and the
//! tree's database row. An import always makes a new database (on SQLite a new file).
//!
//! Title `Import database`; a text line naming where the new database goes (`Into a new database
//! on Shop local, PostgreSQL 18.7.`; on SQLite `Into a new file`); FILE with CHOOSE (a file to
//! read: `.dump`, `.backup`, `.sql` and `.gz` on PostgreSQL, `.sql` and `.gz` elsewhere, then all
//! files). Each file FILE settles on is read by `database.inspectFile`, and its facts say what the
//! file is in one grey line under FILE (`Archive of shop from PostgreSQL 18.7, made 2026-12-04
//! 14:32: 48 tables.`, `Plain SQL, gzip-compressed, of shop from PostgreSQL 18.7.`, `Plain SQL.
//! dbee doesn't know what made it: psql runs it as written.`, `SQLite database file: SQLite copies
//! it whole into the new file.`), with a second one when it comes from a newer server. Under them
//! one plain line names the program that runs the file and says it runs like a script with the
//! connection's rights (`psql runs this file like a script, with your connection's rights: import
//! only a file you trust.`). A file that does not fit, or is cut short, says why under FILE
//! instead, in the engine's words, and the main button is off.
//!
//! NAME names the new database (on SQLite NEW FILE names the file to make); a file read that fits
//! brings it into view. An archive lists its tables, all ticked, and offers "Keep owners and
//! grants" (off); a plain PostgreSQL file says its owners and grants are applied as written. The
//! tool is the one the file's facts name (`tool`, the engine's tool state for every server
//! engine: `pg_restore and psql` for an archive, `psql`, `mysql` or `mariadb` for plain SQL): its
//! line, block, sandbox or refusal line stand under the rest, as Export Database… draws them, and
//! first in the body when they stop the import. Why IMPORT is off stands under the fields when no
//! other line says it. Enter in a field presses IMPORT.
//!
//! Automation ids: `dialog-text`, `dialog-file`, `dialog-file-error`, `dialog-file-what-to-do`,
//! `dialog-choose`, `dialog-file-facts` (value: the line, or `reading`), `dialog-older-target`,
//! `dialog-trust`, `dialog-name`, `dialog-name-error`, `dialog-target-file`, `dialog-tables-*`, `dialog-tables-unread`
//! (an archive whose table list dbee can't read), `dialog-keep-owners`, `dialog-owners` (a plain
//! PostgreSQL file's line), the tool's ids as Export Database… has them, `dialog-off` (value: why
//! IMPORT is off), `dialog-ok`, `dialog-cancel`; `dialog-body` while the body scrolls (the
//! scrolling body, a stop of Tab).

use std::path::{Path, PathBuf};

use dbee_config::DbKind;
use dbee_engine::{EngineError, JobId, Json};
use serde_json::json;

use crate::automation::Tags;
use crate::components::check_list::{self, CheckList, Item as ListItem};
use crate::components::checkbox::Checkbox;
use crate::components::dialog::{self, Button};
use crate::components::input::{Field, Input, label};
use crate::components::tooltip::Hint;
use crate::connections::tilde;
use crate::database_dialogs::{Act, ONLY_TABLES, Tool, ToolPick, tool_part, tool_says};
use crate::export_dialog::{FileField, SHORT_WINDOW, TICK_ONE, default_folder};
use crate::picker::{self, Ask, Wanted};
use crate::theme::size::{CHECK_LIST_ROWS, CHECK_LIST_SHORT_ROWS, DIALOG_BODY_GAP, FIELD_GAP};
use crate::theme::{self, Text, Words};
use crate::tree::thousands;

const CHOOSE_FILE: &str = "Choose a file to import.";
const NO_NAME: &str = "A name can't be empty.";
const NO_TARGET: &str = "Choose where the new file goes.";
const NO_FILE: &str = "There is no file at FILE.";
/// In place of TABLES for an archive whose table list dbee can't read.
const TABLES_UNREAD: &str = "dbee can't pick tables from this archive: it imports the whole file.";
const OWNERS_PG: &str =
    "Off: what the file makes belongs to you, and its GRANTs don't run. On: the file's owners and grants, which must exist on this server.";
/// A plain PostgreSQL file's line in place of Keep owners and grants: psql runs it as written.
const OWNERS_AS_WRITTEN: &str = "Owners and grants are applied as written: the roles must exist on this server.";
/// NAME's width.
const NAME_W: f32 = 240.0;

/// The import database dialog's state.
#[derive(Debug)]
pub(crate) struct ImportForm {
    connection: Json,
    kind: Option<DbKind>,
    /// The connection's name and its server (`PostgreSQL 18.7`).
    connection_name: String,
    server: String,
    file: FileField,
    folder: PathBuf,
    /// FILE as last read by `database.inspectFile`, the job reading it, and what it answered.
    read: Option<String>,
    pub(crate) reading: Option<JobId>,
    facts: Option<Json>,
    /// Why the file could not be read.
    unread: Option<String>,
    /// The new database's name; `named`: one was typed, so the file's facts no longer name it.
    name: String,
    named: bool,
    /// Why IMPORT was refused for NAME, until NAME is typed in again.
    name_error: Option<String>,
    /// On SQLite: the file to make.
    target: FileField,
    /// An archive's tables, and which are ticked.
    tables: Vec<(String, String)>,
    ticked: Vec<bool>,
    keep_owners: bool,
    /// The keyboard has been put on FILE.
    focused: bool,
    /// A file read that fits: NAME (on SQLite NEW FILE) comes into view in the next frame.
    to_name: bool,
    /// CHOOSE TOOL… and CHANGE.
    pub(crate) tool_pick: ToolPick,
    /// The `database.setTool` job CHANGE or SEARCH AGAIN started: the file and its tool are read
    /// again once it ends ([`ImportForm::tool_set`]), as a read started before would find the
    /// pick as it was.
    pub(crate) setting: Option<JobId>,
}

impl ImportForm {
    /// The form for `database.import`'s dialog data `data` on a connection of `kind` named
    /// `connection_name` to `server`; `database` the connection's when the data names none (on
    /// SQLite the file's stem, which names the new file), `open_file` the SQLite file open;
    /// `allowed` the isolated run's folders.
    pub(crate) fn new(
        data: &Json,
        kind: Option<DbKind>,
        (connection_name, server): (&str, &str),
        database: &str,
        open_file: Option<&Path>,
        allowed: Option<Vec<PathBuf>>,
    ) -> ImportForm {
        let folder = data["folder"].as_str().map(PathBuf::from).or_else(default_folder).unwrap_or_default();
        let database = data["database"].as_str().filter(|d| !d.is_empty()).unwrap_or(database);
        let target = open_file
            .and_then(Path::parent)
            .map(|dir| tilde(&dir.join(format!("{}-import.sqlite", database)).display().to_string()))
            .unwrap_or_default();
        ImportForm {
            connection: data["connection"].clone(),
            kind,
            connection_name: connection_name.to_owned(),
            server: server.to_owned(),
            file: FileField::default().within(allowed.clone()),
            folder,
            read: None,
            reading: None,
            facts: None,
            unread: None,
            name: String::new(),
            named: false,
            name_error: None,
            target: FileField::new(target).within(allowed),
            tables: Vec::new(),
            ticked: Vec::new(),
            keep_owners: false,
            focused: false,
            to_name: false,
            tool_pick: ToolPick::default(),
            setting: None,
        }
    }

    pub(crate) fn connection(&self) -> &Json {
        &self.connection
    }

    fn sqlite(&self) -> bool {
        self.kind == Some(DbKind::Sqlite)
    }

    /// The path `database.inspectFile` should read now: FILE when it names a file not read yet
    /// and no read runs. A path the dialog may not look at is left to the engine to read.
    pub(crate) fn next_read(&mut self) -> Option<PathBuf> {
        let text = self.file.text.trim();
        if text.is_empty() || self.reading.is_some() || self.setting.is_some() || self.read.as_deref() == Some(text) || self.no_file().is_some() {
            return None;
        }
        self.file.whole().ok()
    }

    /// Why FILE names no file the dialog can read: not a whole path, no such folder, or no file
    /// there (asked of the file system each time, so a file put there later is read).
    fn no_file(&self) -> Option<&'static str> {
        match self.file.whole() {
            Err(why) => Some(why),
            Ok(path) => (self.file.may_look(&path) && !path.is_file()).then_some(NO_FILE),
        }
    }

    /// The read of FILE started (`job`, or answered at once when `None`): what an earlier file
    /// said goes.
    pub(crate) fn reading(&mut self, job: Option<JobId>) {
        self.facts = None;
        self.unread = None;
        self.read = Some(self.file.text.trim().to_owned());
        self.reading = job;
    }

    /// The `database.setTool` job `job` ended, having refused the pick for `refused` or not: the
    /// file is read again, its tool with it, and the refusal shows in the tool's place. `false`
    /// for a job the form did not start.
    pub(crate) fn tool_set(&mut self, job: JobId, refused: Option<String>) -> bool {
        if self.setting != Some(job) {
            return false;
        }
        self.setting = None;
        self.read_again();
        self.tool_pick.refused = refused;
        true
    }

    /// LOOK AGAIN: FILE is read again, and with it the tool it needs.
    pub(crate) fn read_again(&mut self) {
        self.read = None;
        self.facts = None;
        self.unread = None;
        self.tables.clear();
        self.ticked.clear();
    }

    /// `database.inspectFile` of `path`, run as `job` (`None` when it answered at once), answered
    /// `result`. Only the answer to the latest read is taken, and only while FILE still names its
    /// file: any other answer is dropped, and a read of what FILE names now follows
    /// ([`ImportForm::next_read`]). An archive's tables come all ticked.
    pub(crate) fn inspected(&mut self, path: &str, job: Option<JobId>, result: &Result<Json, EngineError>) {
        if job != self.reading {
            return;
        }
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
                    self.name = facts["suggestedName"].as_str().unwrap_or_default().to_owned();
                }
                if !archive(facts) {
                    self.keep_owners = false;
                }
                self.to_name = file_error(facts).is_none();
                self.facts = Some(facts.clone());
            }
            Err(e) => self.unread = Some(crate::app::notice_text(e)),
        }
    }

    /// The tool state of the program an import of the file runs, as its facts say (`tool`):
    /// none on SQLite and for a file that does not fit; looked for while a pick is kept or
    /// forgotten.
    pub(crate) fn tool(&self) -> Tool {
        if self.setting.is_some() {
            return Tool::Asking;
        }
        match self.facts.as_ref().map(|f| &f["tool"]) {
            Some(t) if t.is_object() => Tool::Known(t.clone()),
            _ => Tool::None,
        }
    }

    /// The tool the file's tool state needs (`needs.tool`: `pg_restore`, `psql`, `mysql`,
    /// `mariadb`), for its line and CHOOSE TOOL…'s picker; empty without one.
    fn needed_tool(&self) -> String {
        self.facts.as_ref().and_then(|f| f["tool"]["needs"]["tool"].as_str()).unwrap_or_default().to_owned()
    }

    /// The family `database.setTool` takes for a folder picked for the file's tool, as its tool
    /// state names it.
    pub(crate) fn family(&self) -> Option<String> {
        self.facts.as_ref().and_then(|f| f["tool"]["family"].as_str()).map(str::to_owned)
    }

    /// The program that runs the file: SQLite itself, else the last one the chosen tool names
    /// (`pg_restore and psql`: psql runs what pg_restore writes); `None` while no tool is chosen.
    fn runner(&self) -> Option<Words> {
        if self.sqlite() {
            return Some(Words::from("SQLite"));
        }
        let chosen = self.facts.as_ref()?["tool"]["chosen"]["tool"].as_str()?;
        let program = chosen.rsplit(" and ").next().map(str::trim).filter(|t| !t.is_empty())?;
        Some(Words::from("").name(program))
    }

    /// The tables ticked, when fewer than all.
    fn narrowed(&self) -> Option<Vec<Json>> {
        self.ticked
            .contains(&false)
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
        let Some(facts) = &self.facts else { return Some(self.no_file().map_or_else(|| format!("Reading {}.", self.file_name()), str::to_owned)) };
        if let Some((why, _)) = file_error(facts) {
            return Some(why.to_string());
        }
        if !self.sqlite() && self.name.trim().is_empty() {
            return Some(NO_NAME.to_owned());
        }
        if self.sqlite() && self.target.text.trim().is_empty() {
            return Some(NO_TARGET.to_owned());
        }
        if !self.ticked.is_empty() && !self.ticked.contains(&true) {
            return Some(TICK_ONE.to_owned());
        }
        None
    }

    /// Why IMPORT is off when no other line says it, for the line under the fields: FILE empty,
    /// NAME or NEW FILE empty before anything was typed there, no table ticked, FILE naming no
    /// file. A file being read, unread or unfit says so under FILE, a NAME emptied by typing under
    /// NAME.
    fn off_unsaid(&self) -> Option<&'static str> {
        if self.file.text.trim().is_empty() {
            return Some(CHOOSE_FILE);
        }
        if self.facts.is_none() && self.unread.is_none() {
            return self.no_file();
        }
        let facts = self.facts.as_ref().filter(|_| self.unread.is_none())?;
        if file_error(facts).is_some() {
            return None;
        }
        if !self.sqlite() && self.name.trim().is_empty() {
            return (!self.named).then_some(NO_NAME);
        }
        if self.sqlite() && self.target.text.trim().is_empty() {
            return Some(NO_TARGET);
        }
        (!self.ticked.is_empty() && !self.ticked.contains(&true)).then_some(TICK_ONE)
    }

    fn file_name(&self) -> String {
        self.file.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// The params IMPORT runs `database.import` with, or why not yet.
    pub(crate) fn params(&self) -> Result<Json, String> {
        if let Some(why) = self.off() {
            return Err(why);
        }
        let path = self.file.whole().map_err(str::to_owned)?;
        let mut params = json!({ "connection": self.connection, "path": path });
        if self.sqlite() {
            params["file"] = json!(self.target.whole().map_err(str::to_owned)?);
        } else {
            params["name"] = json!(self.name.trim());
        }
        if self.facts.as_ref().is_some_and(archive) {
            params["keepOwners"] = json!(self.keep_owners);
        }
        if let Some(tables) = self.narrowed() {
            params["tables"] = Json::Array(tables);
        }
        Ok(params)
    }

    /// IMPORT was refused at once with `e`: an error about NAME (the engine's `data.param`)
    /// shows under NAME, one about a path under FILE, and the dialog stays (`true`).
    pub(crate) fn refused(&mut self, e: &EngineError) -> bool {
        if e.data()["param"] == "name" {
            self.name_error = Some(crate::app::notice_text(e));
            return true;
        }
        self.file.refused(e)
    }

    fn ask(&self) -> Ask {
        let exts: &'static [&'static str] = if self.kind == Some(DbKind::Postgres) { &["dump", "backup", "sql", "gz"] } else { &["sql", "gz"] };
        let dir = self.file.path().parent().filter(|p| p.is_dir()).map(Path::to_path_buf).or_else(|| Some(self.folder.clone()));
        Ask { title: "Import database from", wanted: Wanted::Open, dir, filters: vec![("Database files".to_owned(), exts)] }
    }
}

/// A PostgreSQL archive: the one kind of file whose tables can be picked and whose owners and
/// grants can be left out.
fn archive(facts: &Json) -> bool {
    facts["kind"] == "pgArchive"
}

/// The fact line: what the file is, from its facts; for SQL no known tool made, that dbee doesn't
/// know what made it and that `runner` (the program that runs it, when one is chosen) runs it as
/// written.
pub(crate) fn fact_line(facts: &Json, runner: Option<&Words>) -> Words {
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
        "sqliteDatabase" => return Words::from("SQLite database file: SQLite copies it whole into the new file."),
        "sql" => {
            let w = Words::from(format!("Plain SQL{gz}. dbee doesn't know what made it"));
            return match runner {
                Some(r) => w.plain(": ").and(r).plain(" runs it as written."),
                None => w.plain("."),
            };
        }
        _ => Words::from(format!("Plain SQL{gz}")),
    };
    let known = facts["kind"] != "sqliteSql";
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
    w.plain(".")
}

/// An archive whose table list dbee could not read: it imports the whole file.
pub(crate) fn tables_unread(facts: &Json) -> bool {
    facts["kind"] == "pgArchive" && !facts["tables"].is_array()
}

/// `1 table`, `48 tables`.
pub(crate) fn count(n: u64, one: &str, many: &str) -> String {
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

/// What a file that fits is trusted with: `runner` runs it like a script, on a server with the
/// connection's rights; `None` for a SQLite database file, which is copied, not run.
fn trust_line(facts: &Json, runner: &Words, sqlite: bool) -> Option<Words> {
    if facts["kind"] == "sqliteDatabase" {
        return None;
    }
    let rights = if sqlite { "" } else { ", with your connection's rights" };
    Some(runner.clone().plain(format!(" runs this file like a script{rights}: import only a file you trust.")))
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

/// Scrolls the body until the field just drawn (NAME, NEW FILE) and a little below it show.
/// The view starts at the first of `tops`, the tops of the lines above the field, that is far
/// enough down, so the body's top edge cuts none of them in half; the least scroll that shows
/// the field when none is. The body's line spacing is 0, so the start lands on the top itself.
fn scroll_to_name(ui: &egui::Ui, tops: &[f32]) {
    let below = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(1.0, FIELD_GAP));
    let view = ui.clip_rect();
    let short = below.bottom() - view.bottom();
    match tops.iter().find(|top| short > 0.0 && **top - view.top() >= short) {
        Some(&top) => ui.scroll_to_rect(egui::Rect::from_min_size(egui::pos2(view.left(), top), egui::vec2(1.0, 1.0)), Some(egui::Align::Min)),
        None => ui.scroll_to_rect(below, None),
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
    let (tool, needed) = (form.tool(), form.needed_tool());
    let says = tool_says(&tool, &needed, &form.server).refused_pick(form.tool_pick.refused.as_deref());
    let runner = form.runner();
    let mut asked = form.tool_pick.picked(pickers).map_or(Act::None, |path| Act::SetTool(Some(path)));
    let (mut choose, mut choose_target, mut entered) = (false, false, false);
    // Where the file goes: a new database (or file) on the connection.
    let end = if form.server.is_empty() { ".".to_owned() } else { format!(", {}.", form.server) };
    let text = if form.sqlite() {
        Words::from("Into a new file").plain(end)
    } else {
        Words::from("Into a new database on ").name(form.connection_name.as_str()).plain(end)
    };
    let id = egui::Id::new("dbee-dialog").with("importDatabase");
    let t = theme::tokens(ctx);
    let shown = dialog::Dialog::new(id, "Import database")
        .text(text.clone())
        .body(|ui, buttons| {
            ui.spacing_mut().item_spacing.y = 0.0;
            // A tool state that stops the import comes first, so a short window shows it too.
            let first = says.off.is_some();
            if first {
                tool_part(ui, &says, None, tags, &mut asked);
                ui.add_space(DIALOG_BODY_GAP);
            }
            label(ui, "File", |_| {});
            // The tops of the lines between FILE's label and NAME: where a scroll to NAME may
            // start the view.
            let mut tops = vec![ui.cursor().top()];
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
                    let line = fact_line(facts, runner.as_ref());
                    let r = ui.add(egui::Label::new(line.small_job(t.text_muted)).wrap());
                    tags.tag_value("dialog-file-facts", &r, line.to_string());
                    tops.push(r.rect.top());
                    if let Some(older) = older_line(facts, &form.connection_name) {
                        let r = ui.add(egui::Label::new(older.small_job(t.text_muted)).wrap());
                        tags.tag_value("dialog-older-target", &r, older.to_string());
                        tops.push(r.rect.top());
                    }
                    // Read before the main button: what runs the file, and with whose rights.
                    if let Some(trust) = runner.as_ref().and_then(|r| trust_line(facts, r, form.sqlite())) {
                        ui.add_space(FIELD_GAP);
                        let r = ui.add(egui::Label::new(trust.small_job(t.text)).wrap());
                        tags.tag_value("dialog-trust", &r, trust.to_string());
                        tops.push(r.rect.top());
                    }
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
            tops.push(ui.cursor().top());
            if form.sqlite() {
                label(ui, "New file", |_| {});
                let row = form.target.row(ui, "dialog-target-file", tags);
                if row.changed {
                    form.target.typed = true;
                    form.target.error = None;
                }
                entered |= row.entered;
                choose_target = row.choose;
            } else {
                label(ui, "Name", |_| {});
                let empty = form.name.trim().is_empty() && form.named;
                let error = if empty { Some(NO_NAME) } else { form.name_error.as_deref() };
                let input = Input::data(&mut form.name).id(egui::Id::new("dialog-name")).desired_width(NAME_W).error(error.is_some());
                let field = Field::unlabelled(input).error(error).show(ui);
                if let (Some(e), Some(line)) = (error, &field.error) {
                    tags.tag_value("dialog-name-error", line, e);
                }
                if field.input.changed() {
                    form.named = true;
                    form.name_error = None;
                }
                entered |= field.input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                tags.tag_value("dialog-name", &field.input, form.name.as_str());
            }
            // A file read that fits: NAME (NEW FILE) and a little below it come into view, unless
            // the tool, first in the body, stops the import.
            if std::mem::take(&mut form.to_name) && says.off.is_none() {
                scroll_to_name(ui, &tops);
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
            match form.facts.as_ref().filter(|f| file_error(f).is_none()).map(|f| f["kind"].as_str().unwrap_or_default()) {
                Some("pgArchive") => {
                    ui.add_space(DIALOG_BODY_GAP);
                    let r = ui.add(Checkbox::new(&mut form.keep_owners, "Keep owners and grants")).hint(OWNERS_PG);
                    tags.tag_value("dialog-keep-owners", &r, form.keep_owners);
                }
                Some("pgSql") => {
                    ui.add_space(DIALOG_BODY_GAP);
                    let r = ui.add(egui::Label::new(Text::Small.rich(OWNERS_AS_WRITTEN).color(t.text_muted)).wrap());
                    tags.tag_value("dialog-owners", &r, OWNERS_AS_WRITTEN);
                }
                _ => {}
            }
            if !first {
                tool_part(ui, &says, None, tags, &mut asked);
            }
            // Why IMPORT is off, when nothing above says it.
            if let Some(why) = form.off_unsaid() {
                ui.add_space(DIALOG_BODY_GAP);
                let r = ui.add(egui::Label::new(Text::Small.rich(why).color(t.text_muted)).wrap());
                tags.tag_value("dialog-off", &r, why);
            }
            buttons[0].enabled = form.off().is_none() && says.off.is_none();
        })
        .buttons([Button::primary("Import", "dialog-ok"), Button::outline("Cancel", "dialog-cancel")])
        .enter_presses_main()
        .show(ctx);
    if let Some(r) = &shown.body {
        tags.tag("dialog-body", r);
    }
    let pressed = crate::dialogs::tagged_off(tags, &shown, &text, form.off().or_else(|| says.off.clone()).as_deref());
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
    // Enter in a field presses IMPORT.
    let enter = entered || shown.entered;
    let run = |form: &ImportForm| match form.params() {
        Ok(params) => Act::Export(params),
        Err(_) => Act::None,
    };
    if matches!(asked, Act::ChooseTool) {
        form.tool_pick.choose(pickers, &needed, ctx);
        asked = Act::None;
    }
    match pressed {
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
                "madeBy": { "tool": "pg_dump", "version": "18.7" }, "made": "2026-12-04 14:32:00", "complete": null,
                "fits": true, "why": null, "whatToDo": null, "tool": tool("pg_restore", "pg_restore and psql"),
                "objects": { "tables": 48, "views": 3, "routines": 2, "triggers": 0, "events": 0 },
                "tables": [{ "schema": "public", "table": "orders" }], "suggestedName": "shop_2026_12_04" })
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
                "madeBy": { "tool": "pg_dump", "version": "18.7" }, "made": null, "complete": true,
                "fits": true, "why": null, "whatToDo": null, "tool": tool("psql", "psql"), "suggestedName": "shop" })
    }

    /// A tool state that needs `needs` and chose `chosen` (`pg_restore and psql` for an archive).
    fn tool(needs: &str, chosen: &str) -> Json {
        json!({ "family": "postgres", "needs": { "tool": needs, "atLeast": "14" },
                "chosen": { "tool": chosen, "version": "18.7", "path": format!("/usr/lib/postgresql/18/bin/{needs}"), "picked": false },
                "found": [], "install": null, "sandboxed": false, "refusal": null, "formats": [] })
    }

    /// A form on a connection of `kind` that has read `facts` from a file in a throwaway home.
    fn read(kind: DbKind, facts: Json) -> (ImportForm, dbee_testkit::TempHome) {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(kind), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("shop.dump");
        std::fs::write(&path, b"PGDMP").unwrap();
        form.file.text = path.display().to_string();
        form.reading(None);
        form.inspected(&path.display().to_string(), None, &Ok(facts));
        (form, home)
    }

    /// The fact line by kind: SQL no known tool made says that dbee doesn't know what made it and
    /// which program runs it (none named while no tool is chosen); a SQLite database file is its
    /// own kind.
    #[test]
    fn the_fact_line_says_what_the_file_is() {
        assert_eq!(fact_line(&archive(), None).to_string(), "Archive of shop from PostgreSQL 18.7, made 2026-12-04 14:32: 48 tables.");
        assert_eq!(fact_line(&plain(), None).to_string(), "Plain SQL of shop from PostgreSQL 18.7.");
        let mut gz = plain();
        gz["compressed"] = json!(true);
        assert_eq!(fact_line(&gz, None).to_string(), "Plain SQL, gzip-compressed, of shop from PostgreSQL 18.7.");
        let mysql = json!({ "kind": "mysqlSql", "source": { "engine": "MySQL", "version": "8.0.46", "database": "app-db-1" } });
        assert_eq!(fact_line(&mysql, None).to_string(), "Plain SQL of app-db-1 from MySQL 8.0.46.");
        assert_eq!(fact_line(&json!({ "kind": "sqliteSql" }), None).to_string(), "Plain SQL for SQLite.");
        let psql = Words::from("").name("psql");
        let unknown = json!({ "kind": "sql", "madeBy": null, "source": null });
        assert_eq!(fact_line(&unknown, Some(&psql)).to_string(), "Plain SQL. dbee doesn't know what made it: psql runs it as written.");
        assert_eq!(fact_line(&unknown, None).to_string(), "Plain SQL. dbee doesn't know what made it.");
        let db = json!({ "kind": "sqliteDatabase", "source": { "engine": "SQLite" } });
        assert_eq!(fact_line(&db, None).to_string(), "SQLite database file: SQLite copies it whole into the new file.");
    }

    /// The trust line names the program that runs the file, the last one the chosen tool names
    /// (psql for an archive, which pg_restore turns into a script), with the connection's rights;
    /// on SQLite SQLite itself; none for a SQLite database file, or while no tool is chosen.
    #[test]
    fn the_trust_line_names_the_program_that_runs_the_file() {
        let trust = |kind, facts: Json| {
            let (form, _home) = read(kind, facts.clone());
            form.runner().and_then(|r| trust_line(&facts, &r, form.sqlite())).map(|w| w.to_string())
        };
        let said = "psql runs this file like a script, with your connection's rights: import only a file you trust.";
        assert_eq!(trust(DbKind::Postgres, archive()).as_deref(), Some(said), "an archive");
        assert_eq!(trust(DbKind::Postgres, plain()).as_deref(), Some(said), "a plain file");
        let mut mysql = plain();
        mysql["tool"] = tool("mysql", "mysql");
        assert!(trust(DbKind::MySql, mysql).is_some_and(|t| t.starts_with("mysql runs this file like a script, with your")));
        let mut missing = archive();
        missing["tool"]["chosen"] = Json::Null;
        assert_eq!(trust(DbKind::Postgres, missing), None, "no tool chosen: no program to name");
        let sqlite = json!({ "kind": "sqliteSql", "fits": true, "tool": null });
        assert_eq!(trust(DbKind::Sqlite, sqlite).as_deref(), Some("SQLite runs this file like a script: import only a file you trust."));
        assert_eq!(trust(DbKind::Sqlite, json!({ "kind": "sqliteDatabase", "fits": true, "tool": null })), None, "a copy runs nothing");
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

    /// IMPORT's params: the file, the new database's name (the file's suggestion until one is
    /// typed) and Keep owners for an archive, never where the file goes; the tables only when
    /// fewer than all are ticked, and none ticked keeps IMPORT off.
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
        form.inspected(&path.display().to_string(), None, &Ok(archive()));
        let p = form.params().unwrap();
        assert_eq!((p["name"].clone(), p["keepOwners"].clone()), (json!("shop_2026_12_04"), json!(false)));
        assert!(p.get("into").is_none() && p.get("confirmed").is_none() && p.get("schema").is_none(), "always a new database: {p}");
        assert!(p.get("tables").is_none(), "every table: no list");
        form.ticked = vec![false];
        assert_eq!(form.params(), Err(TICK_ONE.to_owned()));
        assert_eq!(form.off_unsaid(), Some(TICK_ONE), "said under the fields");
        let (form, _home) = read(DbKind::Postgres, plain());
        let p = form.params().unwrap();
        assert!(p.get("keepOwners").is_none(), "a plain file's owners and grants run as written: {p}");
        assert_eq!((form.needed_tool(), form.family()), ("psql".to_owned(), Some("postgres".to_owned())), "CHOOSE TOOL… asks for psql");
    }

    /// CHANGE and SEARCH AGAIN: the file is read again, its tool with it, only once
    /// `database.setTool`'s job has ended; meanwhile the tool is looked for, and a pick the job
    /// refused shows in the tool's place.
    #[test]
    fn the_file_is_read_again_once_the_pick_is_set() {
        let (mut form, home) = read(DbKind::Postgres, plain());
        form.setting = Some(JobId(7));
        form.read_again();
        assert_eq!((form.next_read(), form.tool()), (None, Tool::Asking), "no read while the pick is set");
        assert!(!form.tool_set(JobId(8), None), "a job of another's");
        let why = "`/opt/x/pg_dump` is 14.25, older than 18.";
        assert!(form.tool_set(JobId(7), Some(why.to_owned())));
        assert_eq!(form.next_read(), Some(home.home.join("shop.dump")), "read again");
        assert_eq!(form.tool_pick.refused.as_deref(), Some(why));
    }

    /// Why IMPORT is off stands under the fields only when no other line says it: FILE empty,
    /// NAME empty before a name was typed; not while the file is read or does not fit (FILE says
    /// it), nor for a NAME emptied by typing (NAME says it).
    #[test]
    fn why_import_is_off_is_said_once() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "folder": home.home });
        let form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        assert_eq!(form.off_unsaid(), Some(CHOOSE_FILE));
        // FILE names no file: nothing reads it, and why is said under the fields and on IMPORT; a
        // file put there later is read without FILE being edited.
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let (path, no_file) = (home.home.join("shop.dump"), "There is no file at FILE.");
        for (typed, why) in [
            ("shop.dump".to_owned(), crate::export_dialog::NOT_WHOLE),
            (home.home.join("gone/shop.dump").display().to_string(), crate::export_dialog::NO_FOLDER),
            (path.display().to_string(), no_file),
            (home.home.display().to_string(), no_file),
        ] {
            form.file.text = typed.clone();
            assert_eq!((form.next_read(), form.off_unsaid(), form.off().as_deref()), (None, Some(why), Some(why)), "{typed}");
        }
        form.file.text = path.display().to_string();
        std::fs::write(&path, b"PGDMP").unwrap();
        assert_eq!(form.next_read(), Some(path), "a file put there later is read");
        let mut unnamed = archive();
        unnamed["suggestedName"] = json!("");
        let (mut form, _home) = read(DbKind::Postgres, unnamed);
        assert_eq!(form.off_unsaid(), Some(NO_NAME), "no name suggested");
        form.named = true;
        assert_eq!((form.off_unsaid(), form.off().as_deref()), (None, Some(NO_NAME)), "NAME's own error says it");
        let mut unfit = plain();
        unfit["fits"] = json!(false);
        unfit["why"] = json!({ "code": "emptyFile", "message": "The file is empty." });
        let (form, _home) = read(DbKind::Postgres, unfit);
        assert_eq!((form.off_unsaid(), form.off().as_deref()), (None, Some("The file is empty.")), "FILE says it");
        let (form, _home) = read(DbKind::Sqlite, json!({ "kind": "sqliteSql", "fits": true, "tool": null }));
        assert_eq!(form.off_unsaid(), Some(NO_TARGET), "no NEW FILE");
    }
}
