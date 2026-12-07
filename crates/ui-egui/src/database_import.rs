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
//! `dialog-replace-gone-<kind>` (a whole replace: what goes with its tables, the engine's words;
//! the kinds as [`GONE`] tags them, `dialog-replace-gone-other`, `dialog-replace-gone-more`),
//! `dialog-tables-*`, `dialog-tables-unread` (an archive whose table list dbee can't read),
//! `dialog-replace-unavailable` (MySQL and MariaDB: REPLACE is not offered yet),
//! `dialog-keep-owners`, the tool's ids as Export Database… has them,
//! `dialog-ok` (value `{label, style}`), `dialog-cancel`; `dialog-body` while the body scrolls (the
//! scrolling body, a stop of Tab), and in a short window, one whose body scrolls or one with a ROWS
//! DELETED list longer than its frame, `dialog-note` (the line under the buttons, while REPLACE
//! waits for parts not yet in view).

use std::path::{Path, PathBuf};

use dbee_config::DbKind;
use dbee_engine::{EngineError, JobId, Json};
use serde_json::json;

use crate::automation::Tags;
use crate::components::check_list::{self, CheckList, Item as ListItem};
use crate::components::checkbox::Checkbox;
use crate::components::dialog::{self, Button};
use crate::components::dropdown::Dropdown;
use crate::components::input::{Field, Input, label};
use crate::components::menu::Item;
use crate::components::segmented::Segmented;
use crate::components::tooltip::Hint;
use crate::connections::tilde;
use crate::database_dialogs::{Act, Tool, ToolPick, tool_part, tool_says};
use crate::export_dialog::{FileField, SHORT_WINDOW, TICK_ONE, default_folder};
use crate::picker::{self, Ask, Wanted};
use crate::theme::size::{CHECK_LIST_ROW_H, CHECK_LIST_ROWS, CHECK_LIST_SHORT_ROWS, DIALOG_BODY_GAP, FIELD_GAP, INSET, RADIUS_CONTROL};
use crate::theme::{self, Text, Words};
use crate::tree::thousands;

/// INTO's segments: its param and its words.
const INTO: [(Option<&str>, &str); 2] = [(Some("new"), "New database"), (Some("replace"), "Replace")];
const NEW_HOVER: &str = "Makes a new database and imports the file into it. The open one isn't touched.";
/// Why the main button is off until INTO is chosen.
const CHOOSE_INTO: &str = "Choose where the file goes.";
const CHOOSE_FILE: &str = "Choose a file to import.";
const NO_NAME: &str = "A name can't be empty.";
/// Why REPLACE is off until its sentence has shown whole: in a short window it may stand below
/// the body's fold.
const READ_FIRST: &str = "Scroll through what is replaced first.";
/// The frames in which the body is put at a new confirmation's sentence, at most.
const SENTENCE_TRIES: u8 = 10;
/// The line under the list when a table is left out.
/// Under the TABLES list while REPLACE is chosen.
const REPLACE_TAKES_ALL: &str = "Tables can be picked when importing into a new database; a replace takes every table of the archive.";
/// Over the TABLES list when a read of the same file listed other tables.
const TICKS_RESET: &str = "The file lists other tables than before, so every table is ticked again.";
const ONLY_TABLES: &str = "Only tables: views, functions and other objects are left out.";
/// In place of TABLES for an archive whose table list dbee can't read.
const TABLES_UNREAD: &str = "dbee can't pick tables from this archive: it imports the whole file.";
const REREAD: &str = "Changed the database since? Press Enter in FILE to read the file again.";
const KEPT: &str = "Foreign keys from other tables and the grants here are kept.";
const OWNERS_PG: &str =
    "Off: what the file makes belongs to you, and its GRANTs don't run. On: the file's owners and grants, which must exist on this server.";
const OWNERS_NONE: &str = "This file names no owners or grants.";
const OWNERS_MYSQL: &str = "Off: new views, routines and triggers get you as their definer. On: the file's definers, which must exist here, and your login needs the privilege to create objects for them.";
const OWNERS_REPLACE: &str = "What the file replaces keeps the owners and grants it has here.";
const OWNERS_REPLACE_PG: &str = "What the file replaces is made again as you: its owners and grants here are not kept.";
/// NAME's width, and SCHEMA's.
const NAME_W: f32 = 240.0;
/// The rows ROWS DELETED shows before it scrolls, and in a short window.
const ROWS_OF_ROWS: usize = 6;
const ROWS_OF_SHORT_ROWS: usize = 3;

/// What a confirmation of REPLACE showed: the engine's answer it drew, the choice of INTO it was
/// drawn under, SCHEMA, and the tables ticked.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    answer: u64,
    into: u64,
    schema: Option<String>,
    ticked: Vec<bool>,
}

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
    /// What was on the screen when REPLACE's sentence and the line of what is kept (for a file
    /// of rows, the list of what it deletes) last showed whole in the body's view: REPLACE is on
    /// only while it is still what would be acted on ([`ImportForm::shown`]).
    read_shown: Option<Shown>,
    /// Counts the engine's answers about the file, and the choices of INTO: each is another
    /// screen to read.
    answers: u64,
    into_chosen: u64,
    /// A file of rows on PostgreSQL: SCHEMA, the schema its rows go into (the engine's until one
    /// is picked), and the schema the last read of the file asked for.
    pub(crate) schema: Option<String>,
    asked_schema: Option<String>,
    /// The open connection's own schemas, as the tree lists them, for SCHEMA's list.
    pub(crate) schemas: Vec<String>,
    /// Why the engine refused REPLACE before anything changed, in its words, and what to do;
    /// `refusal_new` until it has been scrolled into view.
    pub(crate) refusal: Option<(String, Option<String>)>,
    pub(crate) refusal_new: bool,
    /// The next read is the one [`ImportForm::ask_again`] asked for: the refusal stays above it.
    again: bool,
    /// The engine's answer (its number) whose list of what goes was last brought into view.
    rows_shown_for: Option<u64>,
    /// A whole replace's confirmation: for what it showed, which of its parts (the sentence, then
    /// each line) have been whole in view.
    parts_seen: Option<(Shown, Vec<bool>)>,
    /// REPLACE was chosen, or a new answer came, and its confirmation is taller than the body's
    /// view: the frames left in which the body is put at its sentence, until the sentence is in
    /// view or the user scrolls. Never again for the same answer.
    to_sentence: u8,
    /// A read of the same file gave another table list than before, so every table was ticked again.
    ticks_reset: bool,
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
            read_shown: None,
            answers: 0,
            into_chosen: 0,
            schema: None,
            asked_schema: None,
            schemas: Vec::new(),
            refusal: None,
            refusal_new: false,
            again: false,
            rows_shown_for: None,
            parts_seen: None,
            to_sentence: 0,
            ticks_reset: false,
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

    /// The path `database.inspectFile` should read now, and the schema to ask for: FILE when it
    /// names a file not read yet (the engine's schema) and no read runs; the same file of rows
    /// again when SCHEMA names another schema than it was read for. A path the dialog may not look
    /// at is left to the engine to read.
    pub(crate) fn next_read(&mut self) -> Option<(PathBuf, Option<String>)> {
        let text = self.file.text.trim().to_owned();
        if text.is_empty() || self.reading.is_some() {
            return None;
        }
        if self.read.as_deref() == Some(text.as_str()) {
            let asked = self.schema.is_some() && self.schema != self.asked_schema && self.replaces().is_some();
            return asked.then(|| self.file.whole().ok().map(|path| (path, self.schema.clone()))).flatten();
        }
        let path = self.file.whole().ok()?;
        (self.file.there() || !self.file.may_look(&path)).then_some((path, None))
    }

    /// The read of FILE for `schema` started (`job`, or answered at once when `None`). Another
    /// file starts over; the same file read for another schema keeps its facts until the answer.
    pub(crate) fn reading(&mut self, job: Option<JobId>, schema: Option<String>) {
        let text = self.file.text.trim().to_owned();
        if self.read.as_deref() != Some(text.as_str()) {
            self.facts = None;
            self.unread = None;
            self.schema = None;
            self.rows_shown_for = None;
        }
        self.read = Some(text);
        self.reading = job;
        self.asked_schema = schema;
        if !std::mem::take(&mut self.again) {
            self.refusal = None;
        }
    }

    /// What REPLACE would act on now: the engine's last answer about the file, for the schema
    /// SCHEMA names, with the tables ticked, under this choice of INTO. `None` while there is no
    /// answer to act on (FILE names another file than the one read, the file being read,
    /// another schema's answer awaited). A sight of the
    /// confirmation counts only for the `Shown` it was taken of: any change makes another.
    fn shown(&self) -> Option<Shown> {
        let same_file = self.read.as_deref() == Some(self.file.text.trim());
        // While any read of this dialog runs, its answer may change what the screen shows: no
        // sight counts.
        let read = same_file && self.reading.is_none() && self.facts.is_some() && self.into == Some("replace") && !self.schema_unread();
        read.then(|| Shown { answer: self.answers, into: self.into_chosen, schema: self.schema.clone(), ticked: self.ticked.clone() })
    }

    /// The confirmation has been whole in view as it is now.
    fn replace_read(&self) -> bool {
        self.read_shown.is_some() && self.read_shown == self.shown()
    }

    /// What a replace of the file's rows deletes, as the engine said for the schema SCHEMA names.
    pub(crate) fn replaces(&self) -> Option<Replaces> {
        self.facts.as_ref().and_then(Replaces::of)
    }

    /// SCHEMA names another schema than the one the file's facts were read for: their answer waits.
    fn schema_unread(&self) -> bool {
        self.replaces().is_some_and(|r| Some(r.schema.as_str()) != self.schema.as_deref())
    }

    /// The dialog came back after the engine refused what it showed: the file is read again for
    /// what is on the screen (SCHEMA as picked), and REPLACE waits until the new answer has
    /// been seen, for the database may have changed since.
    pub(crate) fn ask_again(&mut self) {
        if self.schema.is_some() && self.replaces().is_some() {
            self.asked_schema = None;
        } else {
            self.read = None;
        }
        self.read_shown = None;
        // The new answer's list comes into view as a first answer's does.
        self.rows_shown_for = None;
        self.again = true;
    }

    /// The engine's answer for the file on the screen refuses REPLACE (something outside the file
    /// depends on what it replaces, a rule, another table's foreign key, or what it cannot compare).
    fn refused_in_answer(&self) -> bool {
        self.facts.as_ref().is_some_and(|f| refused_line(f).is_some() || blocked_line(f).is_some())
            || self.replaces().is_some_and(|r| rule_line(&r).is_some() || keys_line(&r).is_some())
    }

    /// Enter in FILE, or INTO chosen again, while the answer on the screen refuses REPLACE: the
    /// file is read again for what is on the screen, for the database may have changed since.
    fn look_again(&mut self) {
        let same_file = self.read.as_deref() == Some(self.file.text.trim());
        if same_file && self.reading.is_none() && self.into == Some("replace") && self.refused_in_answer() {
            self.ask_again();
        }
    }

    /// LOOK AGAIN: FILE is read again, and with it the tool it needs.
    pub(crate) fn read_again(&mut self) {
        self.ticks_reset = false;
        self.read = None;
        self.facts = None;
        self.unread = None;
        self.refusal = None;
        self.tables.clear();
        self.ticked.clear();
    }

    /// `database.inspectFile` of `path` for `schema`, run as `job` (`None` when it answered at
    /// once), answered `result`. Only the answer to the latest read is taken, and only while FILE
    /// still names its file and SCHEMA the schema it was asked for: any other answer is dropped,
    /// and a read of what the screen shows now follows ([`ImportForm::next_read`]).
    pub(crate) fn inspected(&mut self, path: &str, schema: Option<&str>, job: Option<JobId>, result: &Result<Json, EngineError>) {
        if job != self.reading {
            return;
        }
        self.reading = None;
        if self.file.path() != Path::new(path) {
            self.read = None;
            return;
        }
        if schema != self.asked_schema.as_deref() || schema.is_some_and(|s| self.schema.as_deref() != Some(s)) {
            return;
        }
        match result {
            Ok(facts) => {
                // The engine's schema is SCHEMA's for the first read of a file; after that SCHEMA
                // is only ever what the user picked.
                if let Some(said) = facts["replaces"]["schema"].as_str().filter(|s| !s.is_empty() && self.schema.is_none()) {
                    self.schema = Some(said.to_owned());
                    self.asked_schema = Some(said.to_owned());
                }
                let tables: Vec<(String, String)> = facts["tables"]
                    .as_array()
                    .map(|t| t.iter().filter_map(|t| Some((t["schema"].as_str()?.to_owned(), t["table"].as_str()?.to_owned()))).collect())
                    .unwrap_or_default();
                // The user's ticks stay while the file lists the same tables; another list ticks
                // every table again, and the dialog says so.
                if tables != self.tables || self.ticked.len() != tables.len() {
                    self.ticks_reset = !self.tables.is_empty() && tables != self.tables;
                    self.ticked = vec![true; tables.len()];
                    self.tables = tables;
                }
                if !self.named {
                    self.name = facts["suggestedName"].as_str().unwrap_or_default().to_owned();
                }
                if facts["hasOwners"] != true {
                    self.keep_owners = false;
                }
                self.facts = Some(facts.clone());
                self.answers = self.answers.wrapping_add(1);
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
        // A replace takes every table of the archive.
        (self.into != Some("replace") && self.ticked.contains(&false))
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
        if let Some(later) = self.replace_unavailable().filter(|_| into == "replace") {
            return Some(later);
        }
        if into == "replace" && self.interrupted {
            return Some(format!("An earlier import into {} was interrupted: undo it first.", self.database));
        }
        if into == "replace" && (self.schema_unread() || (self.reading.is_some() && self.replaces().is_some())) {
            return Some(format!("Reading what the file replaces in {}…", self.schema.as_deref().unwrap_or_default()));
        }
        if into == "replace" && !self.replaces_read() {
            return Some(self.unread_replace());
        }
        if into == "replace"
            && let Some(blocked) = self.facts.as_ref().and_then(blocked_line)
        {
            return Some(blocked.to_string());
        }
        if into == "replace"
            && let Some(keys) = self.replaces().and_then(|r| keys_line(&r))
        {
            return Some(keys.to_string());
        }
        if into == "replace"
            && let Some(refused) = self.facts.as_ref().and_then(refused_line)
        {
            return Some(refused.to_string());
        }
        if into == "replace"
            && let Some(rule) = self.replaces().and_then(|r| rule_line(&r))
        {
            return Some(rule.to_string());
        }
        if into == "new" && !self.sqlite() && self.name.trim().is_empty() {
            return Some(NO_NAME.to_owned());
        }
        if into == "new" && self.sqlite() && self.target.text.trim().is_empty() {
            return Some(CHOOSE_FILE.to_owned());
        }
        if into != "replace" && !self.ticked.is_empty() && !self.ticked.contains(&true) {
            return Some(TICK_ONE.to_owned());
        }
        None
    }

    /// The refusal REPLACE is off for when the body says it in a line of its own: that line's tag
    /// and what keeps REPLACE off, as the line under the buttons says it while the line is out of
    /// the body's view.
    fn refusal_note(&self) -> Option<(&'static str, &'static str)> {
        let off = self.off()?;
        let facts = self.facts.as_ref()?;
        let replaces = self.replaces();
        let lines = [
            ("dialog-replace-blocked", blocked_line(facts), "Rows that reference nothing keep Replace off"),
            ("dialog-replace-keys", replaces.as_ref().and_then(keys_line), "Other tables' foreign keys keep Replace off"),
            ("dialog-replace-refused", refused_line(facts), "Objects outside the file keep Replace off"),
            ("dialog-replace-rule", replaces.as_ref().and_then(rule_line), "A rule keeps Replace off"),
        ];
        lines.into_iter().find(|(_, line, _)| line.as_ref().is_some_and(|l| l.to_string() == off)).map(|(tag, _, what)| (tag, what))
    }

    /// The engine said what a replace of the file would change, with the token of that answer:
    /// without both, REPLACE stays off.
    fn replaces_read(&self) -> bool {
        self.facts.as_ref().is_some_and(|f| f["replaces"].is_object() && f["replaces"]["token"].as_str().is_some_and(|t| !t.is_empty()))
    }

    /// Why REPLACE is off when the engine could not say what the replace would change.
    fn unread_replace(&self) -> String {
        format!(
            "dbee could not read what this file would replace in {}, so it won't replace. Look again, or import into a new database.",
            self.database
        )
    }

    /// On MySQL and MariaDB a file does not replace the database yet: what REPLACE says there.
    fn replace_unavailable(&self) -> Option<String> {
        let product = match self.kind {
            Some(DbKind::MySql) => "MySQL",
            Some(DbKind::MariaDb) => "MariaDB",
            _ => return None,
        };
        Some(format!("Replacing a database is not available on {product} yet. Import into a new database instead."))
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
            _ => {
                if let Some(schema) = self.schema.as_ref().filter(|_| self.replaces().is_some()) {
                    params["schema"] = json!(schema);
                }
            }
        }
        if let Some(tables) = self.narrowed() {
            params["tables"] = Json::Array(tables);
        }
        // The replace acts only if the database (and file) are still as the answer on the screen
        // said, whose list REPLACE waited to be seen.
        if into == "replace" {
            let token = self.facts.as_ref().and_then(|f| f["replaces"]["token"].as_str()).filter(|t| !t.is_empty());
            params["confirmed"] = json!(token.ok_or_else(|| self.unread_replace())?);
        }
        // A replace makes what it replaces as the importing account: owners are not kept.
        if !self.sqlite() && into != "replace" {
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
        _ if facts["kind"] == "sqliteSql" => "the tables and views this file makes".to_owned(),
        _ => "the tables, views and functions this file makes".to_owned(),
    };
    let from = if archive || ticked.is_some() { " from " } else { " in " };
    Words::from(format!("Drops {what}{from}"))
        .name(database)
        .plain(", with their rows, and makes them again from the file. Everything else in ")
        .name(database)
        .plain(" stays.")
}

/// What a replace of a file's rows deletes on PostgreSQL, from `database.inspectFile`'s
/// `replaces`: the schema it was read for, every relation whose rows go (`schema.name`, partitions
/// among them), and the user's triggers, rules and policies on them, each list as long as the
/// engine lists it with its whole count.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Replaces {
    pub(crate) schema: String,
    pub(crate) rows_of: Vec<String>,
    triggers: Vec<(String, String)>,
    trigger_count: u64,
    rules: Vec<(String, String)>,
    policies: Vec<(String, String)>,
    policy_count: u64,
    /// The foreign keys of other tables that refuse the replace (`refused`): the key as
    /// `schema.table.key` and the table it references.
    keys: Vec<(String, String)>,
}

impl Replaces {
    /// The `replaces` of a file's facts; `None` when the engine gave none.
    pub(crate) fn of(facts: &Json) -> Option<Replaces> {
        // A whole dump's answer names the objects the file makes: it is not a replace of rows.
        let r = facts.get("replaces").filter(|r| r.is_object() && r.get("objects").is_none())?;
        let names = |k: &str| -> Vec<String> {
            r[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default()
        };
        let on = |k: &str| -> Vec<(String, String)> {
            r[k].as_array()
                .map(|a| a.iter().filter_map(|v| Some((v["name"].as_str()?.to_owned(), v["table"].as_str()?.to_owned()))).collect())
                .unwrap_or_default()
        };
        let (triggers, rules, policies) = (on("triggers"), on("rules"), on("policies"));
        let keys = r["refused"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|k| k["kind"] == "foreignKey")
            .filter_map(|k| Some((format!("{}.{}", k["schema"].as_str()?, k["name"].as_str()?), k["dependsOn"].as_str()?.to_owned())))
            .collect();
        let count = |k: &str, listed: usize| r[k].as_u64().unwrap_or(0).max(listed as u64);
        Some(Replaces {
            schema: r["schema"].as_str().unwrap_or_default().to_owned(),
            rows_of: names("rowsOf"),
            trigger_count: count("triggerCount", triggers.len()),
            policy_count: count("policyCount", policies.len()),
            triggers,
            rules,
            policies,
            keys,
        })
    }
}

/// What Keep owners and grants says on hover: what it does on the file's kind of server, and under
/// REPLACE what becomes of the owners and grants of what is replaced (lost on PostgreSQL, where the
/// replace makes them again as the importing account).
fn owners_hover(has_owners: bool, mysql: bool, replace: bool) -> String {
    let hover = match (has_owners, mysql) {
        (false, _) => OWNERS_NONE,
        (true, true) => OWNERS_MYSQL,
        (true, false) => OWNERS_PG,
    };
    match (replace && has_owners, mysql) {
        (true, true) => format!("{hover}\n{OWNERS_REPLACE}"),
        (true, false) => format!("{hover}\n{OWNERS_REPLACE_PG}"),
        (false, _) => hover.to_owned(),
    }
}

/// At most this many names in a line of the whole replace's confirmation; the count says the rest.
const NAMED: usize = 6;

/// `names` joined, at most [`NAMED`] of them, then `and N more`.
fn some_names(names: &[String]) -> String {
    let shown = names.iter().take(NAMED).cloned().collect::<Vec<_>>();
    let more = names.len().saturating_sub(NAMED);
    let list = and_list(&shown);
    if more > 0 { format!("{}, and {} more", shown.join(", "), thousands(more as u64)) } else { list }
}

/// The engine's refusals of a whole replace (`replaces.refused`): what outside the file depends on
/// what it replaces. `None` when there are none, and for a replace of rows (no `objects`), whose
/// refusals [`keys_line`] and [`rule_line`] say.
fn refused_line(facts: &Json) -> Option<Words> {
    facts["replaces"].get("objects")?;
    let refused = facts["replaces"]["refused"].as_array().filter(|r| !r.is_empty())?;
    let named: Vec<String> = refused
        .iter()
        .map(|o| {
            let name = match o["schema"].as_str().filter(|s| !s.is_empty()) {
                Some(schema) => format!("{schema}.{}", o["name"].as_str().unwrap_or_default()),
                None => o["name"].as_str().unwrap_or_default().to_owned(),
            };
            format!("{} {name} (on {})", o["kind"].as_str().unwrap_or("object"), o["dependsOn"].as_str().unwrap_or_default())
        })
        .collect();
    Some(Words::from(format!("dbee won't replace: these are not in the file and depend on what it replaces: {}.", some_names(&named))))
}

/// Why the engine would not replace from the file at all (`replaces.blocked`, on SQLite: it
/// cannot compare the rows that reference nothing), in its words, then what to do. `None` when
/// it would.
fn blocked_line(facts: &Json) -> Option<Words> {
    let why = facts["replaces"]["blocked"]["message"].as_str().filter(|m| !m.is_empty())?;
    Some(Words::from(format!("{why} {BLOCKED_WHAT_TO_DO}")))
}

const BLOCKED_WHAT_TO_DO: &str = "Correct the rows that reference nothing, or import into a new file.";

/// The lines of a whole replace's confirmation, from the engine's `replaces` (`objects`,
/// `existed`, `lost`, `triggers`, `rules`, `policies`, `refused`, `blocked`): its tag, its words,
/// whether it stops REPLACE. Empty when the engine said none of it.
fn whole_lines(facts: &Json) -> Vec<(&'static str, Words, bool)> {
    let r = &facts["replaces"];
    let blocked = blocked_line(facts).map(|b| ("dialog-replace-blocked", b, true));
    let Some(objects) = r["objects"].as_array() else { return blocked.into_iter().collect() };
    let names =
        |v: &Json| -> Vec<String> { v.as_array().map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_owned)).collect()).unwrap_or_default() };
    let existed = names(&r["existed"]);
    let objects: Vec<String> = objects.iter().filter_map(|n| n.as_str().map(str::to_owned)).collect();
    let (again, new): (Vec<String>, Vec<String>) = objects.into_iter().partition(|o| existed.contains(o));
    let mut lines = Vec::new();
    if !again.is_empty() {
        lines.push((
            "dialog-replace-again",
            Words::from(format!("Dropped and made again from the file, with their rows: {}.", some_names(&again))),
            false,
        ));
    }
    if !new.is_empty() {
        lines.push(("dialog-replace-new", Words::from(format!("Made new: {}.", some_names(&new))), false));
    }
    let lost: Vec<String> = r["lost"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| {
            let object = l["object"].as_str().unwrap_or_default();
            let grants = names(&l["grants"]);
            match (l["owner"].as_str().filter(|o| !o.is_empty()), grants.is_empty()) {
                (Some(owner), true) => format!("{object} (owner {owner})"),
                (Some(owner), false) => format!("{object} (owner {owner}; grants {})", grants.join(", ")),
                (None, _) => format!("{object} (grants {})", grants.join(", ")),
            }
        })
        .collect();
    if !lost.is_empty() {
        lines.push((
            "dialog-replace-lost",
            Words::from(format!("Made again as you, so these lose their owner and grants here: {}.", some_names(&lost))),
            false,
        ));
    }
    // What the database has on the tables now, as the engine named it: which of these the file
    // makes again it does not say, so the sentence over them holds either way.
    let on = |k: &str| -> Vec<(String, String)> {
        r[k].as_array().into_iter().flatten().filter_map(|v| Some((v["name"].as_str()?.to_owned(), v["table"].as_str()?.to_owned()))).collect()
    };
    let on_now: Vec<(&'static str, &'static str, Vec<(String, String)>, u64)> = [
        ("dialog-replace-triggers", "Triggers: ", "triggers", "triggerCount"),
        ("dialog-replace-rules", "Rules: ", "rules", "ruleCount"),
        ("dialog-replace-policies", "Policies: ", "policies", "policyCount"),
    ]
    .into_iter()
    .map(|(tag, words, k, n)| {
        let listed = on(k);
        let whole = r[n].as_u64().unwrap_or(0).max(listed.len() as u64);
        (tag, words, listed, whole)
    })
    .filter(|(.., whole)| *whole > 0)
    .collect();
    if !on_now.is_empty() {
        lines.push(("dialog-replace-on-now", Words::from(ON_NOW), false));
    }
    for (tag, words, listed, whole) in &on_now {
        lines.push((*tag, named_on(words, listed, *whole), false));
    }
    lines.extend(gone_lines(r).into_iter().map(|(tag, words)| (tag, words, false)));
    if let Some(refused) = refused_line(facts) {
        lines.push(("dialog-replace-refused", refused, true));
    }
    lines.extend(blocked);
    lines
}

/// The kinds of what a whole replace's `DROP` takes along (`replaces.gone`), in the order the
/// confirmation says them, each with its line's tag; a kind not among them goes on the last line.
const GONE: [(&str, &str); 9] = [
    ("constraint", "dialog-replace-gone-constraints"),
    ("trigger", "dialog-replace-gone-triggers"),
    ("rule", "dialog-replace-gone-rules"),
    ("policy", "dialog-replace-gone-policies"),
    ("comment", "dialog-replace-gone-comments"),
    ("column comment", "dialog-replace-gone-column-comments"),
    ("row security", "dialog-replace-gone-row-security"),
    ("forced row security", "dialog-replace-gone-forced-row-security"),
    ("replica identity", "dialog-replace-gone-replica-identity"),
];

/// What goes with the tables a whole replace drops and the file does not make again, from
/// `replaces.gone`: a line for each kind, each entry in the engine's words (`message`), and
/// `…, and N more.` when `goneCount` is more than it listed.
fn gone_lines(r: &Json) -> Vec<(&'static str, Words)> {
    let listed = r["gone"].as_array().map(Vec::as_slice).unwrap_or_default();
    let said = |e: &Json| e["message"].as_str().map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned);
    let of_kind = |kind: Option<&str>| -> Vec<String> {
        listed
            .iter()
            .filter(|e| match kind {
                Some(k) => e["kind"] == k,
                None => !GONE.iter().any(|(k, _)| e["kind"] == *k),
            })
            .filter_map(&said)
            .collect()
    };
    let mut lines: Vec<(&'static str, Words)> = GONE
        .iter()
        .map(|(kind, tag)| (*tag, of_kind(Some(*kind))))
        .chain([("dialog-replace-gone-other", of_kind(None))])
        .filter(|(_, said)| !said.is_empty())
        .map(|(tag, said)| (tag, Words::from(said.join(" "))))
        .collect();
    let more = r["goneCount"].as_u64().unwrap_or(0).saturating_sub(listed.len() as u64);
    if more > 0 {
        lines.push(("dialog-replace-gone-more", Words::from(format!("…, and {} more.", thousands(more)))));
    }
    lines
}

/// Said over the triggers, rules and policies on the tables a whole replace drops.
const ON_NOW: &str = "On these tables now. After the replace only what the file makes is there:";

/// What REPLACE of a file of rows does: `Deletes every row of these 3 tables in public and fills
/// them from the file. Their structure stays.`, counting every relation whose rows go.
pub(crate) fn rows_sentence(r: &Replaces) -> Words {
    let (what, them, its) = match r.rows_of.len() {
        1 => ("this table".to_owned(), "it", "Its"),
        n => (format!("these {} tables", thousands(n as u64)), "them", "Their"),
    };
    Words::from(format!("Deletes every row of {what} in "))
        .name(r.schema.as_str())
        .plain(format!(" and fills {them} from the file. {its} structure stays."))
}

/// `after` and then `` `name` on `table` `` for each of `listed`, joined by commas, `and N more`
/// past them up to `count`, and a full stop.
fn named_on(after: &str, listed: &[(String, String)], count: u64) -> Words {
    let mut w = Words::from(after);
    for (i, (name, table)) in listed.iter().enumerate() {
        if i > 0 {
            w = w.plain(", ");
        }
        w = w.name(name.as_str()).plain(" on ").name(table.as_str());
    }
    let more = count.saturating_sub(listed.len() as u64);
    if more > 0 {
        w = w.plain(format!(" and {} more", thousands(more)));
    }
    w.plain(".")
}

/// The user's triggers on the relations whose rows go: they run for each row deleted and added.
pub(crate) fn triggers_line(r: &Replaces) -> Option<Words> {
    (r.trigger_count > 0).then(|| named_on("These run for every row deleted and added: ", &r.triggers, r.trigger_count))
}

/// The policies on those relations: row security is off for the import.
pub(crate) fn policies_line(r: &Replaces) -> Option<Words> {
    (r.policy_count > 0).then(|| named_on("Row security is off for the import, so these policies don't apply: ", &r.policies, r.policy_count))
}

/// A rule on a relation whose rows go: the engine refuses the replace, and this says why.
pub(crate) fn rule_line(r: &Replaces) -> Option<Words> {
    let (name, table) = r.rules.first()?;
    Some(
        Words::from("A rule on ")
            .name(table.as_str())
            .plain(" (")
            .name(name.as_str())
            .plain(") changes what a delete does, so dbee won't replace it."),
    )
}

/// What to do about a rule.
const RULE_WHAT_TO_DO: &str = "Drop the rule, or import into a new database.";

/// The foreign keys of other tables that refuse a replace of rows, in the words the import's
/// refusal uses. `None` when there are none.
pub(crate) fn keys_line(r: &Replaces) -> Option<Words> {
    let ((key, table), rest) = r.keys.split_first()?;
    if rest.is_empty() {
        return Some(Words::from(format!(
            "The foreign key {key} references {table}, whose rows the file replaces: a file of rows replaces only tables no other table references."
        )));
    }
    let named: Vec<String> = r.keys.iter().map(|(key, table)| format!("{key} (on {table})")).collect();
    Some(Words::from(format!(
        "The foreign keys {} reference tables whose rows the file replaces: a file of rows replaces only tables no other table references.",
        some_names(&named)
    )))
}

/// What to do about such keys.
const KEYS_WHAT_TO_DO: &str = "Export the referencing tables' rows into the same file and import them together, or drop those foreign keys first.";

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
        _ if form.database.is_empty() => Words::from("Into a database on ").name(form.connection_name.as_str()).plain(end),
        _ => Words::from("Into ").name(form.database.as_str()).plain(" on ").name(form.connection_name.as_str()).plain(end),
    };
    let replace = form.into == Some("replace");
    let id = egui::Id::new("dbee-dialog").with("importDatabase");
    let t = theme::tokens(ctx);
    let main = if replace { Button::danger("Replace", "dialog-ok") } else { Button::primary("Import", "dialog-ok") };
    // In a short window the confirmation may be taller than the body's view: the line under the
    // buttons says why REPLACE is off while only what has not been in view yet keeps it off. Its
    // room is kept in every state of the dialog, so the view does not change as it comes and goes.
    // It follows the frame before (REPLACE's own state is this frame's).
    let unseen = replace && form.off().is_none() && says.off.is_none() && !form.replace_read();
    // A ROWS DELETED list longer than its frame is scrolled through in a tall window too.
    let list_scrolls = replace && form.replaces().is_some_and(|r| r.rows_of.len() > ROWS_OF_ROWS);
    // REPLACE off for a refusal whose line is out of the body's view: the line under the buttons
    // says what keeps it off and which way the line is; scrolling would not turn REPLACE on, so
    // it is said in place of the line that says to scroll.
    let away = form.refusal_note().and_then(|(tag, what)| match ctx.data(|d| d.get_temp::<i8>(egui::Id::new((REASON_PLACE, tag)))) {
        Some(1) => Some(format!("{what}: scroll down.")),
        Some(-1) => Some(format!("{what}: scroll up.")),
        _ => None,
    });
    let note = away.or_else(|| unseen.then(|| READ_FIRST.to_owned()));
    let mut shown_dialog = dialog::Dialog::new(id, "Import database").text(text.clone()).body(|ui, buttons| {
        ui.spacing_mut().item_spacing.y = 0.0;
        // A tool state that stops the import comes first, so a short window shows it too.
        let first = says.off.is_some();
        if first {
            tool_part(ui, &says, None, tags, &mut asked);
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
        if row.entered && !row.changed {
            form.look_again();
        }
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
                _ => (
                    "dialog-into-replace",
                    form.replace_unavailable()
                        .unwrap_or_else(|| format!("Drops what the file brings from {} and makes it again from the file.", form.database)),
                ),
            };
            let r = r.clone().hint(hover);
            tags.tag(tag, &r);
        }
        // INTO just chosen: NAME, or what REPLACE drops, comes into view, also in a short window.
        let chosen_now = into != form.into;
        if chosen_now {
            form.into_chosen = form.into_chosen.wrapping_add(1);
        }
        form.into = into;
        if chosen_now {
            form.look_again();
        }
        let rows = form.replaces();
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
                if chosen_now {
                    field.input.scroll_to_me(None);
                }
            }
            Some(_) if form.mysql() => {
                if let Some(later) = form.replace_unavailable() {
                    ui.add_space(DIALOG_BODY_GAP);
                    let r = ui.add(egui::Label::new(Text::Body.rich(later.as_str()).color(t.text)).wrap());
                    tags.tag_value("dialog-replace-unavailable", &r, later);
                }
            }
            Some(_) if rows.is_some() => {
                if let Some(r) = &rows {
                    rows_replace(ui, form, r, chosen_now, short, tags);
                }
            }
            // Nothing is said of what REPLACE does before the engine has read the file.
            Some(_) if form.facts.is_some() && !form.replaces_read() => {
                ui.add_space(DIALOG_BODY_GAP);
                let why = form.unread_replace();
                let r = ui.add(egui::Label::new(Text::Body.rich(why.as_str()).color(t.danger)).wrap());
                tags.tag_value("dialog-replace-unread", &r, why);
            }
            Some(_) if form.facts.is_none() => {
                if form.unread.is_none() {
                    ui.add_space(DIALOG_BODY_GAP);
                    let words = format!("Reading {} to say what REPLACE changes…", form.file_name());
                    let r = ui.add(egui::Label::new(Text::Small.rich(words.as_str()).color(t.text_muted)).wrap());
                    tags.tag_value("dialog-replace-reading", &r, words);
                }
            }
            Some(_) => {
                ui.add_space(DIALOG_BODY_GAP);
                let narrowed = form.narrowed().map(|t| t.len());
                let facts = form.facts.clone().unwrap_or_default();
                let sentence = replace_sentence(&facts, &form.database, narrowed);
                let said = ui.add(egui::Label::new(sentence.job(t.text)).wrap());
                tags.tag_value("dialog-replace-sentence", &said, sentence.to_string());
                ui.add_space(FIELD_GAP);
                // What the engine said the replace does, object by object: without its lists
                // nothing is said to be kept.
                let lines = whole_lines(&facts);
                let mut parts = vec![said.rect];
                for (tag, words, danger) in &lines {
                    let colour = if *danger { t.danger } else { t.text };
                    let r = ui.add(egui::Label::new(words.small_job(colour)).wrap());
                    tags.tag_value(tag, &r, words.to_string());
                    parts.push(r.rect);
                    if *danger {
                        place_reason(ui, tag, r.rect);
                    }
                }
                if lines.iter().any(|(.., danger)| *danger) {
                    let r = ui.add(egui::Label::new(Text::Small.rich(REREAD).color(t.text_muted)).wrap());
                    tags.tag_value("dialog-replace-reread", &r, REREAD);
                }
                let all = parts.iter().fold(said.rect, |a, b| a.union(*b));
                // REPLACE just chosen: what it drops comes into view, also in a short window; when
                // it is taller than the view, from its sentence down.
                let tall = all.height() + 2.0 * FIELD_GAP > ui.clip_rect().height();
                if chosen_now && !tall {
                    into_view(ui, said.rect.top(), all);
                }
                if chosen_now && tall {
                    form.to_sentence = SENTENCE_TRIES;
                }
                view_from_sentence(ui, form, said.rect);
                // REPLACE waits until the sentence and each line have been whole in view, each
                // at its time, for the answer on the screen: in a short window they may not fit
                // in view together.
                page_by_parts(ui, &parts, FIELD_GAP);
                credit(ui, form, &parts, &[]);
            }
            None => {}
        }
        if !form.tables.is_empty() {
            ui.add_space(DIALOG_BODY_GAP);
            let items: Vec<ListItem<'_>> = form.tables.iter().map(|(s, n)| ListItem { schema: Some(s.as_str()), name: n }).collect();
            let rows = if short { CHECK_LIST_SHORT_ROWS } else { CHECK_LIST_ROWS };
            if form.ticks_reset {
                let r = ui.add(egui::Label::new(Text::Small.rich(TICKS_RESET).color(t.text_muted)).wrap());
                tags.tag_value("dialog-tables-reset", &r, TICKS_RESET);
                ui.add_space(FIELD_GAP);
            }
            if replace {
                // A replace takes every table: the list shows them all ticked and cannot change.
                let mut all = vec![true; form.tables.len()];
                let list =
                    ui.add_enabled_ui(false, |ui| CheckList::new("import-database-tables", "Tables", &items, &mut all).rows(rows).show(ui)).inner;
                check_list::tag(tags, "dialog-tables", &items, &all, &list);
                ui.add_space(FIELD_GAP);
                let r = ui.add(egui::Label::new(Text::Small.rich(REPLACE_TAKES_ALL).color(t.text_muted)).wrap());
                tags.tag_value("dialog-tables-replace", &r, REPLACE_TAKES_ALL);
            } else {
                let list = CheckList::new("import-database-tables", "Tables", &items, &mut form.ticked).rows(rows).show(ui);
                check_list::tag(tags, "dialog-tables", &items, &form.ticked, &list);
            }
            if !replace && form.ticked.contains(&false) && form.ticked.contains(&true) {
                ui.add_space(FIELD_GAP);
                ui.add(egui::Label::new(Text::Small.rich(ONLY_TABLES).color(t.text_muted)).wrap());
            }
        }
        if form.tables.is_empty() && form.facts.as_ref().is_some_and(tables_unread) {
            ui.add_space(DIALOG_BODY_GAP);
            let r = ui.add(egui::Label::new(Text::Small.rich(TABLES_UNREAD).color(t.text_muted)).wrap());
            tags.tag_value("dialog-tables-unread", &r, TABLES_UNREAD);
        }
        // A replace of rows makes nothing, so it has no owners to keep.
        // A replace makes what it replaces as the importing account: there are no owners to keep.
        if !form.sqlite() && form.facts.is_some() && !replace {
            ui.add_space(DIALOG_BODY_GAP);
            let has_owners = form.facts.as_ref().is_some_and(|f| f["hasOwners"] == true);
            let r = ui.add_enabled(has_owners, Checkbox::new(&mut form.keep_owners, "Keep owners and grants"));
            let hover = owners_hover(has_owners, form.mysql(), replace && !form.mysql());
            let r = if has_owners { r.hint(hover) } else { r.hint_disabled(hover) };
            tags.tag_value("dialog-keep-owners", &r, form.keep_owners);
        }
        if !first {
            tool_part(ui, &says, None, tags, &mut asked);
        }
        // What the engine refused REPLACE for, above the buttons, in its words.
        if let Some((why, what)) = form.refusal.clone() {
            ui.add_space(DIALOG_BODY_GAP);
            let r = ui.add(egui::Label::new(Text::Body.rich(why.as_str()).color(t.danger)).wrap());
            tags.tag_value("dialog-refusal", &r, why.as_str());
            if let Some(what) = &what {
                ui.add_space(4.0);
                let w = ui.add(egui::Label::new(Text::Small.rich(what.as_str()).color(t.text_muted)).wrap());
                tags.tag_value("dialog-refusal-what-to-do", &w, what.as_str());
            }
            if std::mem::take(&mut form.refusal_new) {
                r.scroll_to_me(None);
            }
        }
        buttons[0].enabled = form.off().is_none() && says.off.is_none() && (!replace || form.replace_read());
    });
    shown_dialog = shown_dialog.buttons([main, Button::outline("Cancel", "dialog-cancel")]);
    // Also in a tall window whose body scrolls (as it did in the frame before): a refusal above
    // the buttons can push what REPLACE waits for below the fold there too. And in one whose
    // ROWS DELETED list is longer than its frame: its rows below the frame keep REPLACE off.
    let scrolls = ctx.data(|d| d.get_temp::<bool>(id.with("scrolls"))).unwrap_or(false);
    if short || scrolls || list_scrolls {
        shown_dialog = shown_dialog.note(note.as_deref().map(Words::from));
    }
    if !replace {
        shown_dialog = shown_dialog.enter_presses_main();
    }
    let shown = shown_dialog.show(ctx);
    if let Some(r) = &shown.text {
        tags.tag_value_as("dialog-text", r, text.to_string(), true);
    }
    if let Some(r) = &shown.body {
        tags.tag("dialog-body", r);
    }
    if let Some(r) = &shown.note {
        tags.tag_value_as("dialog-note", r, note.as_deref().unwrap_or(READ_FIRST), true);
    }
    let why_off = form.off().or_else(|| says.off.clone()).or_else(|| (replace && !form.replace_read()).then(|| READ_FIRST.to_owned()));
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

/// How far a part may pass the view's edge and still be whole in view: egui scrolls to whole
/// pixels, so a part paged to the edge can end a fraction past it.
const PIXEL: f32 = 1.0;

/// Where the line `tag` of a refusal, drawn at `rect`, lies against the body's view, for the line
/// under the buttons in the next frame: 0 whole in view, 1 below it, -1 above it. A sizing pass
/// or a hidden body keeps what the last drawn frame said.
fn place_reason(ui: &egui::Ui, tag: &'static str, rect: egui::Rect) {
    if ui.is_sizing_pass() || !ui.is_visible() {
        return;
    }
    let place: i8 = if seen(ui, rect) {
        0
    } else if rect.center().y > ui.clip_rect().center().y {
        1
    } else {
        -1
    };
    ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new((REASON_PLACE, tag)), place));
}

/// The key under which [`place_reason`] keeps where a refusal's line lies.
const REASON_PLACE: &str = "dbee-replace-reason-place";

/// Whether `rect` lies whole in the part of `ui` the user sees, to within [`PIXEL`]: a sizing
/// pass, which draws nothing, never counts, nor does a part of no height.
fn seen(ui: &egui::Ui, rect: egui::Rect) -> bool {
    rect.height() >= 1.0
        && !ui.is_sizing_pass()
        && ui.is_visible()
        && ui.clip_rect().intersect(ui.ctx().content_rect()).expand(PIXEL).contains_rect(rect)
}

/// Scrolls the dialog's body so that `whole` is in view with a gap below it, and as much above it
/// as there is room for, from `from` down. Without the gap, egui scrolls `whole`'s bottom onto the
/// view's edge and then rounds the rows to whole pixels: at 640 × 420 the list ended 0.6 past an
/// edge at 335.4, was never whole in view, and REPLACE stayed off.
fn into_view(ui: &egui::Ui, from: f32, whole: egui::Rect) {
    let bottom = whole.bottom() + FIELD_GAP;
    let top = (from - FIELD_GAP).max(bottom - ui.clip_rect().height()).min(whole.top());
    ui.scroll_to_rect(egui::Rect::from_x_y_ranges(whole.x_range(), top..=bottom), None);
}

/// REPLACE of a file of rows on PostgreSQL: SCHEMA, the sentence, ROWS DELETED (every relation
/// whose rows go), the user's triggers and policies on them or the rule that stops it, and the
/// kept line. While SCHEMA's answer is read they dim; REPLACE waits until the list has been whole
/// in view once.
fn rows_replace(ui: &mut egui::Ui, form: &mut ImportForm, r: &Replaces, chosen_now: bool, short: bool, tags: &mut Tags) {
    let t = theme::tokens(ui.ctx());
    ui.add_space(DIALOG_BODY_GAP);
    label(ui, "Schema", |_| {});
    let shown = form.schema.clone().unwrap_or_default();
    let mut names = form.schemas.clone();
    if !shown.is_empty() && !names.contains(&shown) {
        names.insert(0, shown.clone());
    }
    let mut chosen = None;
    let combo = Dropdown::new("dbee-import-schema", &shown).width(NAME_W).list_height(320.0).show(ui, |ui| {
        for (i, name) in names.iter().enumerate() {
            let item = ui.add(Item::new(name).choice(Some(*name == shown)));
            tags.tag_value_as(&format!("dialog-schema-{i}"), &item, name.as_str(), true);
            if item.clicked() {
                chosen = Some(name.clone());
                ui.close();
            }
        }
    });
    tags.tag_value("dialog-schema", &combo.response, shown.as_str());
    if let Some(name) = chosen.filter(|name| *name != shown) {
        form.schema = Some(name);
        form.refusal = None;
    }
    let unread = form.schema_unread();
    // REPLACE just chosen, or the engine's answer for another schema in. Not while a read runs:
    // the list on the screen is not yet the one REPLACE waits for.
    // Each answer's list comes into view once: a schema picked away and back, whose answer for
    // the other was dropped, still brings its new list into view.
    let answered = !unread && form.reading.is_none() && form.rows_shown_for != Some(form.answers);
    ui.add_space(FIELD_GAP);
    let (said, parts, rows_seen) = ui
        .scope(|ui| {
            if unread {
                ui.multiply_opacity(0.5);
            }
            let sentence = rows_sentence(r);
            let said = ui.add(egui::Label::new(sentence.job(t.text)).wrap());
            tags.tag_value("dialog-replace-sentence", &said, sentence.to_string());
            ui.add_space(FIELD_GAP);
            label(ui, &format!("Rows deleted · {}", thousands(r.rows_of.len() as u64)), |_| {});
            let most = if short { ROWS_OF_SHORT_ROWS } else { ROWS_OF_ROWS };
            // Past its rows the list shows half of the next one, and its scrollbar, so that it
            // is seen to go on.
            let more = r.rows_of.len() > most;
            let shown = if more { most as f32 + 0.5 } else { r.rows_of.len().max(1) as f32 };
            let height = shown * CHECK_LIST_ROW_H + 2.0;
            let (outer, list) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::hover());
            ui.painter().rect_filled(outer, egui::CornerRadius::same(RADIUS_CONTROL), t.card);
            ui.painter().rect_stroke(outer, egui::CornerRadius::same(RADIUS_CONTROL), egui::Stroke::new(1.0, t.line), egui::StrokeKind::Inside);
            let inner = outer.shrink(1.0);
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::top_down(egui::Align::Min)));
            child.set_clip_rect(inner.intersect(ui.clip_rect()));
            let bar =
                if more { egui::scroll_area::ScrollBarVisibility::AlwaysVisible } else { egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded };
            let mut area = egui::ScrollArea::vertical().id_salt("dbee-import-rows-of").auto_shrink(false).max_height(inner.height());
            // Each answer's list starts at its first row: every row is to be seen for it.
            if chosen_now || answered {
                area = area.vertical_scroll_offset(0.0);
            }
            // Page Down and Page Up step through the list while its frame is whole in view.
            let frame_seen = seen(ui, outer);
            let rows_seen = area
                .scroll_bar_visibility(bar)
                .show(&mut child, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let mut rows = Vec::with_capacity(r.rows_of.len());
                    for name in &r.rows_of {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), CHECK_LIST_ROW_H), egui::Sense::hover());
                        if ui.is_rect_visible(rect) {
                            let galley = ui.painter().layout_job(Text::Data.job(name, t.text));
                            let at = egui::pos2(rect.left() + INSET, rect.center().y - galley.size().y / 2.0);
                            ui.painter().with_clip_rect(rect.intersect(ui.clip_rect())).galley(at, galley, t.text);
                        }
                        rows.push(rect);
                    }
                    if frame_seen && !unread {
                        page_by_parts(ui, &rows, 0.0);
                    }
                    rows.iter().map(|row| seen(ui, *row)).collect::<Vec<bool>>()
                })
                .inner;
            tags.tag_value("dialog-rows-of", &list, json!(r.rows_of));
            if let (Some(first), Some(last)) = (rows_seen.iter().position(|s| *s), rows_seen.iter().rposition(|s| *s)) {
                tags.tag_value("dialog-rows-of-view", &list, json!({ "first": first, "last": last }));
            }
            let mut parts = vec![said.rect, outer];
            if let Some(rule) = rule_line(r) {
                ui.add_space(FIELD_GAP);
                let w = ui.add(egui::Label::new(rule.small_job(t.danger)).wrap());
                tags.tag_value("dialog-replace-rule", &w, rule.to_string());
                place_reason(ui, "dialog-replace-rule", w.rect);
                let what = ui.add(egui::Label::new(Text::Small.rich(RULE_WHAT_TO_DO).color(t.text_muted)).wrap());
                let again = ui.add(egui::Label::new(Text::Small.rich(REREAD).color(t.text_muted)).wrap());
                tags.tag_value("dialog-replace-reread", &again, REREAD);
                parts.extend([w.rect, what.rect]);
            } else if let Some(run) = triggers_line(r) {
                ui.add_space(FIELD_GAP);
                let w = ui.add(egui::Label::new(run.small_job(t.text)).wrap());
                tags.tag_value("dialog-replace-triggers", &w, run.to_string());
                parts.push(w.rect);
            }
            if let Some(off) = policies_line(r) {
                ui.add_space(FIELD_GAP);
                let w = ui.add(egui::Label::new(off.small_job(t.text_muted)).wrap());
                tags.tag_value("dialog-replace-policies", &w, off.to_string());
                parts.push(w.rect);
            }
            if let Some(keys) = keys_line(r) {
                ui.add_space(FIELD_GAP);
                let w = ui.add(egui::Label::new(keys.small_job(t.danger)).wrap());
                tags.tag_value("dialog-replace-keys", &w, keys.to_string());
                place_reason(ui, "dialog-replace-keys", w.rect);
                let what = ui.add(egui::Label::new(Text::Small.rich(KEYS_WHAT_TO_DO).color(t.text_muted)).wrap());
                parts.extend([w.rect, what.rect]);
                // A rule's lines above say already how to read the file again.
                if rule_line(r).is_none() {
                    let again = ui.add(egui::Label::new(Text::Small.rich(REREAD).color(t.text_muted)).wrap());
                    tags.tag_value("dialog-replace-reread", &again, REREAD);
                }
            } else {
                ui.add_space(FIELD_GAP);
                let k = ui.add(egui::Label::new(Text::Small.rich(KEPT).color(t.text_muted)).wrap());
                tags.tag_value("dialog-replace-kept", &k, KEPT);
                parts.push(k.rect);
            }
            (said.rect, parts, rows_seen)
        })
        .inner;
    // The sentence, the list and the lines under it come into view, also in a short window; while
    // a read runs the refusal that came back with the dialog takes the scroll in that frame.
    if chosen_now || answered {
        // When the sentence, the list and the lines under it do not fit in the view together,
        // the view starts at the sentence: what follows is paged to, each part counted in turn.
        let all = parts.iter().fold(said, |a, b| a.union(*b));
        if all.height() + 2.0 * FIELD_GAP > ui.clip_rect().height() {
            form.to_sentence = SENTENCE_TRIES;
        } else {
            into_view(ui, said.top(), all);
        }
        form.rows_shown_for = Some(form.answers);
    }
    view_from_sentence(ui, form, said);
    // REPLACE waits until the sentence, the list's frame, each of its rows in the list's own view
    // and each line under it have been whole in view, each at its time: in a short window they
    // may not fit in view together, and a list longer than its frame is scrolled through.
    if !unread {
        page_by_parts(ui, &parts, FIELD_GAP);
        credit(ui, form, &parts, &rows_seen);
    }
}

/// When the confirmation was just put on the screen and is taller than the body's view, puts the
/// view at its sentence `said`, for at most [`SENTENCE_TRIES`] frames that draw: no more once the
/// sentence is in view, once the user scrolls, presses a key or the pointer, or once the frames
/// are spent (a sentence that never fits whole), so the view stays where the user puts it.
fn view_from_sentence(ui: &egui::Ui, form: &mut ImportForm, said: egui::Rect) {
    if form.to_sentence == 0 || ui.is_sizing_pass() {
        return;
    }
    // The input of the frame that put the confirmation on the screen (the click or the key that
    // chose REPLACE) is not a scroll away from it.
    let first = form.to_sentence == SENTENCE_TRIES;
    let user = !first
        && ui.input(|i| {
            i.pointer.any_down() || i.events.iter().any(|e| matches!(e, egui::Event::Key { pressed: true, .. } | egui::Event::MouseWheel { .. }))
        });
    if user || seen(ui, said) {
        form.to_sentence = 0;
    } else {
        form.to_sentence = form.to_sentence.saturating_sub(1);
        let top = egui::Rect::from_x_y_ranges(said.x_range(), (said.top() - FIELD_GAP)..=said.bottom());
        ui.scroll_to_rect_animation(top, Some(egui::Align::TOP), egui::style::ScrollAnimation::none());
    }
}

/// Page Down and Page Up through `parts` of the view of `ui` a part at a time: Page Down puts the
/// first part cut by the view's bottom edge at its top, Page Up puts the last part cut by its top
/// edge at its bottom, each with `gap` beyond it, or half the room the part leaves in the view
/// when that is less, so every part no taller than the view is whole in it on some page. A part
/// taller than the view, or none cut, leaves the key to the view around.
fn page_by_parts(ui: &egui::Ui, parts: &[egui::Rect], gap: f32) {
    if ui.is_sizing_pass() || egui::Popup::is_any_open(ui.ctx()) {
        return;
    }
    let view = ui.clip_rect();
    // egui rounds each edge of a part to a 32nd of a point, so a part laid out exactly as tall
    // as the view can measure up to that much taller: it still fits.
    let fits = |p: &&egui::Rect| p.height() >= 1.0 && p.height() <= view.height() + egui::emath::GUI_ROUNDING;
    // egui scrolls to whole pixels: a part nearly as tall as the view, paged to with the whole
    // gap beyond it, could end past the other edge by more than a pixel. Half the room on each
    // side leaves it at most half a pixel past either edge.
    let beyond = |p: &egui::Rect| gap.min((view.height() - p.height()) / 2.0).max(0.0);
    // A part that ends within a pixel of the edge is whole in view: paging to it again would
    // leave the view where it is, and Page Down would never get past it.
    let down = parts.iter().filter(fits).find(|p| p.top() > view.top() && p.bottom() > view.bottom() + PIXEL);
    let up = parts.iter().filter(fits).rev().find(|p| p.bottom() < view.bottom() && p.top() < view.top() - PIXEL);
    if let Some(p) = down
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown))
    {
        let top = egui::Rect::from_x_y_ranges(p.x_range(), (p.top() - beyond(p))..=p.top());
        ui.scroll_to_rect_animation(top, Some(egui::Align::TOP), egui::style::ScrollAnimation::none());
    }
    if let Some(p) = up
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp))
    {
        let bottom = egui::Rect::from_x_y_ranges(p.x_range(), p.bottom()..=(p.bottom() + beyond(p)));
        ui.scroll_to_rect_animation(bottom, Some(egui::Align::BOTTOM), egui::style::ScrollAnimation::none());
    }
}

/// Credits each of `parts` of the confirmation on the screen that is whole in view now, and each
/// of `more` (rows of a list in its own view) that is seen now, for the answer it shows; once
/// every one has been, REPLACE may act on that answer. A new answer, or another choice on the
/// screen, starts over. While a list or menu is open over the dialog, which may hide any of them,
/// none is credited.
fn credit(ui: &egui::Ui, form: &mut ImportForm, parts: &[egui::Rect], more: &[bool]) {
    let now = form.shown();
    let covered = egui::Popup::is_any_open(ui.ctx());
    let seen_now: Vec<bool> = parts.iter().map(|p| seen(ui, *p)).chain(more.iter().copied()).map(|s| s && !covered).collect();
    let was = form.parts_seen.take();
    form.parts_seen = now.clone().map(|now| match was {
        Some((was, before)) if was == now && before.len() == seen_now.len() => (now, before.iter().zip(&seen_now).map(|(a, b)| *a || *b).collect()),
        _ => (now, seen_now),
    });
    if form.parts_seen.as_ref().is_some_and(|(_, all)| all.iter().all(|s| *s)) {
        form.read_shown = now;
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
                "madeBy": { "tool": "pg_dump", "version": "18.7" }, "made": null, "complete": true, "hasDrops": true, "hasOwners": true,
                "dataOnly": false, "fits": true, "why": null, "whatToDo": null, "tool": null })
    }

    /// Under REPLACE on PostgreSQL, where a whole replace loses the owners and grants of what it
    /// makes again, the hover never says they are kept; the MySQL family's does.
    #[test]
    fn the_owners_hover_says_a_postgres_replace_does_not_keep_owners() {
        let pg = owners_hover(true, false, true);
        assert!(pg.ends_with("its owners and grants here are not kept.") && !pg.contains("keeps"), "{pg}");
        assert!(owners_hover(true, true, true).ends_with(OWNERS_REPLACE));
        assert_eq!(owners_hover(true, false, false), OWNERS_PG);
        assert_eq!(owners_hover(false, false, true), OWNERS_NONE);
    }

    /// A whole dump's `replaces.gone`: every entry the engine listed, of every kind, is said in
    /// the engine's words, a line for each kind in a fixed order, and what it did not list is
    /// counted on a line after them.
    #[test]
    fn a_whole_replace_says_everything_that_goes_with_its_tables_in_the_engines_words() {
        let words = |what: &str| format!("{what} goes with the table, and the file does not make it again.");
        let gone = |kind: &str, what: &str| json!({ "kind": kind, "table": "sc.p", "name": null, "makeAgain": null, "message": words(what) });
        let mut f = plain();
        let listed = [
            gone("row security", "Row-level security on sc.p"),
            gone("constraint", "The constraint p_n_check on sc.p"),
            gone("comment", "The comment on sc.p"),
            gone("constraint", "The constraint p_q_key on sc.p"),
            gone("column comment", "The comment on the column sc.p.n"),
        ];
        f["replaces"] = json!({ "schema": "", "objects": ["sc.p"], "existed": ["sc.p"], "refused": [], "token": "0123456789abcdef" });
        f["replaces"]["gone"] = json!(listed);
        f["replaces"]["goneCount"] = json!(5);
        let said = |f: &Json| -> Vec<(&str, String)> {
            whole_lines(f).into_iter().filter(|(t, ..)| t.starts_with("dialog-replace-gone")).map(|(t, w, _)| (t, w.to_string())).collect()
        };
        let both = format!("{} {}", words("The constraint p_n_check on sc.p"), words("The constraint p_q_key on sc.p"));
        assert_eq!(
            said(&f),
            [
                ("dialog-replace-gone-constraints", both),
                ("dialog-replace-gone-comments", words("The comment on sc.p")),
                ("dialog-replace-gone-column-comments", words("The comment on the column sc.p.n")),
                ("dialog-replace-gone-row-security", words("Row-level security on sc.p")),
            ]
        );
        assert!(whole_lines(&f).iter().all(|(.., danger)| !danger), "nothing of it stops REPLACE");
        // 100 listed of 101: the one not listed is counted.
        let many: Vec<Json> = (0..100).map(|i| gone("constraint", &format!("The constraint c{i} on sc.p"))).collect();
        f["replaces"]["gone"] = json!(many);
        f["replaces"]["goneCount"] = json!(101);
        let lines = said(&f);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].1.starts_with(&words("The constraint c0 on sc.p")) && lines[0].1.ends_with(&words("The constraint c99 on sc.p")));
        assert_eq!(lines[1], ("dialog-replace-gone-more", "…, and 1 more.".to_owned()));
    }

    /// A whole dump's `replaces`: what is made again, what is new, what loses its owner and
    /// grants, each from the engine's lists; a refusal stops REPLACE in its words; the token of
    /// the answer goes with the replace as `confirmed`; it is not a replace of rows.
    #[test]
    fn a_whole_replace_says_what_the_engine_listed_and_sends_its_token() {
        let mut f = plain();
        f["replaces"] = json!({ "schema": "", "rowsOf": ["sc.p"], "objects": ["sc.p", "sc.p_id_seq", "sc.n"], "existed": ["sc.p", "sc.p_id_seq"],
                                "refused": [], "lost": [{ "kind": "table", "object": "sc.p", "owner": "app", "grants": ["PUBLIC SELECT"] }],
                                "token": "0123456789abcdef" });
        assert!(Replaces::of(&f).is_none(), "not a replace of rows");
        let lines: Vec<(&str, String, bool)> = whole_lines(&f).into_iter().map(|(t, w, d)| (t, w.to_string(), d)).collect();
        assert_eq!(
            lines,
            [
                ("dialog-replace-again", "Dropped and made again from the file, with their rows: sc.p and sc.p_id_seq.".to_owned(), false),
                ("dialog-replace-new", "Made new: sc.n.".to_owned(), false),
                (
                    "dialog-replace-lost",
                    "Made again as you, so these lose their owner and grants here: sc.p (owner app; grants PUBLIC SELECT).".to_owned(),
                    false
                ),
            ]
        );
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("whole.sql");
        std::fs::write(&path, b"--").unwrap();
        form.file.text = path.display().to_string();
        form.reading(None, None);
        form.inspected(&path.display().to_string(), None, None, &Ok(f.clone()));
        form.into = Some("replace");
        assert_eq!(form.schema, None, "a whole dump has no SCHEMA");
        let params = form.params().unwrap();
        assert_eq!((params["confirmed"].clone(), params.get("schema")), (json!("0123456789abcdef"), None));
        f["replaces"]["refused"] = json!([{ "kind": "view", "schema": "rep", "name": "v", "dependsOn": "sc.p" }]);
        form.reading(None, None);
        form.inspected(&path.display().to_string(), None, None, &Ok(f));
        let why = "dbee won't replace: these are not in the file and depend on what it replaces: view rep.v (on sc.p).";
        assert_eq!(form.params(), Err(why.to_owned()));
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
    fn the_params_follow_the_choices() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("shop.dump");
        form.file.text = path.display().to_string();
        assert_eq!(form.next_read(), None, "no file there yet");
        std::fs::write(&path, b"PGDMP").unwrap();
        form.file.forget();
        assert_eq!(form.next_read(), Some((path.clone(), None)));
        form.reading(None, None);
        assert_eq!(form.next_read(), None, "read once");
        form.inspected(&path.display().to_string(), None, None, &Ok(archive()));
        assert_eq!(form.params(), Err(CHOOSE_INTO.to_owned()), "nothing chosen at first");
        form.into = Some("new");
        let p = form.params().unwrap();
        assert_eq!((p["into"].clone(), p["name"].clone(), p["keepOwners"].clone()), (json!("new"), json!("shop_2026_12_04"), json!(false)));
        assert!(p.get("tables").is_none(), "every table: no list");
        form.into = Some("replace");
        let unread = "dbee could not read what this file would replace in shop, so it won't replace. Look again, or import into a new database.";
        assert_eq!(form.params(), Err(unread.to_owned()), "no `replaces`: no replace");
        let mut read = archive();
        read["replaces"] =
            json!({ "schema": "", "rowsOf": [], "objects": [], "existed": [], "refused": [], "lost": [], "token": "0123456789abcdef" });
        form.inspected(&path.display().to_string(), None, None, &Ok(read));
        let p = form.params().unwrap();
        assert!(p.get("name").is_none() && p.get("database").is_none(), "PostgreSQL replaces the open database");
        assert_eq!((p["confirmed"].clone(), p.get("keepOwners")), (json!("0123456789abcdef"), None), "the answer's token; no owners kept");
        form.ticked = vec![false];
        let p = form.params().unwrap();
        assert!(p.get("tables").is_none(), "a replace takes every table: {p}");
        form.into = Some("new");
        assert_eq!(form.params(), Err(TICK_ONE.to_owned()));
    }

    /// A read of the same file keeps the user's ticks; one that lists other tables ticks them all
    /// again and says so.
    #[test]
    fn a_read_of_the_same_tables_keeps_the_ticks() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("shop.dump");
        std::fs::write(&path, b"PGDMP").unwrap();
        form.file.text = path.display().to_string();
        let mut two = archive();
        two["tables"] = json!([{ "schema": "public", "table": "a" }, { "schema": "public", "table": "b" }]);
        form.inspected(&path.display().to_string(), None, None, &Ok(two.clone()));
        form.ticked = vec![true, false];
        form.inspected(&path.display().to_string(), None, None, &Ok(two.clone()));
        assert_eq!((form.ticked.clone(), form.ticks_reset), (vec![true, false], false), "the same list: the user's ticks");
        two["tables"] = json!([{ "schema": "public", "table": "a" }, { "schema": "public", "table": "c" }]);
        form.inspected(&path.display().to_string(), None, None, &Ok(two));
        assert_eq!((form.ticked.clone(), form.ticks_reset), (vec![true, true], true), "another list: all ticked, and said");
    }

    /// On MySQL and MariaDB REPLACE is off with one sentence; NEW DATABASE is not.
    #[test]
    fn replace_is_not_offered_on_the_mysql_family() {
        let home = dbee_testkit::temp_home(None, None);
        let path = home.home.join("app.sql");
        std::fs::write(&path, b"-- MySQL dump").unwrap();
        for (kind, product) in [(DbKind::MySql, "MySQL"), (DbKind::MariaDb, "MariaDB")] {
            let data = json!({ "connection": 1, "database": "app", "folder": home.home });
            let mut form = ImportForm::new(&data, Some(kind), ("App", "8.4.3"), "", None, None);
            form.file.text = path.display().to_string();
            form.inspected(&path.display().to_string(), None, None, &Ok(plain()));
            form.into = Some("replace");
            let later = format!("Replacing a database is not available on {product} yet. Import into a new database instead.");
            assert_eq!(form.params(), Err(later));
            form.into = Some("new");
            form.name = "app_copy".into();
            assert!(form.params().is_ok(), "{product}: a new database is offered");
        }
    }

    /// While an interrupted replace of this database waits for UNDO, REPLACE is off with the
    /// reason; NEW DATABASE is not.
    #[test]
    fn replace_waits_for_the_undo_of_an_interrupted_one() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "app-db-1", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("App", "PostgreSQL 17.2"), "", None, None);
        let path = home.home.join("app.sql");
        std::fs::write(&path, b"-- PostgreSQL database dump").unwrap();
        form.file.text = path.display().to_string();
        let mut read = plain();
        read["replaces"] =
            json!({ "schema": "", "rowsOf": [], "objects": [], "existed": [], "refused": [], "lost": [], "token": "0123456789abcdef" });
        form.inspected(&path.display().to_string(), None, None, &Ok(read));
        form.into = Some("replace");
        assert!(form.params().is_ok(), "nothing listed: REPLACE may run");
        form.interrupted = true;
        assert_eq!(form.params(), Err("An earlier import into app-db-1 was interrupted: undo it first.".to_owned()));
        form.into = Some("new");
        form.name = "app_copy".into();
        assert!(form.params().is_ok(), "a new database is not held up");
    }

    /// A file of rows for the open PostgreSQL database, as `database.inspectFile` reads it for
    /// `schema`: what its replace deletes, and what of the user's is on those tables.
    fn rows(schema: &str) -> Json {
        let mut f = plain();
        f["dataOnly"] = json!(true);
        f["replaces"] = json!({
            "schema": schema, "tables": ["orders", "notes"],
            "rowsOf": [format!("{schema}.notes"), format!("{schema}.orders"), format!("{schema}.orders_2025")],
            "triggers": [{ "table": format!("{schema}.notes"), "name": "audit_notes" }], "triggerCount": 1,
            "rules": [], "ruleCount": 0,
            "policies": [{ "table": format!("{schema}.notes"), "name": "own_rows" }], "policyCount": 1,
            "token": format!("token-{schema}"),
        });
        f
    }

    /// The sentence counts every relation whose rows go, partitions among them; one is `this table`.
    #[test]
    fn the_rows_sentence_counts_every_relation_whose_rows_go() {
        let r = Replaces::of(&rows("sc")).unwrap();
        assert_eq!(rows_sentence(&r).to_string(), "Deletes every row of these 3 tables in sc and fills them from the file. Their structure stays.");
        let mut one = rows("sc");
        one["replaces"]["rowsOf"] = json!(["sc.notes"]);
        let r = Replaces::of(&one).unwrap();
        assert_eq!(rows_sentence(&r).to_string(), "Deletes every row of this table in sc and fills it from the file. Its structure stays.");
        assert!(Replaces::of(&plain()).is_none(), "no replaces: no list");
    }

    /// Triggers and policies are named with their tables; past the ones the engine lists, the
    /// count says how many more.
    #[test]
    fn triggers_and_policies_are_named_and_counted() {
        let r = Replaces::of(&rows("sc")).unwrap();
        assert_eq!(triggers_line(&r).map(|w| w.to_string()).as_deref(), Some("These run for every row deleted and added: audit_notes on sc.notes."));
        assert_eq!(
            policies_line(&r).map(|w| w.to_string()).as_deref(),
            Some("Row security is off for the import, so these policies don't apply: own_rows on sc.notes.")
        );
        let mut many = rows("sc");
        many["replaces"]["triggers"] = json!([{ "table": "sc.a", "name": "t1" }, { "table": "sc.b", "name": "t2" }]);
        many["replaces"]["triggerCount"] = json!(105);
        many["replaces"]["policies"] = json!([]);
        many["replaces"]["policyCount"] = json!(0);
        let r = Replaces::of(&many).unwrap();
        assert_eq!(
            triggers_line(&r).map(|w| w.to_string()).as_deref(),
            Some("These run for every row deleted and added: t1 on sc.a, t2 on sc.b and 103 more.")
        );
        assert!(policies_line(&r).is_none(), "no policy: no line");
    }

    /// A rule on a relation whose rows go turns REPLACE off with the rule's sentence.
    #[test]
    fn a_rule_turns_replace_off_and_says_why() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("rows.sql");
        std::fs::write(&path, b"-- dbee rows export (PostgreSQL)").unwrap();
        form.file.text = path.display().to_string();
        let mut f = rows("sc");
        f["replaces"]["rules"] = json!([{ "table": "sc.notes", "name": "keep_old" }]);
        f["replaces"]["ruleCount"] = json!(1);
        form.reading(None, None);
        form.inspected(&path.display().to_string(), None, None, &Ok(f));
        form.into = Some("replace");
        let rule = "A rule on sc.notes (keep_old) changes what a delete does, so dbee won't replace it.";
        assert_eq!(form.params(), Err(rule.to_owned()));
    }

    /// SCHEMA starts on the engine's schema; another one is asked of the engine again, REPLACE
    /// waits for its answer, an answer for an earlier choice is dropped, and the params name the
    /// schema.
    #[test]
    fn another_schema_is_asked_again_and_named_in_the_params() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("rows.sql");
        std::fs::write(&path, b"-- dbee rows export (PostgreSQL)").unwrap();
        let shown = path.display().to_string();
        form.file.text = shown.clone();
        assert_eq!(form.next_read(), Some((path.clone(), None)), "the engine's schema first");
        form.reading(None, None);
        form.inspected(&shown, None, None, &Ok(rows("public")));
        assert_eq!(form.schema.as_deref(), Some("public"), "the engine's schema chosen");
        assert_eq!(form.next_read(), None, "nothing to ask");
        form.into = Some("replace");
        assert_eq!(form.params().map(|p| p["schema"].clone()), Ok(json!("public")));
        form.schema = Some("sc".into());
        assert_eq!(form.next_read(), Some((path.clone(), Some("sc".into()))), "asked again");
        form.reading(None, Some("sc".into()));
        assert_eq!(form.params(), Err("Reading what the file replaces in sc…".to_owned()));
        form.inspected(&shown, Some("public"), None, &Ok(rows("public")));
        assert!(form.params().is_err(), "an answer for an earlier choice is dropped");
        form.inspected(&shown, Some("sc"), None, &Ok(rows("sc")));
        assert_eq!(form.params().map(|p| p["schema"].clone()), Ok(json!("sc")));
        assert_eq!(form.replaces().map(|r| r.rows_of.len()), Some(3));
    }

    /// A form on `rows.sql` read for `public` (job 1), REPLACE chosen and its list seen.
    fn seen_on_public(home: &dbee_testkit::TempHome) -> (ImportForm, PathBuf, String) {
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        let path = home.home.join("rows.sql");
        std::fs::write(&path, b"-- dbee rows export (PostgreSQL)").unwrap();
        let shown = path.display().to_string();
        form.file.text = shown.clone();
        form.reading(Some(JobId(1)), None);
        form.inspected(&shown, None, Some(JobId(1)), &Ok(rows("public")));
        form.into = Some("replace");
        form.read_shown = form.shown();
        assert!(form.replace_read(), "seen");
        (form, path, shown)
    }

    /// SCHEMA public → sc → public with sc's read still running: REPLACE is off while any read
    /// runs; an answer to an earlier read is dropped; the latest one, for sc, no longer on the
    /// screen, is dropped too and SCHEMA stays the user's pick; public is asked again, and REPLACE
    /// waits until that new answer has been seen.
    #[test]
    fn only_the_latest_answer_for_the_schema_on_the_screen_is_taken() {
        let home = dbee_testkit::temp_home(None, None);
        let (mut form, path, shown) = seen_on_public(&home);
        form.schema = Some("sc".into());
        assert_eq!(form.next_read(), Some((path.clone(), Some("sc".into()))));
        form.reading(Some(JobId(2)), Some("sc".into()));
        form.schema = Some("public".into());
        assert!(!form.replace_read(), "REPLACE off while a read runs, though public's list is the one seen");
        assert_eq!(form.params(), Err("Reading what the file replaces in public…".to_owned()));
        assert_eq!(form.next_read(), None, "one read at a time");
        form.inspected(&shown, None, Some(JobId(1)), &Ok(rows("public")));
        assert_eq!(form.reading, Some(JobId(2)), "an earlier read's answer is dropped");
        form.inspected(&shown, Some("sc"), Some(JobId(2)), &Ok(rows("sc")));
        assert_eq!(form.schema.as_deref(), Some("public"), "SCHEMA stays what the user picked");
        assert_eq!(form.replaces().map(|r| r.schema), Some("public".to_owned()), "sc's answer not taken");
        assert_eq!(form.next_read(), Some((path.clone(), Some("public".into()))), "public asked again");
        form.reading(Some(JobId(3)), Some("public".into()));
        form.inspected(&shown, Some("public"), Some(JobId(3)), &Ok(rows("public")));
        assert!(!form.replace_read(), "the new answer waits to be seen");
        form.read_shown = form.shown();
        assert_eq!(form.params().map(|p| p["schema"].clone()), Ok(json!("public")));
    }

    /// The engine's schema is SCHEMA's for a file's first read only: an answer that names another
    /// schema does not move SCHEMA.
    #[test]
    fn the_engines_schema_is_taken_for_the_first_read_only() {
        let home = dbee_testkit::temp_home(None, None);
        let (mut form, _, shown) = seen_on_public(&home);
        form.schema = Some("sc".into());
        form.reading(Some(JobId(2)), Some("sc".into()));
        form.inspected(&shown, Some("sc"), Some(JobId(2)), &Ok(rows("other")));
        assert_eq!(form.schema.as_deref(), Some("sc"));
        assert!(form.params().is_err(), "an answer for another schema than asked: nothing to act on");
    }

    /// The dialog back after a refusal reads the file again for SCHEMA as picked, keeps the
    /// refusal in view, and REPLACE waits for the new answer to be seen.
    #[test]
    fn a_refused_form_reads_again_before_replace() {
        let home = dbee_testkit::temp_home(None, None);
        let (mut form, path, shown) = seen_on_public(&home);
        form.refusal = Some(("refused".into(), None));
        form.ask_again();
        assert!(!form.replace_read(), "the old sight no longer counts");
        assert_eq!(form.next_read(), Some((path, Some("public".into()))));
        form.reading(Some(JobId(2)), Some("public".into()));
        assert!(form.refusal.is_some(), "the refusal stays above the new read");
        form.inspected(&shown, Some("public"), Some(JobId(2)), &Ok(rows("public")));
        assert!(!form.replace_read(), "the new answer waits to be seen");
        form.read_shown = form.shown();
        assert!(form.replace_read());
    }

    /// REPLACE waits for what it deletes to be seen: a sizing pass lays the body out without
    /// drawing it, so what it holds never counts as seen there, nor outside the window.
    #[test]
    fn a_sizing_pass_never_counts_as_seen() {
        let ctx = egui::Context::default();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 420.0))), ..Default::default() };
        let mut said = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            said.clear();
            let inside = egui::Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(100.0, 40.0));
            said.push(("shown", seen(ui, inside)));
            ui.scope_builder(egui::UiBuilder::new().sizing_pass(), |ui| said.push(("sizing pass", seen(ui, inside))));
            ui.scope_builder(egui::UiBuilder::new().invisible(), |ui| said.push(("invisible", seen(ui, inside))));
            said.push(("below the window", seen(ui, inside.translate(egui::vec2(0.0, 600.0)))));
        });
        // No painter takes the font atlas here.
        out.textures_delta.clear();
        assert_eq!(said, [("shown", true), ("sizing pass", false), ("invisible", false), ("below the window", false)]);
    }

    /// Frames of a body whose view is `view` high, over parts `heights` high under a block
    /// `above` high, each part a field's gap below the one before, at `ppp` pixels per point,
    /// `key` pressed in every other frame, from the top for Page Down and from the end for Page
    /// Up: which parts have been whole in view, and how far past the view's edges the part a key
    /// paged to lay at most in the frame right after the key, before anything asks whether it
    /// is seen.
    fn paged(view: f32, above: f32, heights: &[f32], presses: usize, key: egui::Key, ppp: f32) -> (Vec<bool>, f32) {
        let ctx = egui::Context::default();
        let mut ever = vec![false; heights.len()];
        let mut landed = 0.0f32;
        let mut pressed_at = None;
        for f in 0..2 * presses + 2 {
            let mut input =
                egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 2000.0))), ..Default::default() };
            input.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(ppp);
            if f % 2 == 1 {
                input.events.push(egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE });
            }
            let mut out = ctx.run_ui(input, |ui| {
                // As in the dialog's body: egui keeps the item spacing of the ui a scroll area is
                // shown in off a part it scrolls to the view's edge, and the body sets it to none
                // there. Set inside the scroll area's closure it would reach only its content.
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut area = egui::ScrollArea::vertical().max_height(view).auto_shrink(false);
                if f == 0 && key == egui::Key::PageUp {
                    area = area.vertical_scroll_offset(1.0e5);
                }
                area.show(ui, |ui| {
                    ui.allocate_exact_size(egui::vec2(100.0, above), egui::Sense::hover());
                    let mut parts = Vec::new();
                    for h in heights {
                        ui.add_space(FIELD_GAP);
                        parts.push(ui.allocate_exact_size(egui::vec2(100.0, *h), egui::Sense::hover()).0);
                    }
                    ui.allocate_exact_size(egui::vec2(100.0, 300.0), egui::Sense::hover());
                    let clip = ui.clip_rect();
                    // The part a key paged to is the first whose top is at the view's top for
                    // Page Down, the last whose bottom is at its bottom for Page Up.
                    if let Some(top) = pressed_at.take()
                        && top != parts[0].top()
                    {
                        let to = if key == egui::Key::PageDown {
                            parts.iter().find(|p| p.top() >= clip.top() - PIXEL)
                        } else {
                            parts.iter().rev().find(|p| p.bottom() <= clip.bottom() + PIXEL)
                        };
                        if let Some(p) = to {
                            landed = landed.max((clip.top() - p.top()).max(p.bottom() - clip.bottom()));
                        }
                    }
                    if f % 2 == 1 {
                        pressed_at = Some(parts[0].top());
                    }
                    page_by_parts(ui, &parts, FIELD_GAP);
                    for (e, p) in ever.iter_mut().zip(&parts) {
                        *e |= seen(ui, *p);
                    }
                });
            });
            out.textures_delta.clear();
        }
        (ever, landed)
    }

    /// Page Down brings each part whole into view, also one exactly as tall as the view less a
    /// field's gap, and on fractional heights, where egui rounds the scroll to whole pixels.
    #[test]
    fn page_down_shows_a_part_exactly_as_tall_as_the_view_less_a_gap() {
        let down = |view, above, heights: &[f32]| paged(view, above, heights, 6, egui::Key::PageDown, 1.0).0;
        assert_eq!(down(200.0, 150.0, &[40.0, 200.0 - FIELD_GAP, 40.0]), [true, true, true]);
        assert_eq!(down(199.6, 150.3, &[40.3, 199.6 - FIELD_GAP, 40.7]), [true, true, true]);
        assert_eq!(down(335.4, 93.4, &[20.6, 335.4 - FIELD_GAP, 17.3]), [true, true, true]);
    }

    /// Every case of [`paging_never_steps_past_a_part_no_taller_than_the_view`] that `key`, at
    /// `ppp` pixels per point, gets wrong: a part no taller than the view never seen, or a part
    /// it paged to landing more than half a pixel and egui's rounding of the part's edges past
    /// the view's edges.
    fn paging_wrong(key: egui::Key, ppp: f32) -> Vec<String> {
        let mut wrong = Vec::new();
        for view in [200.0f32, 199.6, 335.4, 120.0] {
            for above in [150.0f32, 93.4, 0.3, 411.7] {
                for d in [-1.0f32, -0.5, -0.03, 0.0, 0.03, 0.4, 0.9, 1.0, FIELD_GAP / 2.0, FIELD_GAP] {
                    let mid = view - FIELD_GAP + d;
                    let (ever, landed) = paged(view, above, &[40.3, mid, 40.7, view - FIELD_GAP, 17.3], 12, key, ppp);
                    if !ever.iter().all(|e| *e) || landed > 0.5 / ppp + 2.0 * egui::emath::GUI_ROUNDING + 0.001 {
                        wrong.push(format!("{key:?} at {ppp} view {view} above {above} part {mid}: seen {ever:?}, landed {landed} past an edge"));
                    }
                }
            }
        }
        wrong
    }

    /// Page Down and Page Up bring every part no taller than the view whole into view, also one
    /// exactly as tall as the view and one taller than the view less a field's gap, on whole and
    /// fractional heights, offsets and pixel sizes, and go on to the parts after it; each lands
    /// the part it pages to within half a pixel of the view's edges.
    #[test]
    fn paging_never_steps_past_a_part_no_taller_than_the_view() {
        let mut wrong = Vec::new();
        for key in [egui::Key::PageDown, egui::Key::PageUp] {
            for ppp in [1.0f32, 1.25] {
                wrong.extend(paging_wrong(key, ppp));
            }
        }
        assert!(wrong.is_empty(), "{} cases:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// A part taller than the view by more than two pixels is never counted seen, however often
    /// Page Down is pressed, and Page Down gets past it to the part after it.
    #[test]
    fn page_down_never_counts_a_part_taller_than_the_view_seen_and_gets_past_it() {
        for view in [200.0f32, 199.6, 335.4] {
            for extra in [2.5f32, 3.0, 10.0, 80.0] {
                let (ever, _) = paged(view, 150.0, &[40.0, view + extra, 40.0], 16, egui::Key::PageDown, 1.0);
                assert_eq!(ever, [true, false, true], "view {view}: a part {extra} taller");
            }
        }
    }

    /// A replace of rows that other tables' foreign keys refuse says so in the import's words,
    /// each key with the table it references; the whole replace's refusal line says nothing of it.
    #[test]
    fn a_rows_replace_refused_for_outside_keys_names_each_key() {
        let key =
            |table: &str, on: &str| json!({ "kind": "foreignKey", "schema": "sc3", "name": format!("{table}.{table}_id_fkey"), "dependsOn": on });
        let mut facts =
            json!({ "replaces": { "schema": "sc3", "rowsOf": ["sc3.notes"], "refused": [key("refs", "sc3.notes")], "token": "0123456789abcdef" } });
        let r = Replaces::of(&facts).unwrap();
        assert_eq!(
            keys_line(&r).unwrap().to_string(),
            "The foreign key sc3.refs.refs_id_fkey references sc3.notes, whose rows the file replaces: a file of rows replaces only tables no other table references."
        );
        assert!(refused_line(&facts).is_none());
        facts["replaces"]["refused"] = json!([key("refs", "sc3.notes"), key("more", "sc3.orders")]);
        assert_eq!(
            keys_line(&Replaces::of(&facts).unwrap()).unwrap().to_string(),
            "The foreign keys sc3.refs.refs_id_fkey (on sc3.notes) and sc3.more.more_id_fkey (on sc3.orders) reference tables whose rows the file replaces: a file of rows replaces only tables no other table references."
        );
        facts["replaces"]["refused"] = json!([]);
        assert!(keys_line(&Replaces::of(&facts).unwrap()).is_none());
    }

    /// REPLACE off for a whole replace's refusal, then for rows that reference nothing (which
    /// comes first): the line under the buttons is told the line the refusal stands in.
    #[test]
    fn a_whole_replace_refused_or_blocked_is_named_by_its_line() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "database": "shop", "folder": home.home });
        let mut form = ImportForm::new(&data, Some(DbKind::Postgres), ("Shop local", "PostgreSQL 14.25"), "", None, None);
        form.file.text = home.home.join("shop.sql").display().to_string();
        let view = json!({ "kind": "view", "schema": "public", "name": "order_totals", "dependsOn": "public.orders" });
        let mut facts = json!({ "replaces": { "schema": "public", "objects": ["public.orders"], "refused": [view], "token": "0123456789abcdef" } });
        form.facts = Some(facts.clone());
        form.into = Some("replace");
        assert_eq!(form.off(), refused_line(&facts).map(|l| l.to_string()));
        assert_eq!(form.refusal_note(), Some(("dialog-replace-refused", "Objects outside the file keep Replace off")));
        facts["replaces"]["blocked"] = json!({ "message": "dbee can't compare the rows that reference nothing." });
        form.facts = Some(facts.clone());
        assert_eq!(form.off(), blocked_line(&facts).map(|l| l.to_string()));
        assert_eq!(form.refusal_note(), Some(("dialog-replace-blocked", "Rows that reference nothing keep Replace off")));
        form.into = Some("new");
        assert_eq!(form.refusal_note(), None, "IMPORT is not off for a refusal of REPLACE");
    }
}
