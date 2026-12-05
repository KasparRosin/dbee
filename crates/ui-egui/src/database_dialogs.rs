//! Export Database… (flows-db §2): `database.export`'s `exportDatabase` dialog, from the File menu
//! (and on MySQL and MariaDB a schema row's menu).
//!
//! Title `Export database`; a text line naming the connection and the database with its table
//! count; WHAT (STRUCTURE AND DATA, STRUCTURE, DATA); SCOPE (WHOLE DATABASE, TABLES) with, on
//! PostgreSQL, FORMAT (ARCHIVE, SQL) beside it; on PostgreSQL with SQL, "Keep owners and grants";
//! with TABLES the check list, none ticked at first; FILE with CHOOSE, named as flows-db §2.3 says
//! (`shop-<stamp>.dump`, `shop-structure-<stamp>.sql`, `public.orders-<stamp>.dump`,
//! `shop-3-tables-<stamp>.sql`) until a name is typed; then the tool line, read from the
//! connection's `ToolState` (`database.findTools` runs each time the dialog opens): `Runs
//! pg_dump 18.7 (/usr/lib/postgresql/18/bin).`, and `The file will need PostgreSQL tools 17 or
//! newer to read it.` when the dialog data says `needsTool17`. Without a fitting tool, in the
//! Flatpak build, or with a refusal known before the run, its line says so and EXPORT is off
//! with the reason on hover (the tool block with its install lines is ui-work S11). SQLite has
//! no tool and no FORMAT.
//!
//! The outcome is the export's notice ([`crate::transfers::ended`]).
//!
//! Automation ids: `dialog-text`, `dialog-what` (value `both`, `structure`, `data`) and its
//! segments `dialog-what-<id>`, `dialog-scope` (`whole`, `tables`) and `dialog-scope-<id>`,
//! `dialog-format` (`archive`, `sql`) and `dialog-format-<id>`, `dialog-keep-owners`,
//! `dialog-tables-*` (the check list), `dialog-file`, `dialog-file-error`, `dialog-file-note`,
//! `dialog-choose`, `dialog-tool` (value `{state, tool, version, path}`, state `asking`,
//! `found`, `picked`, `missing`, `sandboxed`, `refused`), `dialog-needs-tool17`, `dialog-refused`
//! (value `{code, why, whatToDo}`), `dialog-ok`, `dialog-cancel`.

use std::path::{Path, PathBuf};

use dbee_config::DbKind;
use dbee_engine::cmd::database::ToolState;
use dbee_engine::{EngineError, JobId, Json, Need};
use egui::Key;
use serde_json::json;

use crate::automation::Tags;
use crate::components::check_list::{self, CheckList, Item as ListItem};
use crate::components::checkbox::Checkbox;
use crate::components::dialog::{self, Button};
use crate::components::input::label;
use crate::components::segmented::Segmented;
use crate::components::tooltip::Hint;
use crate::connections::tilde;
use crate::export_dialog::{NO_FOLDER, NOT_WHOLE, REPLACES, SHORT_WINDOW, TICK_ONE, default_folder, file_row, note_line, qualified, stamp, untilde};
use crate::picker::{self, Answer, Ask, Wanted};
use crate::theme::size::{CHECK_LIST_ROWS, CHECK_LIST_SHORT_ROWS, DIALOG_BODY_GAP, FIELD_GAP};
use crate::theme::{self, Words};
use crate::tree::thousands;

/// WHAT's segments: its param and its words.
const WHAT: [(&str, &str); 3] = [("both", "Structure and data"), ("structure", "Structure"), ("data", "Data")];
const SCOPE: [(&str, &str); 2] = [("whole", "Whole database"), ("tables", "Tables")];
const FORMAT: [(&str, &str); 2] = [("archive", "Archive"), ("sql", "SQL")];
/// The hovers of WHAT's and FORMAT's segments, and of Keep owners (flows-db §2.1).
const STRUCTURE_HOVER: &str = "Tables, views, functions and the rest, without rows.";
const DATA_HOVER: &str = "Rows only, for tables that already exist where it goes.";
const ARCHIVE_HOVER: &str = "PostgreSQL's custom archive (.dump): compressed, and an import can pick tables from it.";
const SQL_HOVER: &str = "Plain SQL (.sql): readable, imported whole.";
const KEEP_OWNERS_HOVER: &str = "Off: the file makes no owners and no GRANTs, so it imports anywhere. On: for a backup going back to this server.";
/// The line under the list when every table is ticked.
const ONLY_TABLES: &str = "Only tables: views, functions and other objects are left out.";
/// The line under the tool line when the tool is 17 or newer.
const NEEDS_17: &str = "The file will need PostgreSQL tools 17 or newer to read it.";
/// SCOPE and FORMAT side by side, 16 apart; SCOPE's column as wide as its segments, so the
/// labels over them do not stretch the dialog past its 440 (flows-db §2.1: ≈ 192 + 16 + 120).
const PAIR_GAP: f32 = 16.0;
const SCOPE_W: f32 = 192.0;
const FORMAT_W: f32 = 120.0;
/// The gap over the tool line, after FILE's kept error room.
const TOOL_GAP: f32 = 12.0;

/// The tool, as the dialog knows it this frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Tool {
    /// SQLite: dbee writes the file itself.
    None,
    /// `database.findTools` runs (or has not run yet).
    Asking,
    Known(Box<ToolState>),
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
    /// Every table: schema and name.
    tables: Vec<(String, String)>,
    ticked: Vec<bool>,
    what: &'static str,
    whole: bool,
    archive: bool,
    keep_owners: bool,
    needs_17: bool,
    file: String,
    folder: PathBuf,
    /// The stamp the file name keeps while the dialog is open.
    stamp: String,
    /// A name was typed or picked: the dialog no longer names the file.
    typed: bool,
    error: Option<String>,
    error_seen: Option<String>,
    checked: Option<(String, bool)>,
    ticket: Option<u64>,
    allowed: Option<Vec<PathBuf>>,
    /// The `database.findTools` job the dialog started.
    pub(crate) looking: Option<JobId>,
    /// The dialog has started its search for the tool.
    pub(crate) searched: bool,
}

/// What the dialog asked for this frame.
pub(crate) enum Act {
    None,
    Cancel,
    Export(Json),
}

impl DatabaseForm {
    /// The form for `database.export`'s dialog data `data` on a connection of `kind` named
    /// `connection_name`; `database` is the connection's when the data names none; `allowed` the
    /// isolated run's folders.
    pub(crate) fn new(data: &Json, kind: Option<DbKind>, connection_name: &str, database: &str, allowed: Option<Vec<PathBuf>>) -> DatabaseForm {
        let tables: Vec<(String, String)> = data["tables"]
            .as_array()
            .map(|t| t.iter().filter_map(|t| Some((t["schema"].as_str()?.to_owned(), t["table"].as_str()?.to_owned()))).collect())
            .unwrap_or_default();
        let database = data["database"].as_str().filter(|d| !d.is_empty()).unwrap_or(database).to_owned();
        let mut form = DatabaseForm {
            connection: data["connection"].clone(),
            kind,
            connection_name: connection_name.to_owned(),
            database,
            ticked: vec![false; tables.len()],
            tables,
            what: "both",
            whole: true,
            archive: kind == Some(DbKind::Postgres),
            keep_owners: false,
            needs_17: data["needsTool17"] == true,
            file: String::new(),
            folder: data["folder"].as_str().map(PathBuf::from).or_else(default_folder).unwrap_or_default(),
            stamp: stamp(),
            typed: false,
            error: None,
            error_seen: None,
            checked: None,
            ticket: None,
            allowed,
            looking: None,
            searched: false,
        };
        form.name_file();
        form
    }

    fn postgres(&self) -> bool {
        self.kind == Some(DbKind::Postgres)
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

    /// The tables ticked.
    fn picked(&self) -> Vec<&(String, String)> {
        self.tables.iter().zip(&self.ticked).filter(|(_, t)| **t).map(|(n, _)| n).collect()
    }

    /// The file's name for what is chosen (flows-db §2.3), in the folder, unless one was typed.
    fn name_file(&mut self) {
        if self.typed {
            return;
        }
        let ext = if self.postgres() && self.archive { "dump" } else { "sql" };
        let base = file_part(&self.database);
        let picked = self.picked();
        let mut stem = match (self.whole, picked.as_slice()) {
            (false, [(schema, table)]) => file_part(&qualified(schema, table)),
            (false, many) if many.len() > 1 => format!("{base}-{}-tables", many.len()),
            _ => base,
        };
        match self.what {
            "structure" => stem.push_str("-structure"),
            "data" => stem.push_str("-data"),
            _ => {}
        }
        self.file = tilde(&self.folder.join(format!("{stem}-{}.{ext}", self.stamp)).display().to_string());
    }

    /// Whether the dialog may ask the file system about `path` (an isolated run's folders only).
    fn may_look(&self, path: &Path) -> bool {
        match &self.allowed {
            None => true,
            Some(dirs) => !path.components().any(|c| matches!(c, std::path::Component::ParentDir)) && dirs.iter().any(|d| path.starts_with(d)),
        }
    }

    /// Whether a file is at FILE now (asked once per text typed).
    fn there(&mut self) -> bool {
        let text = self.file.trim().to_owned();
        match &self.checked {
            Some((t, there)) if *t == text => *there,
            _ => {
                let path = untilde(&text);
                let there = !text.is_empty() && self.may_look(&path) && path.is_file();
                self.checked = Some((text, there));
                there
            }
        }
    }

    /// The params EXPORT runs `database.export` with, or why it cannot run yet (said under FILE).
    fn params(&mut self) -> Result<Json, &'static str> {
        let path = untilde(self.file.trim());
        if !path.is_absolute() {
            return Err(NOT_WHOLE);
        }
        if self.may_look(&path) && !path.parent().is_some_and(Path::is_dir) {
            return Err(NO_FOLDER);
        }
        let mut params = json!({ "connection": self.connection, "path": path, "what": self.what, "force": self.there() });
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

    /// EXPORT was refused at once with `e`: an error about the file shows under FILE and the
    /// dialog stays (`true`); any other is not the dialog's (`false`).
    pub(crate) fn refused(&mut self, e: &EngineError) -> bool {
        match e {
            EngineError::Needs { need: Need::Confirm { what }, .. } if what == "overwriteFile" => {
                self.checked = Some((self.file.trim().to_owned(), true));
                true
            }
            EngineError::Db { code: "config" | "file", .. } | EngineError::BadParams { .. } => {
                self.error = Some(crate::app::notice_text(e));
                self.error_seen = None;
                true
            }
            _ => false,
        }
    }

    fn ask(&self) -> Ask {
        let path = untilde(self.file.trim());
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (words, ext): (&str, &'static [&'static str]) =
            if self.postgres() && self.archive { ("PostgreSQL archive", &["dump"]) } else { ("SQL", &["sql"]) };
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

/// The tool line's state for `ui.inspect`, and what the line and EXPORT's hover say: the words
/// (body, danger when it stops the export), a second grey line, and why EXPORT is off.
struct ToolSays {
    state: &'static str,
    value: Json,
    line: Option<(Words, bool)>,
    second: Option<String>,
    off: Option<String>,
}

fn tool_says(tool: &Tool, name: &str) -> ToolSays {
    let blank = |state| ToolSays { state, value: json!({ "state": state, "tool": name }), line: None, second: None, off: None };
    match tool {
        Tool::None => blank("none"),
        Tool::Asking => ToolSays {
            line: Some((Words::from("Looking for ").name(name).plain("…"), false)),
            off: Some(format!("Looking for {name}.")),
            ..blank("asking")
        },
        Tool::Failed(why) => ToolSays {
            line: Some((Words::from("dbee couldn't look for ").name(name).plain(format!(": {why}")), true)),
            off: Some(format!("dbee couldn't look for {name}.")),
            ..blank("missing")
        },
        Tool::Known(t) => {
            let needs = format!("dbee needs {} {} or newer.", t.needs.tool, t.needs.at_least);
            if let Some(r) = &t.refusal {
                let value = json!({ "code": r.code, "why": r.why.message, "whatToDo": r.what_to_do.message });
                return ToolSays {
                    value,
                    line: Some((Words::from(r.why.message.as_str()), true)),
                    second: Some(r.what_to_do.message.clone()),
                    off: Some(r.why.message.clone()),
                    ..blank("refused")
                };
            }
            if t.sandboxed {
                let engine = match t.family.as_str() {
                    "mysql" => "MySQL",
                    "mariadb" => "MariaDB",
                    _ => "PostgreSQL",
                };
                let words = format!("Exporting and importing a {engine} database needs the .deb, .rpm or AppImage build of dbee.");
                return ToolSays { line: Some((Words::from(words), false)), off: Some(needs), ..blank("sandboxed") };
            }
            match &t.chosen {
                Some(c) => {
                    let folder = Path::new(&c.path).parent().map(|p| tilde(&p.display().to_string())).unwrap_or_default();
                    let state = if c.picked { "picked" } else { "found" };
                    ToolSays {
                        state,
                        value: json!({ "state": state, "tool": c.tool, "version": c.version, "path": c.path }),
                        line: Some((Words::from("Runs ").name(c.tool.as_str()).plain(format!(" {} (", c.version)).name(folder).plain(")."), false)),
                        second: None,
                        off: None,
                    }
                }
                None => ToolSays {
                    line: Some((Words::from("dbee needs ").name(t.needs.tool.as_str()).plain(format!(" {} or newer.", t.needs.at_least)), true)),
                    off: Some(needs),
                    ..blank("missing")
                },
            }
        }
    }
}

/// Draws the dialog for `form` with the tool as the window knows it, and acts on it.
pub(crate) fn draw(ctx: &egui::Context, form: &mut DatabaseForm, tool: &Tool, pickers: &mut picker::Pickers, tags: &mut Tags) -> Act {
    if let Some(answer) = form.ticket.and_then(|t| pickers.take(t)) {
        form.ticket = None;
        match &answer {
            Answer::Picked(path) => {
                form.file = tilde(&path.display().to_string());
                form.typed = true;
                form.error = None;
            }
            other => form.error = picker::said(other).map(str::to_owned),
        }
    }
    let short = ctx.content_rect().height() < SHORT_WINDOW;
    let there = form.there();
    let says = tool_says(tool, form.tool_name());
    let mut choose = false;
    let mut entered = false;
    let text = Words::default()
        .name(form.connection_name.as_str())
        .plain(" · ")
        .name(form.database.as_str())
        .plain(format!(", {} tables", thousands(form.tables.len() as u64)));
    let id = egui::Id::new("dbee-dialog").with("exportDatabase");
    let t = theme::tokens(ctx);
    let shown = dialog::Dialog::new(id, "Export database")
        .text(text.clone())
        .body(|ui, buttons| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let before = (form.what, form.whole, form.archive, form.picked().len());
            label(ui, "What", |_| {});
            let mut what = form.what;
            let seg = Segmented::caps(&mut what, &WHAT).show(ui);
            tags.tag_value("dialog-what", &seg.row, form.what);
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
                form.checked = None;
            }
            ui.add_space(DIALOG_BODY_GAP);
            label(ui, "File", |_| {});
            let row = file_row(ui, &mut form.file, "dialog-file", form.error.as_deref(), &mut form.error_seen, tags);
            if row.changed {
                form.typed = true;
                form.error = None;
            }
            entered = row.entered;
            choose = row.choose;
            if form.error.is_none() {
                note_line(ui, there.then_some(REPLACES), short, "dialog-file-note", tags);
            }
            // The tool line, and the line under it.
            if let Some((words, danger)) = &says.line {
                ui.add_space(TOOL_GAP);
                let job = if *danger { words.job(t.danger) } else { words.small_job(t.text_muted) };
                let r = ui.add(egui::Label::new(job).wrap());
                tags.tag_value("dialog-tool", &r, says.value.clone());
                if says.state == "refused" {
                    tags.tag_value("dialog-refused", &r, says.value.clone());
                }
                if let Some(second) = &says.second {
                    ui.add(egui::Label::new(crate::theme::Text::Small.rich(second.as_str()).color(t.text_muted)).wrap());
                }
                if form.needs_17 && says.off.is_none() {
                    let r = ui.add(egui::Label::new(crate::theme::Text::Small.rich(NEEDS_17).color(t.text_muted)).wrap());
                    tags.tag_value("dialog-needs-tool17", &r, NEEDS_17);
                }
            }
            buttons[0].enabled = !form.file.trim().is_empty() && (form.whole || form.ticked.contains(&true)) && says.off.is_none();
        })
        .buttons([Button::primary("Export", "dialog-ok"), Button::outline("Cancel", "dialog-cancel")])
        .show(ctx);
    if let Some(r) = &shown.text {
        tags.tag_value_as("dialog-text", r, text.to_string(), true);
    }
    let why_off = if !form.whole && !form.ticked.contains(&true) { Some(TICK_ONE.to_owned()) } else { says.off.clone() };
    for (button, r) in &shown.buttons {
        let r = match (&why_off, button.tag) {
            (Some(why), "dialog-ok") => r.clone().hint_disabled(why.as_str()),
            _ => r.clone(),
        };
        tags.tag_value_as(button.tag, &r, button.label, button.enabled);
    }
    let live = shown.buttons.first().is_some_and(|(b, _)| b.enabled);
    let enter = entered || (ctx.memory(|m| m.focused().is_none()) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter)));
    if choose {
        match picker::open(pickers, form.ask(), ctx) {
            Ok(ticket) => form.ticket = Some(ticket),
            Err(words) => form.error = Some(words),
        }
    }
    let export = |form: &mut DatabaseForm| match form.params() {
        Ok(params) => Act::Export(params),
        Err(why) => {
            form.error = Some(why.to_owned());
            Act::None
        }
    };
    match shown.pressed {
        Some(1) => Act::Cancel,
        Some(0) => export(form),
        _ if enter && live => export(form),
        _ => Act::None,
    }
}

/// The tool for `form`: asking while the dialog's own `database.findTools` runs (`running`; it
/// runs each time the dialog opens, so a tool installed meanwhile is found), else the
/// connection's `ToolState`, else why it could not look (`failed`).
pub(crate) fn tool_of(form: &DatabaseForm, state: &dbee_engine::State, running: bool, failed: Option<&str>) -> Tool {
    if form.kind == Some(DbKind::Sqlite) {
        return Tool::None;
    }
    let id = form.connection.as_u64().map(dbee_engine::ConnectionId);
    match state.tools.iter().find(|(c, _)| Some(*c) == id) {
        _ if running => Tool::Asking,
        Some((_, t)) => Tool::Known(Box::new(t.clone())),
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
        form.file.strip_prefix("/tmp/x/").unwrap_or_default().replace(&format!("-{}", form.stamp), "")
    }

    /// Flows-db §2.3: the file's name follows WHAT, SCOPE and FORMAT, never `.gz`.
    #[test]
    fn the_file_is_named_for_what_is_chosen() {
        let mut form = DatabaseForm::new(&data(), Some(DbKind::Postgres), "Shop live", "", None);
        assert_eq!(name(&form), "shop.dump");
        form.archive = false;
        form.name_file();
        assert_eq!(name(&form), "shop.sql");
        form.what = "structure";
        form.name_file();
        assert_eq!(name(&form), "shop-structure.sql");
        form.what = "both";
        form.whole = false;
        form.ticked = vec![true, false, false];
        form.name_file();
        assert_eq!(name(&form), "public.orders.sql");
        form.ticked = vec![true, true, true];
        form.name_file();
        assert_eq!(name(&form), "shop-3-tables.sql");
        let sqlite =
            DatabaseForm::new(&json!({ "connection": 1, "database": null, "folder": "/tmp/x" }), Some(DbKind::Sqlite), "shop.sqlite", "shop", None);
        assert_eq!(name(&sqlite), "shop.sql", "SQLite: SQL, the file's own stem");
        form.typed = true;
        form.what = "data";
        form.name_file();
        assert_eq!(name(&form), "shop-3-tables.sql", "a typed name stays");
    }

    #[test]
    fn the_params_follow_the_choices() {
        let home = dbee_testkit::temp_home(None, None);
        let mut form = DatabaseForm::new(&data(), Some(DbKind::Postgres), "Shop live", "", None);
        form.file = home.home.join("shop.dump").display().to_string();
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
        form.file = home.home.join("nowhere").join("x.sql").display().to_string();
        assert_eq!(form.params(), Err(NO_FOLDER));
    }
}
