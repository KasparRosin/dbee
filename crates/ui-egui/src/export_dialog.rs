//! The export dialog of one table or a query result: `table.export`'s
//! `export` dialog, opened from File ▸ Export Table…, the table bar's EXPORT and the tree's
//! Export…; and `query.export`'s `queryExport`, from Query ▸ Export Result… and the result bar's
//! EXPORT. A query result's text line says whether all its rows are held, the query runs again
//! to write them (with the list of what the fresh session lacks, `differs`), or only the rows
//! shown are saved and why (`rows: "shown"` is then sent).
//!
//! Title `Export`; a text line saying what is exported (never a control); FORMAT (CSV, JSON, JSON
//! LINES, SQL), the format's options in a row that keeps its height so the buttons never move
//! (CSV: DELIMITER and Header row; JSON and JSON Lines: one grey line; SQL: TABLE NAME); FILE,
//! prefilled with the engine's suggested name in the last export folder (`~` for the home), with
//! CHOOSE beside it; then CANCEL and EXPORT. Changing FORMAT changes the extension unless one of
//! another format was typed.
//!
//! EXPORT writes straight to FILE. Before it runs: an empty FILE keeps it off; a
//! folder that is not there is said under FILE, and the dialog stays. A file already there reads
//! `Replaces the file there.` under FILE, and EXPORT then replaces it (`force`) without asking
//! again. The window only asks the file system whether the folder and the file are there, and in
//! an isolated run only inside the run's folders (outside them the engine's refusal says it); the
//! engine writes the file. An error the command answers at once about the path (outside the
//! folders an isolated run may write, `file`) shows under FILE too; any other closes the dialog
//! into a notice. Enter presses EXPORT (except on a focused CANCEL or CHOOSE), Escape CANCEL.
//!
//! Automation ids: `dialog-text` (value: the line as plain words), `dialog-format` (value: `csv`,
//! `json`, `jsonl`, `sql`) and its segments `dialog-format-<id>`, `dialog-delimiter` (value: `,`,
//! `;` or a tab) and its rows `dialog-delimiter-comma`, `-semicolon`, `-tab`, `dialog-header`,
//! `dialog-format-note` (JSON's grey line), `dialog-sql-table`, `dialog-differs` (value: the items as the engine sent them), `dialog-file` (value: as shown),
//! `dialog-choose`, `dialog-file-error`, `dialog-file-note`, `dialog-ok`, `dialog-cancel`.

use std::path::{Path, PathBuf};

use dbee_engine::{EngineError, Json, Need};
use egui::{Key, Ui};
use serde_json::json;

use crate::automation::Tags;
use crate::components::button::BoxButton;
use crate::components::check_list::{self, CheckList, Item as ListItem};
use crate::components::checkbox::Checkbox;
use crate::components::dialog::{self, Button};
use crate::components::dropdown::Dropdown;
use crate::components::input::{Field, Input, label};
use crate::components::menu::Item;
use crate::components::segmented::Segmented;
use crate::components::tooltip::Hint;
use crate::connections::tilde;
use crate::picker::{self, Answer, Ask, Wanted};
use crate::theme::size::{BUTTON_GAP, CHECK_LIST_ROWS, CHECK_LIST_SHORT_ROWS, CHECKBOX_GAP, DIALOG_BODY_GAP, FIELD_GAP, INPUT_H};
use crate::theme::{self, Text, Words};
use crate::tree::thousands;

/// The formats, as FORMAT offers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Csv,
    Json,
    Jsonl,
    Sql,
}

impl Format {
    const ALL: [Format; 4] = [Format::Csv, Format::Json, Format::Jsonl, Format::Sql];

    /// Its id in the command's params (`format`) and its file extension's.
    fn id(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
            Format::Jsonl => "jsonl",
            Format::Sql => "sql",
        }
    }

    fn from_id(id: &str) -> Option<Format> {
        Format::ALL.into_iter().find(|f| f.id() == id)
    }
}

/// FORMAT's segments.
const FORMATS: [(Format, &str); 4] = [(Format::Csv, "CSV"), (Format::Json, "JSON"), (Format::Jsonl, "JSON Lines"), (Format::Sql, "SQL")];

/// DELIMITER's choices: the character, its words, its row's id.
const DELIMITERS: [(&str, &str, &str); 3] = [(",", "Comma", "comma"), (";", "Semicolon", "semicolon"), ("\t", "Tab", "tab")];

/// The options row's height, kept for every format so the buttons never move.
const OPTIONS_H: f32 = 46.0;
/// DELIMITER's width, TABLE NAME's, and FILE's least (it takes the row less CHOOSE).
const DELIMITER_W: f32 = 140.0;
const SQL_TABLE_W: f32 = 240.0;
pub(crate) const FILE_W: f32 = 324.0;
/// Under this window height the options row takes only what its format needs.
pub(crate) const SHORT_WINDOW: f32 = 480.0;

/// What the dialog says when the folder FILE names is not there.
pub(crate) const NO_FOLDER: &str = "This folder doesn't exist.";
/// What it says under FILE when the file is there.
pub(crate) const REPLACES: &str = "Replaces the file there.";
/// What it says under FOLDER once the engine has said some of the files are there: the next
/// EXPORT replaces them (`force`).
const REPLACES_FILES: &str = "Some of these files are there already: EXPORT replaces them.";
/// Why EXPORT is off with no table ticked.
pub(crate) const TICK_ONE: &str = "Tick at least one table.";
/// Why EXPORT is off with FILE empty.
pub(crate) const NAME_THE_FILE: &str = "Name the file to export to.";
/// Why EXPORT is off with SQL's TABLE NAME empty.
const NAME_THE_TABLE: &str = "Name the table for the INSERTs.";

/// Why EXPORT is off: FILE empty, no table ticked, or SQL's TABLE NAME empty.
fn off_why(form: &ExportForm) -> Option<&'static str> {
    if form.file.text.trim().is_empty() {
        return Some(NAME_THE_FILE);
    }
    match &form.target {
        Target::Tables { ticked, .. } => (!ticked.contains(&true)).then_some(TICK_ONE),
        _ => (form.format == Format::Sql && form.sql_table.trim().is_empty()).then_some(NAME_THE_TABLE),
    }
}

/// SQL's grey line for several tables, in TABLE NAME's place.
const SQL_EACH: &str = "Each file's INSERTs name its own table.";
/// What it says when FILE is not a whole path.
pub(crate) const NOT_WHOLE: &str = "Give the file's whole path, from the top folder.";

/// What the dialog exports: a table (`table.export`'s `export`), a query tab's result
/// (`query.export`'s `queryExport`), or a schema's tables, one file each into a folder
/// (`schema.exportTables`' `exportTables`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// A table: the active tab's rows, filtered and sorted as it shows them (`tab`), else the
    /// whole table.
    Table { schema: String, table: String, tab: bool },
    /// Result `result` of tab `tab`, made by the tab's run `run` (sent, so the engine refuses
    /// the export once the tab shows another run's result there); `shown`: only the rows shown
    /// are written (`rows: "shown"`), because the result is cut and the engine won't run the
    /// statement again.
    Query { tab: u64, result: u64, run: Option<u64>, shown: bool },
    /// The tables of `schema` the engine listed, `ticked` one flag each.
    Tables { schema: String, names: Vec<String>, ticked: Vec<bool> },
}

/// The export dialog's state, from the engine's dialog data: what is exported, how its tab shows
/// it, and what the user chose so far.
#[derive(Debug)]
pub(crate) struct ExportForm {
    connection: Json,
    target: Target,
    /// The text line: what is exported.
    scope: Words,
    /// What a re-run can't copy of the tab's session (`differs`): each item as the engine sent it
    /// and its words, `object` a name.
    differs: Vec<Differ>,
    format: Format,
    delimiter: String,
    header: bool,
    sql_table: String,
    /// FILE (FOLDER for several tables); `typed`: an extension of another format was typed, so
    /// FORMAT no longer changes it.
    file: FileField,
    /// The engine said some of the files in FOLDER are there (`overwriteFiles`): the next EXPORT
    /// replaces them.
    replace: bool,
    /// The keyboard was put on FORMAT, once (see [`first_focus`]).
    focused: bool,
}

/// What the dialog asked for this frame.
pub(crate) enum Act {
    None,
    Cancel,
    /// Run this command (`table.export`, `query.export`) with these params.
    Export(&'static str, Json),
}

impl ExportForm {
    /// The form for the engine's dialog data `data`; `on_tab` when the active tab is a table tab
    /// of this table (the text line then speaks of its filters and staged changes).
    pub(crate) fn new(data: &Json, on_tab: bool) -> ExportForm {
        let text = |key: &str| data[key].as_str().unwrap_or_default().to_owned();
        let (schema, table) = (text("schema"), text("table"));
        let options = Options::from(&data["options"]);
        let name = suggested(data, || format!("{}.{}", qualified(&schema, &table), options.format.id()));
        // `staged` is the tab's count of staged edits, 0 for none.
        let staged = data["staged"].as_u64().unwrap_or(0);
        let scope = scope(&qualified(&schema, &table), on_tab, data["filtered"] == true, data["total"].as_u64(), staged);
        ExportForm::of(data["connection"].clone(), Target::Table { schema, table: table.clone(), tab: on_tab }, scope, options)
            .with(table, start_folder(data).join(name))
    }

    /// The form's common start: the options as the engine kept them, nothing typed yet.
    fn of(connection: Json, target: Target, scope: Words, options: Options) -> ExportForm {
        ExportForm {
            connection,
            target,
            scope,
            differs: Vec::new(),
            format: options.format,
            delimiter: options.delimiter,
            header: options.header,
            sql_table: String::new(),
            file: FileField::default(),
            replace: false,
            focused: false,
        }
    }

    /// TABLE NAME `sql_table` and FILE `file`.
    fn with(mut self, sql_table: String, file: PathBuf) -> ExportForm {
        self.sql_table = sql_table;
        self.file = FileField::new(tilde(&file.display().to_string()));
        self
    }

    /// The form for `query.export`'s dialog data `data` (`queryExport`): the result's name as its
    /// result tab's title reads (`title`), TABLE NAME's start as the engine's `sqlTable`, and the
    /// rows the server sent (`seen`, for a cut result), bound to the tab's run `run` that made it.
    pub(crate) fn query(data: &Json, title: &str, seen: Option<u64>, run: Option<u64>) -> ExportForm {
        let options = Options::from(&data["options"]);
        let sql_table = data["sqlTable"].as_str().unwrap_or_default().to_owned();
        let name = suggested(data, || format!("{sql_table}.{}", options.format.id()));
        let shown = data["shown"].as_u64().unwrap_or(0);
        let complete = data["complete"] != false;
        let rerun = data["rerun"] == true;
        let why = Why {
            code: data["why"]["code"].as_str().unwrap_or_default(),
            message: data["why"]["message"].as_str().unwrap_or_default(),
            object: data["why"]["object"].as_str(),
        };
        let differs = if complete || !rerun {
            Vec::new()
        } else {
            data["differs"].as_array().map(|items| items.iter().map(Differ::of).collect()).unwrap_or_default()
        };
        let target =
            Target::Query { tab: data["tab"].as_u64().unwrap_or(0), result: data["result"].as_u64().unwrap_or(0), run, shown: !complete && !rerun };
        let mut form = ExportForm::of(Json::Null, target, query_scope(title, shown, complete, rerun, seen, why), options)
            .with(sql_table, start_folder(data).join(name));
        form.differs = differs;
        form
    }

    /// The form for `schema.exportTables`' dialog data `data` (`exportTables`): every
    /// table ticked, FOLDER the engine's `suggested` new folder (`<schema>-<stamp>`) in the last
    /// export folder (`folder`). The engine makes the folder on EXPORT, not the window.
    pub(crate) fn tables(data: &Json) -> ExportForm {
        let schema = data["schema"].as_str().unwrap_or_default().to_owned();
        let names: Vec<String> =
            data["tables"].as_array().map(|t| t.iter().filter_map(|t| t["name"].as_str().map(str::to_owned)).collect()).unwrap_or_default();
        let folder = start_folder(data).join(suggested(data, || schema.clone()));
        let scope = Words::from("One file per table from ").name(schema.as_str()).plain(", into a folder.");
        let target = Target::Tables { schema, ticked: vec![true; names.len()], names };
        ExportForm::of(data["connection"].clone(), target, scope, Options::from(&data["options"])).with(String::new(), folder)
    }

    /// Several tables into a folder.
    fn several(&self) -> bool {
        matches!(self.target, Target::Tables { .. })
    }

    /// The form, asking the file system only about paths inside `allowed` (an isolated run's
    /// folders); outside them FILE's checks are left to the engine, which refuses the path.
    pub(crate) fn within(mut self, allowed: Option<Vec<PathBuf>>) -> ExportForm {
        self.file.allowed = allowed;
        self
    }

    /// The name `ui.inspect` reports for the dialog.
    pub(crate) fn name(&self) -> &'static str {
        match self.target {
            Target::Table { .. } => "export",
            Target::Query { .. } => "queryExport",
            Target::Tables { .. } => "exportTables",
        }
    }

    /// The command EXPORT runs.
    fn command(&self) -> &'static str {
        match self.target {
            Target::Table { .. } => "table.export",
            Target::Query { .. } => "query.export",
            Target::Tables { .. } => "schema.exportTables",
        }
    }

    /// FORMAT changed to `format`: the extension follows unless another was typed.
    fn set_format(&mut self, format: Format) {
        if format == self.format {
            return;
        }
        let old = format!(".{}", self.format.id());
        if !self.file.typed
            && let Some(stem) = self.file.text.strip_suffix(&old)
        {
            self.file.text = format!("{stem}.{}", format.id());
        }
        self.format = format;
    }

    /// FILE was typed: an extension of no format, or of another than FORMAT's, is the user's.
    fn typed_file(&mut self) {
        let ext = Path::new(&self.file.text).extension().and_then(|e| e.to_str()).unwrap_or_default().to_owned();
        self.file.typed = ext != self.format.id();
        self.file.error = None;
        self.replace = false;
    }

    /// The params EXPORT runs `table.export` with, or why it cannot run yet (said under FILE).
    fn params(&mut self) -> Result<Json, &'static str> {
        let path = self.file.whole()?;
        let several = self.several();
        let force = if several { self.replace } else { self.file.there() };
        let mut params = json!({ "format": self.format.id(), "force": force });
        params[if several { "folder" } else { "path" }] = json!(path);
        match &self.target {
            // Neither names the active table tab, so its filters and sort apply.
            Target::Table { tab: true, .. } => {}
            Target::Table { schema, table, tab: false } => {
                params["schema"] = json!(schema);
                params["table"] = json!(table);
            }
            Target::Query { tab, result, run, shown } => {
                params["tab"] = json!(tab);
                params["result"] = json!(result);
                if let Some(run) = run {
                    params["run"] = json!(run);
                }
                if *shown {
                    params["rows"] = json!("shown");
                }
            }
            Target::Tables { schema, names, ticked } => {
                params["schema"] = json!(schema);
                let picked: Vec<&String> = names.iter().zip(ticked).filter(|(_, t)| **t).map(|(n, _)| n).collect();
                params["tables"] = json!(picked);
            }
        }
        if !self.connection.is_null() {
            params["connection"] = self.connection.clone();
        }
        match self.format {
            Format::Csv => {
                params["delimiter"] = json!(self.delimiter);
                params["header"] = json!(self.header);
            }
            Format::Sql if !several => params["sqlTable"] = json!(self.sql_table.trim()),
            Format::Sql | Format::Json | Format::Jsonl => {}
        }
        Ok(params)
    }

    /// EXPORT was refused at once with `e`: an error about the file shows under FILE and the
    /// dialog stays (`true`); a file found there meanwhile shows its note. Any other is not the
    /// dialog's (`false`).
    pub(crate) fn refused(&mut self, e: &EngineError) -> bool {
        match e {
            EngineError::Needs { need: Need::Confirm { what }, .. } if what == "overwriteFiles" => {
                self.replace = true;
                true
            }
            _ => self.file.refused(e),
        }
    }

    /// What CHOOSE's picker asks for: FILE's folder and name, this format's files first; for
    /// several tables a folder, starting in FOLDER's parent.
    fn ask(&self) -> Ask {
        let path = self.file.path();
        if self.several() {
            return Ask { title: "Export into", wanted: Wanted::Folder, dir: path.parent().map(Path::to_path_buf), filters: Vec::new() };
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let filter: &'static [&'static str] = match self.format {
            Format::Csv => &["csv"],
            Format::Json => &["json"],
            Format::Jsonl => &["jsonl"],
            Format::Sql => &["sql"],
        };
        let words = FORMATS.iter().find(|(f, _)| *f == self.format).map_or("", |(_, w)| w);
        Ask {
            title: "Export to",
            wanted: Wanted::Save { name },
            dir: path.parent().map(Path::to_path_buf),
            filters: vec![(words.to_owned(), filter)],
        }
    }
}

/// `schema.table`, SQLite's `main.` left out.
pub(crate) fn qualified(schema: &str, table: &str) -> String {
    if schema.is_empty() || schema == "main" { table.to_owned() } else { format!("{schema}.{table}") }
}

/// The folder FILE starts in without a last export folder: Downloads, else the home.
pub(crate) fn default_folder() -> Option<PathBuf> {
    let home = dbee_config::home_dir()?;
    let downloads = home.join("Downloads");
    Some(if downloads.is_dir() { downloads } else { home })
}

/// `text` as a path, a leading `~` being the home.
pub(crate) fn untilde(text: &str) -> PathBuf {
    match (text.strip_prefix('~'), dbee_config::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with(['/', '\\']) => home.join(rest.trim_start_matches(['/', '\\'])),
        _ => PathBuf::from(text),
    }
}

/// The text line: `All 48,210 rows of `shop.orders`.`, `48,210 rows of … matching the
/// filters.`, `Every row of … matching the filters.` with no exact count, `All rows of ….` from
/// the tree; a table tab's `staged` changes are not in it (`The 3 staged changes aren't in it.`).
fn scope(name: &str, on_tab: bool, filtered: bool, total: Option<u64>, staged: u64) -> Words {
    let words = match (on_tab, filtered, total) {
        (true, true, Some(n)) => Words::from(format!("{} rows of ", thousands(n))).name(name).plain(" matching the filters."),
        (true, true, None) => Words::from("Every row of ").name(name).plain(" matching the filters."),
        (true, false, Some(n)) => Words::from(format!("All {} rows of ", thousands(n))).name(name).plain("."),
        _ => Words::from("All rows of ").name(name).plain("."),
    };
    match staged {
        _ if !on_tab => words,
        0 => words,
        1 => words.plain(" The 1 staged change isn't in it."),
        n => words.plain(format!(" The {} staged changes aren't in it.", thousands(n))),
    }
}

/// `n rows` / `1 row`.
fn rows(n: u64) -> String {
    if n == 1 { "1 row".to_owned() } else { format!("{} rows", thousands(n)) }
}

/// The engine's `why` of a query result that won't run again: its code, its whole sentence and
/// the object it names (`@since` for `userVariableUnreadable`).
#[derive(Clone, Copy, Debug, Default)]
struct Why<'a> {
    code: &'a str,
    message: &'a str,
    object: Option<&'a str>,
}

/// One `differs` item: as the engine sent it (what `dialog-differs` reports), and its message as
/// words with its `object` drawn as a name.
#[derive(Clone, Debug, PartialEq)]
struct Differ {
    item: Json,
    words: Words,
}

impl Differ {
    fn of(item: &Json) -> Differ {
        Differ { words: crate::app::warning_words(item["object"].as_str(), item["message"].as_str().unwrap_or_default()), item: item.clone() }
    }
}

/// A query result's text line: all of it held (`The 13 rows of `select … orders`.`);
/// cut and run again (`All 250,000 rows of …. The query runs again to write them.`); cut and not
/// run again, why in the window's words for the codes it knows, then `only the 10,000 rows shown
/// are saved.`; for any other code the engine's whole sentence as given, its `object` a name.
fn query_scope(title: &str, shown: u64, complete: bool, rerun: bool, seen: Option<u64>, why: Why<'_>) -> Words {
    if complete {
        let the = if shown == 1 { "The 1 row of ".to_owned() } else { format!("The {} of ", rows(shown)) };
        return Words::from(the).name(title).plain(".");
    }
    if rerun {
        let all = match seen {
            Some(n) => format!("All {} of ", rows(n)),
            None => "All rows of ".to_owned(),
        };
        return Words::from(all).name(title).plain(". The query runs again to write them.");
    }
    let saved = format!("only the {} shown {} saved.", rows(shown), if shown == 1 { "is" } else { "are" });
    let words = match (why.code, why.object) {
        ("changesData", _) => Words::from("This statement may change data, so it won't run again: "),
        ("locksRows", _) => Words::from("This statement locks rows, so it won't run again: "),
        ("databaseUnknown", _) => Words::from("dbee can't tell which database this ran in, so it won't run again: "),
        ("settingsUnreadable", _) => Words::from("dbee can't read this tab's settings now, so the query won't run again: "),
        ("sessionChanged", _) => Words::from("A statement run since this result was made may have changed what it reads, so it won't run again: "),
        ("changesSession", _) => Words::from("This statement sets a user variable, so it won't run again: "),
        ("userVariableUnreadable", Some(name)) if !name.is_empty() => {
            Words::from("dbee can't copy ").name(name).plain(" from this tab, so the query won't run again: ")
        }
        _ if why.message.trim().is_empty() => Words::from("The query won't run again: "),
        // The engine's sentence is whole: shown as given.
        _ => return crate::app::warning_words(why.object, why.message.trim()),
    };
    words.plain(saved)
}

/// The heading of the `differs` list.
const DIFFERS: &str = "Runs again in a fresh session, without:";

/// Draws the dialog for `form` and acts on it; `pickers` is the window's picker.
pub(crate) fn draw(ctx: &egui::Context, form: &mut ExportForm, pickers: &mut picker::Pickers, tags: &mut Tags) -> Act {
    if form.file.picked(pickers) {
        form.typed_file();
    }
    let short = ctx.content_rect().height() < SHORT_WINDOW;
    let there = form.file.there();
    let mut choose = false;
    let mut entered = false;
    let mut off = None;
    let id = egui::Id::new("dbee-dialog").with(form.name());
    let text = form.scope.clone();
    let shown = dialog::Dialog::new(id, "Export")
        .text(text.clone())
        .body(|ui, buttons| {
            ui.spacing_mut().item_spacing.y = 0.0;
            // In a short window FILE (FOLDER) comes first, under the text line: a cut result's
            // text takes two lines there, and several tables' list, and either would push it
            // under the body's edge.
            if short {
                let row = file_part(ui, form, short, there, tags);
                (entered, choose) = (row.entered, row.choose);
                ui.add_space(DIALOG_BODY_GAP);
                // What a re-run leaves out is said before FORMAT, whose options would push it
                // under the body's edge.
                if !form.differs.is_empty() {
                    differs_line(ui, &form.differs, tags);
                    ui.add_space(DIALOG_BODY_GAP);
                }
                format_part(ui, form, short, tags);
                tables_part(ui, form, short, tags);
            } else {
                differs(ui, &form.differs, tags);
                format_part(ui, form, short, tags);
                ui.add_space(DIALOG_BODY_GAP);
                if tables_part(ui, form, short, tags) {
                    ui.add_space(DIALOG_BODY_GAP);
                }
                let row = file_part(ui, form, short, there, tags);
                (entered, choose) = (row.entered, row.choose);
            }
            // Why EXPORT is off, on the screen under the fields.
            off = off_why(form);
            if let Some(why) = off {
                ui.add_space(DIALOG_BODY_GAP);
                let r = ui.label(Text::Small.rich(why).color(theme::tokens(ui.ctx()).text_muted));
                tags.tag_value("dialog-off", &r, why);
            }
            buttons[0].enabled = off.is_none();
        })
        .buttons([Button::primary("Export", "dialog-ok"), Button::outline("Cancel", "dialog-cancel")])
        .enter_presses_main()
        .show(ctx);
    crate::dialogs::tagged_off(tags, &shown, &text, off);
    let live = shown.buttons.first().is_some_and(|(b, _)| b.enabled);
    let enter = entered || shown.entered;
    if choose {
        let ask = form.ask();
        form.file.choose(pickers, ask, ctx);
    }
    match shown.pressed {
        Some(1) => Act::Cancel,
        Some(0) => export(form),
        _ if enter && live => export(form),
        _ => Act::None,
    }
}

/// Several tables' TABLES list; `false` (nothing drawn) for one file.
fn tables_part(ui: &mut Ui, form: &mut ExportForm, short: bool, tags: &mut Tags) -> bool {
    let Target::Tables { names, ticked, .. } = &mut form.target else { return false };
    if short {
        ui.add_space(DIALOG_BODY_GAP);
    }
    let items: Vec<ListItem<'_>> = names.iter().map(|n| ListItem { schema: None, name: n }).collect();
    let rows = if short { CHECK_LIST_SHORT_ROWS } else { CHECK_LIST_ROWS };
    let list = CheckList::new("export-tables", "Tables", &items, ticked).rows(rows).show(ui);
    check_list::tag(tags, "dialog-tables", &items, ticked, &list);
    true
}

/// FORMAT and the format's options.
fn format_part(ui: &mut Ui, form: &mut ExportForm, short: bool, tags: &mut Tags) {
    label(ui, "Format", |_| {});
    let mut format = form.format;
    let seg = Segmented::caps(&mut format, &FORMATS).show(ui);
    tags.tag_value("dialog-format", &seg.row, form.format.id());
    // The keyboard starts on the chosen format.
    if first_focus(ui, &mut form.focused)
        && let Some(r) = FORMATS.iter().position(|(f, _)| *f == form.format).and_then(|i| seg.segments.get(i))
    {
        r.request_focus();
    }
    for ((f, _), r) in FORMATS.iter().zip(&seg.segments) {
        tags.tag(&format!("dialog-format-{}", f.id()), r);
    }
    form.set_format(format);
    ui.add_space(DIALOG_BODY_GAP);
    options(ui, form, short, tags);
}

/// Whether a dialog puts the keyboard on its first field now: once, in its first frame with no
/// pointer button pressed, down or released. A click in the frame a focus is asked for takes the
/// focus away again (egui drops the focus on a press elsewhere), so a dialog a click opened waits
/// for the click to end; asked only once, a Tab pressed right after the dialog opened is kept.
pub(crate) fn first_focus(ui: &Ui, focused: &mut bool) -> bool {
    if *focused || ui.input(|i| i.pointer.any_down() || i.pointer.any_pressed() || i.pointer.any_released()) {
        return false;
    }
    *focused = true;
    true
}

/// FILE (FOLDER) with its label, its row and the grey line under it.
fn file_part(ui: &mut Ui, form: &mut ExportForm, short: bool, there: bool, tags: &mut Tags) -> FileRow {
    let several = form.several();
    let (what, field_id) = if several { ("Folder", "dialog-folder") } else { ("File", "dialog-file") };
    label(ui, what, |_| {});
    let row = form.file.row(ui, field_id, tags);
    if row.changed {
        form.typed_file();
    }
    if form.file.error.is_none() {
        let note = if several { form.replace.then_some(REPLACES_FILES) } else { there.then_some(REPLACES) };
        note_line(ui, note, short, &format!("{field_id}-note"), tags);
    }
    row
}

/// The `differs` list folded into one line, for a short window: its heading and first item, `and
/// 2 more`, cut with `…`; the whole list on hover. Nothing without items.
fn differs_line(ui: &mut Ui, items: &[Differ], tags: &mut Tags) {
    let Some(first) = items.first() else { return };
    let t = theme::tokens(ui.ctx());
    let more = match items.len() {
        1 => String::new(),
        n => format!(" and {} more", n - 1),
    };
    let line = Words::from(format!("{} ", DIFFERS.trim_end_matches(':')));
    let line = line.and(&first.words).plain(format!("{more}."));
    let whole: Vec<String> = std::iter::once(DIFFERS.to_owned()).chain(items.iter().map(|d| format!("·  {}", d.words))).collect();
    let r = ui.add(egui::Label::new(line.small_job(t.text_muted)).truncate()).hint(whole.join("\n"));
    tags.tag_value("dialog-differs", &r, differs_value(items));
}

/// What `dialog-differs` reports: the items as the engine sent them.
fn differs_value(items: &[Differ]) -> Json {
    Json::Array(items.iter().map(|d| d.item.clone()).collect())
}

/// The FILE field of a dialog that names a file (or a folder) on this machine: the text as shown
/// and typed (`~` for the home), the error said under it, whether a file is there, and CHOOSE's
/// picker while it is open. It asks the file system only about paths inside `allowed` (an
/// isolated run's folders); outside them the engine's refusal says what is wrong.
#[derive(Debug, Default)]
pub(crate) struct FileField {
    pub(crate) text: String,
    /// The user typed or picked the name, so the dialog no longer names the file itself (what
    /// counts is the form's: an export of one file counts only an extension of another format).
    pub(crate) typed: bool,
    pub(crate) error: Option<String>,
    /// The error last scrolled into view: a new one is, once (the body may scroll).
    error_seen: Option<String>,
    /// FILE as last looked at, and whether a file is there.
    checked: Option<(String, bool)>,
    /// The ticket of CHOOSE's picker while it is open.
    ticket: Option<u64>,
    /// The only folders an isolated run may write in (`Session::allowed_dirs`). `None`: no limit.
    allowed: Option<Vec<PathBuf>>,
}

impl FileField {
    pub(crate) fn new(text: String) -> FileField {
        FileField { text, ..FileField::default() }
    }

    /// The field, asking the file system only about paths inside `allowed`.
    pub(crate) fn within(mut self, allowed: Option<Vec<PathBuf>>) -> FileField {
        self.allowed = allowed;
        self
    }

    /// FILE as a path: `~` the home.
    pub(crate) fn path(&self) -> PathBuf {
        untilde(self.text.trim())
    }

    /// Whether the dialog may ask the file system about `path`: always without a limit, else only
    /// inside one of the allowed folders (a path with `..` never counts as inside).
    pub(crate) fn may_look(&self, path: &Path) -> bool {
        match &self.allowed {
            None => true,
            Some(dirs) => !path.components().any(|c| matches!(c, std::path::Component::ParentDir)) && dirs.iter().any(|d| path.starts_with(d)),
        }
    }

    /// Whether a file is at FILE now (asked once per text typed).
    pub(crate) fn there(&mut self) -> bool {
        let text = self.text.trim().to_owned();
        match &self.checked {
            Some((t, there)) if *t == text => *there,
            _ => {
                let path = self.path();
                let there = !text.is_empty() && self.may_look(&path) && path.is_file();
                self.checked = Some((text, there));
                there
            }
        }
    }

    /// FILE changed under the dialog (it named the file anew): ask the file system again.
    pub(crate) fn forget(&mut self) {
        self.checked = None;
    }

    /// FILE as a whole path whose folder is there (looked at only where the dialog may look),
    /// or why not.
    pub(crate) fn whole(&self) -> Result<PathBuf, &'static str> {
        let path = self.path();
        if !path.is_absolute() {
            return Err(NOT_WHOLE);
        }
        if self.may_look(&path) && !path.parent().is_some_and(Path::is_dir) {
            return Err(NO_FOLDER);
        }
        Ok(path)
    }

    /// Says `why` under FILE, scrolled into view even when the words are the same as before (the
    /// user may have scrolled away since).
    pub(crate) fn say(&mut self, why: String) {
        self.error = Some(why);
        self.error_seen = None;
    }

    /// The command was refused at once with `e`: a file found there meanwhile (`overwriteFile`)
    /// shows its note; an error about the path (`config`, `file`, bad params) shows under FILE.
    /// `false`: not FILE's.
    pub(crate) fn refused(&mut self, e: &EngineError) -> bool {
        match e {
            EngineError::Needs { need: Need::Confirm { what }, .. } if what == "overwriteFile" => {
                self.checked = Some((self.text.trim().to_owned(), true));
                true
            }
            EngineError::Db { code: "config" | "file", .. } | EngineError::BadParams { .. } => {
                self.say(crate::app::notice_text(e));
                true
            }
            _ => false,
        }
    }

    /// CHOOSE's answer, in the frame it came: `true` when a path was picked (now in FILE).
    pub(crate) fn picked(&mut self, pickers: &mut picker::Pickers) -> bool {
        let Some(answer) = self.ticket.and_then(|t| pickers.take(t)) else { return false };
        self.ticket = None;
        match &answer {
            Answer::Picked(path) => {
                self.text = tilde(&path.display().to_string());
                self.error = None;
                true
            }
            other => {
                self.error = picker::said(other).map(str::to_owned);
                false
            }
        }
    }

    /// CHOOSE was clicked: open the picker on `ask`, or say why it did not open.
    pub(crate) fn choose(&mut self, pickers: &mut picker::Pickers, ask: Ask, ctx: &egui::Context) {
        match picker::open(pickers, ask, ctx) {
            Ok(ticket) => self.ticket = Some(ticket),
            Err(words) => self.error = Some(words),
        }
    }

    /// FILE's row, tagged `field_id` ([`file_row`]).
    pub(crate) fn row(&mut self, ui: &mut Ui, field_id: &str, tags: &mut Tags) -> FileRow {
        file_row(ui, &mut self.text, field_id, self.error.as_deref(), &mut self.error_seen, tags)
    }
}

/// The options every export dialog's data carries (`options`): FORMAT's id, the delimiter and
/// the header row, each as the engine last kept them, else the defaults.
struct Options {
    format: Format,
    delimiter: String,
    header: bool,
}

impl Options {
    fn from(options: &Json) -> Options {
        Options {
            format: options["format"].as_str().and_then(Format::from_id).unwrap_or(Format::Csv),
            delimiter: options["delimiter"].as_str().filter(|d| DELIMITERS.iter().any(|(c, ..)| c == d)).unwrap_or(",").to_owned(),
            header: options["header"].as_bool().unwrap_or(true),
        }
    }
}

/// The engine's suggested name in `data` (`suggested`) when it is a bare name, else `fallback`.
fn suggested(data: &Json, fallback: impl FnOnce() -> String) -> String {
    data["suggested"].as_str().filter(|s| !s.is_empty() && !s.contains(['/', '\\'])).map_or_else(fallback, str::to_owned)
}

/// The folder FILE starts in: the engine's `folder` (the last export folder), else the default.
fn start_folder(data: &Json) -> PathBuf {
    data["folder"].as_str().map(PathBuf::from).or_else(default_folder).unwrap_or_default()
}

/// What FILE's row saw this frame.
pub(crate) struct FileRow {
    pub changed: bool,
    /// Enter in the field.
    pub entered: bool,
    /// CHOOSE was clicked.
    pub choose: bool,
}

/// FILE's row (FOLDER's too), tagged `field_id`: the field, as wide as the row less CHOOSE, its
/// `error` under it (`<field_id>-error`), scrolled into view when it is new (`error_seen` the one
/// last scrolled to) and the field when the keyboard reaches it; then CHOOSE (`dialog-choose`).
pub(crate) fn file_row(
    ui: &mut Ui,
    file: &mut String,
    field_id: &str,
    error: Option<&str>,
    error_seen: &mut Option<String>,
    tags: &mut Tags,
) -> FileRow {
    let mut row = FileRow { changed: false, entered: false, choose: false };
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = BUTTON_GAP;
        // FILE takes the row less CHOOSE, so CHOOSE ends where EXPORT does.
        let choose_w = BoxButton::outline("Choose").width(ui);
        let width = (ui.available_width() - BUTTON_GAP - choose_w).clamp(0.0, FILE_W.max(ui.available_width()));
        let input = Input::data(file).id(egui::Id::new(field_id)).desired_width(width).error(error.is_some());
        let field = Field::unlabelled(input).error(error).show(ui);
        row.changed = field.input.changed();
        // Tab into a body that scrolls brings the field into view.
        if field.input.gained_focus() {
            field.input.scroll_to_me(None);
        }
        row.entered = field.input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let whole = file.clone();
        let r = field.input.hint(whole.as_str());
        tags.tag_value(field_id, &r, whole.as_str());
        if let (Some(e), Some(line)) = (error, &field.error) {
            tags.tag_value(&format!("{field_id}-error"), line, e);
            if error_seen.as_deref() != Some(e) {
                ui.scroll_to_rect(line.rect, None);
            }
        }
        *error_seen = error.map(str::to_owned);
        let r = ui.add(BoxButton::outline("Choose"));
        tags.tag("dialog-choose", &r);
        row.choose = r.clicked();
    });
    row
}

/// The `differs` list: its heading and one line per item, each its `message`, in
/// `small` text-muted, then the body's gap; nothing without items.
fn differs(ui: &mut Ui, items: &[Differ], tags: &mut Tags) {
    if items.is_empty() {
        return;
    }
    let t = theme::tokens(ui.ctx());
    let r = ui
        .vertical(|ui| {
            ui.add(egui::Label::new(Text::Small.rich(DIFFERS).color(t.text_muted)));
            for d in items {
                let line = Words::from("·  ").and(&d.words);
                ui.add(egui::Label::new(line.small_job(t.text_muted)).wrap());
            }
        })
        .response;
    tags.tag_value("dialog-differs", &r, differs_value(items));
    ui.add_space(DIALOG_BODY_GAP);
}

/// EXPORT pressed: the params, or the reason under FILE, scrolled into view each time, the same
/// words too (the user may have scrolled away).
fn export(form: &mut ExportForm) -> Act {
    match form.params() {
        Ok(params) => Act::Export(form.command(), params),
        Err(why) => {
            form.file.say(why.to_owned());
            Act::None
        }
    }
}

/// The options row of `form`'s format: as tall as [`OPTIONS_H`] whatever it holds, or in a short
/// window only as tall as it needs.
fn options(ui: &mut Ui, form: &mut ExportForm, short: bool, tags: &mut Tags) {
    let top = ui.cursor().top();
    match form.format {
        Format::Csv => {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.vertical(|ui| {
                    ui.set_width(DELIMITER_W);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    label(ui, "Delimiter", |_| {});
                    let words = DELIMITERS.iter().find(|(c, ..)| *c == form.delimiter).map_or("Comma", |(_, w, _)| w);
                    let mut chosen = None;
                    let combo = Dropdown::new("dbee-export-delimiter", words).width(DELIMITER_W).show(ui, |ui| {
                        for (c, w, id) in DELIMITERS {
                            let r = ui.add(Item::new(w).choice(Some(c == form.delimiter)));
                            tags.tag_value_as(&format!("dialog-delimiter-{id}"), &r, w, true);
                            if r.clicked() {
                                chosen = Some(c);
                                ui.close();
                            }
                        }
                    });
                    tags.tag_value("dialog-delimiter", &combo.response, form.delimiter.as_str());
                    if let Some(c) = chosen {
                        form.delimiter = c.to_owned();
                    }
                });
                // The checkbox on the dropdown's centre line, 16 after it.
                ui.add_space(2.0 * CHECKBOX_GAP);
                ui.vertical(|ui| {
                    ui.add_space(Text::Label.line() + FIELD_GAP + (INPUT_H - Text::Body.line()) / 2.0);
                    let r = ui.add(Checkbox::new(&mut form.header, "Header row"));
                    tags.tag_value("dialog-header", &r, form.header);
                });
            });
        }
        Format::Json | Format::Jsonl => {
            let words = if form.format == Format::Json { "One array of objects." } else { "One object per line." };
            let t = theme::tokens(ui.ctx());
            let r = ui.add(egui::Label::new(Text::Small.rich(words).color(t.text_muted)));
            tags.tag_value("dialog-format-note", &r, words);
        }
        Format::Sql if form.several() => {
            let t = theme::tokens(ui.ctx());
            let r = ui.add(egui::Label::new(Text::Small.rich(SQL_EACH).color(t.text_muted)));
            tags.tag_value("dialog-format-note", &r, SQL_EACH);
        }
        Format::Sql => {
            let input = Input::data(&mut form.sql_table).id(egui::Id::new("dialog-sql-table")).desired_width(SQL_TABLE_W);
            let field = Field::new("Table name", input).show(ui);
            let empty = form.sql_table.trim().is_empty();
            let r = if empty { field.input.hint(NAME_THE_TABLE) } else { field.input };
            tags.tag_value("dialog-sql-table", &r, form.sql_table.as_str());
        }
    }
    if !short {
        let used = ui.cursor().top() - top;
        ui.add_space((OPTIONS_H - used).max(0.0));
    }
}

/// The grey line under FILE (`Replaces the file there.`) or FOLDER, tagged `tag`, or its room
/// kept; in a short window no room is kept, so the body need not scroll for a line
/// that isn't there.
pub(crate) fn note_line(ui: &mut Ui, note: Option<&str>, short: bool, tag: &str, tags: &mut Tags) {
    match note {
        Some(words) => {
            ui.add_space(FIELD_GAP);
            let t = theme::tokens(ui.ctx());
            let r = ui.add(egui::Label::new(Text::Small.rich(words).color(t.text_muted)));
            tags.tag_value(tag, &r, words);
        }
        None if short => {}
        None => ui.add_space(FIELD_GAP + Text::Small.line()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> Json {
        json!({
            "connection": 1, "schema": "shop", "table": "orders", "filtered": false, "total": null, "staged": 0,
            "suggested": "shop.orders-2026-12-05-1432.csv", "folder": "/tmp/x", "options": { "format": "csv", "header": true, "delimiter": "," },
        })
    }

    #[test]
    fn the_text_line_says_what_is_exported() {
        let say = |on_tab, filtered, total, staged: u64| scope("shop.orders", on_tab, filtered, total, staged).to_string();
        assert_eq!(say(true, true, Some(48_210), 0), "48,210 rows of shop.orders matching the filters.");
        assert_eq!(say(true, false, Some(48_210), 0), "All 48,210 rows of shop.orders.");
        assert_eq!(say(true, true, None, 0), "Every row of shop.orders matching the filters.");
        assert_eq!(say(true, false, None, 3), "All rows of shop.orders. The 3 staged changes aren't in it.");
        assert_eq!(say(true, false, None, 1), "All rows of shop.orders. The 1 staged change isn't in it.");
        assert_eq!(say(true, false, None, 1_204), "All rows of shop.orders. The 1,204 staged changes aren't in it.");
        assert_eq!(say(false, true, Some(3), 3), "All rows of shop.orders.", "from the tree: the whole table");
        assert_eq!(qualified("main", "orders"), "orders", "SQLite's main. left out");
    }

    #[test]
    fn a_query_results_text_line_says_what_is_written() {
        let say = |shown, complete, rerun, seen, why| query_scope("select … orders", shown, complete, rerun, seen, why).to_string();
        let none = Why::default();
        let why = |code, message| Why { code, message, object: None };
        assert_eq!(say(13, true, false, None, none), "The 13 rows of select … orders.");
        assert_eq!(say(1, true, false, None, none), "The 1 row of select … orders.");
        assert_eq!(say(10_000, false, true, Some(250_000), none), "All 250,000 rows of select … orders. The query runs again to write them.");
        assert_eq!(say(10_000, false, true, None, none), "All rows of select … orders. The query runs again to write them.");
        assert_eq!(
            say(10_000, false, false, None, why("locksRows", "x")),
            "This statement locks rows, so it won't run again: only the 10,000 rows shown are saved."
        );
        assert_eq!(
            say(1, false, false, None, why("newCode", "dbee can't run this again: only the 1 row shown is saved.")),
            "dbee can't run this again: only the 1 row shown is saved.",
            "a code this window doesn't know: the engine's whole sentence as given"
        );
        assert_eq!(say(2, false, false, None, none), "The query won't run again: only the 2 rows shown are saved.");
        for (code, said) in [
            ("changesData", "This statement may change data, so it won't run again: only the 3 rows shown are saved."),
            ("databaseUnknown", "dbee can't tell which database this ran in, so it won't run again: only the 3 rows shown are saved."),
            ("settingsUnreadable", "dbee can't read this tab's settings now, so the query won't run again: only the 3 rows shown are saved."),
        ] {
            assert_eq!(say(3, false, false, None, why(code, "The engine's own whole sentence.")), said, "{code} in the window's words");
        }
        assert_eq!(
            say(10_000, false, false, None, why("sessionChanged", "x")),
            "A statement run since this result was made may have changed what it reads, so it won't run again: only the 10,000 rows shown are saved."
        );
        assert_eq!(
            say(1, false, false, None, why("changesSession", "x")),
            "This statement sets a user variable, so it won't run again: only the 1 row shown is saved."
        );
    }

    /// `userVariableUnreadable` as the engine sends it: a whole sentence and `object`. The
    /// window words it from `object`, drawn as a name, and says the rest once.
    #[test]
    fn an_unreadable_user_variable_is_named_once() {
        let real = Why {
            code: "userVariableUnreadable",
            message: "dbee can't copy `@since` from this tab, so the query won't run again: only the 10,000 rows shown are saved.",
            object: Some("@since"),
        };
        let words = query_scope("select … orders", 10_000, false, false, None, real);
        let wanted = Words::from("dbee can't copy ")
            .name("@since")
            .plain(" from this tab, so the query won't run again: only the 10,000 rows shown are saved.");
        assert_eq!(words, wanted, "{words}");
        // Without its object: the engine's sentence as given, its backticked name still a name.
        assert_eq!(query_scope("q", 10_000, false, false, None, Why { object: None, ..real }), wanted, "said once");
    }

    /// `differs` items as the engine sends them: `temporaryTable` names its table in `object`, drawn as
    /// a name; `dialog-differs` reports the items as given.
    #[test]
    fn a_differs_items_object_is_a_name() {
        let item = json!({ "code": "temporaryTable", "message": "the temporary table `tmp_orders`", "object": "tmp_orders" });
        let d = Differ::of(&item);
        assert_eq!(d.words, Words::from("the temporary table ").name("tmp_orders"));
        assert_eq!(differs_value(&[d]), json!([item]));
        let plain = Differ::of(&json!({ "code": "openTransaction", "message": "the changes not yet committed in this tab" }));
        assert_eq!(plain.words, Words::from("the changes not yet committed in this tab"));
    }

    #[test]
    fn a_query_export_sends_rows_shown_only_when_it_wont_run_again() {
        let home = dbee_testkit::temp_home(None, None);
        let data = |complete: bool, rerun: bool| {
            json!({ "tab": 7, "result": 1, "statement": "select 1", "shown": 3, "complete": complete, "rerun": rerun,
                    "why": { "code": "locksRows", "message": "x" }, "differs": [{ "code": "transactionOpen", "message": "m" }],
                    "suggested": null, "options": { "format": "json" } })
        };
        for (complete, rerun, rows, differs) in [(true, false, None, 0), (false, true, None, 1), (false, false, Some("shown"), 0)] {
            let mut form = ExportForm::query(&data(complete, rerun), "select 1", Some(9), Some(4));
            assert_eq!((form.name(), form.command()), ("queryExport", "query.export"));
            assert_eq!(form.differs.len(), differs, "differs only for a re-run");
            form.file.text = home.home.join("q.json").display().to_string();
            let p = form.params().unwrap();
            assert_eq!((p["tab"].clone(), p["result"].clone(), p["format"].clone()), (json!(7), json!(1), json!("json")));
            assert_eq!(p.get("rows").and_then(Json::as_str), rows, "complete {complete}, rerun {rerun}");
            assert!(p.get("schema").is_none());
            assert_eq!(p["run"], json!(4), "bound to the run the dialog was opened on");
        }
    }

    #[test]
    fn the_extension_follows_format_unless_typed() {
        let mut form = ExportForm::new(&data(), true);
        assert_eq!(form.file.text, "/tmp/x/shop.orders-2026-12-05-1432.csv");
        form.set_format(Format::Jsonl);
        assert_eq!(form.file.text, "/tmp/x/shop.orders-2026-12-05-1432.jsonl");
        form.file.text = "/tmp/x/mine.txt".into();
        form.typed_file();
        form.set_format(Format::Sql);
        assert_eq!(form.file.text, "/tmp/x/mine.txt", "a typed extension stays");
    }

    /// An isolated run may write only in its folders: the dialog asks the file system nothing
    /// about a path outside them (no note, no folder error), and leaves the answer to the engine.
    #[test]
    fn an_isolated_runs_dialog_checks_no_path_outside_its_folders() {
        let home = dbee_testkit::temp_home(None, None);
        let outside = dbee_testkit::temp_home(None, None);
        let there = outside.home.join("there.csv");
        std::fs::write(&there, "x").unwrap();
        let mut form = ExportForm::new(&data(), true).within(Some(vec![home.home.clone()]));
        form.file.text = there.display().to_string();
        assert!(!form.file.there(), "a file outside the run's folders is not looked at");
        assert_eq!(form.params().map(|p| p["force"].clone()), Ok(json!(false)));
        form.file.text = outside.home.join("nowhere").join("o.csv").display().to_string();
        assert!(form.params().is_ok(), "no folder check outside: the engine refuses the path");
        // Inside, both checks as before.
        let inside = home.home.join("in.csv");
        std::fs::write(&inside, "x").unwrap();
        form.file.text = inside.display().to_string();
        assert!(form.file.there());
        form.file.text = home.home.join("nowhere").join("o.csv").display().to_string();
        assert_eq!(form.params(), Err(NO_FOLDER));
        // No limit: every path is checked.
        let mut free = ExportForm::new(&data(), true).within(None);
        free.file.text = there.display().to_string();
        assert!(free.file.there());
    }

    /// Several tables: the ticked names into FOLDER, the engine's suggested new folder in the last
    /// export folder; no TABLE NAME; `force` only once the engine said files are there. The window
    /// makes no folder: the engine does, so a refused or cancelled export leaves none behind.
    #[test]
    fn several_tables_send_the_ticked_names_into_the_engines_folder() {
        let home = dbee_testkit::temp_home(None, None);
        let data = json!({ "connection": 1, "schema": "shop", "tables": [{ "name": "orders", "kind": "table" }, { "name": "customers" }],
                           "folder": "/tmp/x", "suggested": "shop-2026-12-05-1432", "options": { "format": "sql" } });
        let mut form = ExportForm::tables(&data);
        assert_eq!((form.name(), form.command()), ("exportTables", "schema.exportTables"));
        assert_eq!(form.scope.to_string(), "One file per table from shop, into a folder.");
        assert_eq!(form.file.text, "/tmp/x/shop-2026-12-05-1432", "the engine's name, not one of the window's own");
        let folder = home.home.join("out");
        form.file.text = folder.display().to_string();
        if let Target::Tables { ticked, .. } = &mut form.target {
            ticked[1] = false;
        }
        let p = form.params().unwrap();
        assert_eq!((p["tables"].clone(), p["folder"].clone(), p["force"].clone()), (json!(["orders"]), json!(folder), json!(false)));
        assert!(p.get("path").is_none() && p.get("sqlTable").is_none(), "{p}");
        form.replace = true;
        assert_eq!(form.params().unwrap()["force"], json!(true), "after overwriteFiles");
        form.typed_file();
        assert!(!form.replace, "a new FOLDER asks again");
        assert!(matches!(export(&mut form), Act::Export("schema.exportTables", _)));
        assert!(!folder.exists(), "EXPORT makes no folder: the engine does");
    }

    /// TABLE NAME starts as the engine's `sqlTable`, not a name the window makes from the tab.
    #[test]
    fn a_query_results_table_name_is_the_engines() {
        let data = json!({ "tab": 2, "result": 0, "suggested": "query_1-2026-12-05-1432.csv", "sqlTable": "sales_q3", "folder": "/tmp/x" });
        let form = ExportForm::query(&data, "select 1", None, None);
        assert_eq!(form.sql_table, "sales_q3");
    }

    /// FOLDER starts in the dialog data's `folder`; without it in the default folder, which this
    /// test says outright so a renamed key cannot pass unseen.
    #[test]
    fn several_tables_start_in_the_dialogs_folder_key() {
        let base = json!({ "connection": 1, "schema": "shop", "tables": [{ "name": "orders" }], "suggested": "shop-1" });
        let with = |key: &str| {
            let mut d = base.clone();
            d[key] = json!("/tmp/x");
            ExportForm::tables(&d).file.text
        };
        assert_eq!(with("folder"), "/tmp/x/shop-1", "the folder key");
        let default = crate::connections::tilde(&default_folder().unwrap_or_default().join("shop-1").display().to_string());
        let neither = ExportForm::tables(&base).file.text;
        assert_eq!(neither, default, "neither key: the default folder, not the engine's");
        assert!(!neither.starts_with("/tmp/x"), "a missing key never reads as the engine's folder");
    }

    /// Every refusal under FILE is scrolled into view, the same words again too: the user may
    /// have scrolled away since.
    #[test]
    fn every_refusal_is_scrolled_into_view() {
        let mut form = ExportForm::new(&data(), true);
        form.file.text = "/nowhere-dbee-test/x/o.csv".into();
        form.file.error_seen = Some(NO_FOLDER.into());
        assert!(matches!(export(&mut form), Act::None));
        assert_eq!((form.file.error.as_deref(), form.file.error_seen.as_deref()), (Some(NO_FOLDER), None), "to be scrolled to again");
    }

    /// From a table tab the params name no table, so the engine exports the active tab's rows
    /// with its filters and sort; from the tree they name the table, which exports it whole.
    #[test]
    fn a_tabs_export_names_the_tab_and_the_trees_the_table() {
        let home = dbee_testkit::temp_home(None, None);
        for (on_tab, named) in [(true, false), (false, true)] {
            let mut form = ExportForm::new(&data(), on_tab);
            form.file.text = home.home.join("o.csv").display().to_string();
            let p = form.params().unwrap();
            assert_eq!((p.get("schema").is_some(), p.get("table").is_some()), (named, named), "on_tab {on_tab}: {p}");
        }
    }

    #[test]
    fn export_params_follow_the_format() {
        let home = dbee_testkit::temp_home(None, None);
        let mut form = ExportForm::new(&data(), true);
        form.file.text = home.home.join("o.csv").display().to_string();
        let p = form.params().unwrap();
        assert_eq!(
            (p["format"].clone(), p["delimiter"].clone(), p["header"].clone(), p["force"].clone()),
            (json!("csv"), json!(","), json!(true), json!(false))
        );
        assert_eq!(p["connection"], json!(1));
        form.set_format(Format::Sql);
        let p = form.params().unwrap();
        assert_eq!((p["sqlTable"].clone(), p.get("delimiter").cloned()), (json!("orders"), None));
        form.file.text = home.home.join("nowhere").join("o.sql").display().to_string();
        assert_eq!(form.params(), Err(NO_FOLDER));
        form.file.text = "o.sql".into();
        assert_eq!(form.params(), Err(NOT_WHOLE));
    }
}
