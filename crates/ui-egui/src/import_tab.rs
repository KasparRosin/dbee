//! The import page: a tab that previews one file's import into a table, lets the user say which
//! file column feeds each table column, and runs it, or makes a new table from the file.
//!
//! Top to bottom: the file bar (FILE, CHOOSE, the file's facts at the right: `3 rows  5 columns`);
//! the read-as row (DELIMITER for CSV, DECIMAL, DATES), each opening on what the preview used; the
//! note line when there is something to say (a name the file has for more than one column, or a
//! column that needs a value, in danger; else the file columns no table column takes), with MATCH BY NAME at its right once the matching differs from
//! the name match; the error band when the preview found a value that can't be stored; then the
//! grid of the table's columns, a FROM dropdown over each (the file column that feeds it, or
//! `default`, or `generated`), the rows as they will be stored; last the bottom bar: the same-key
//! choice (STOP, UPDATE, SKIP, none chosen at first) or what stands in its place, the rows shown
//! of the file's, CANCEL and IMPORT. What stops the import is said on the page and on IMPORT's
//! hover; at 640 × 420 the note line and the band come before the grid, so they show unscrolled.
//! The bottom bar is pinned to the page's foot; what is above it scrolls as one page when the
//! window is too short for it and for the grid's header and three rows, which the grid never
//! gives up.
//!
//! Everything the page says of the file is the engine's draft (`ImportDraft`): the window works out
//! nothing the engine does. Each choice reruns `import.preview` with the whole matching as
//! `columns: [{table, from: index | null}]` and the read-as choices.
//!
//! Automation ids: `import-file`, `import-choose`, `import-facts` (value: the facts),
//! `import-encoding` (shown when the file is not read as UTF-8; value: the param, or null while a
//! file that is not UTF-8 waits for a choice) and, while its list is open, `import-encoding-<param>`,
//! `import-delimiter` (and, while its list is open, `import-delimiter-<n>` for the n-th of Comma,
//! Semicolon, Tab, Bar), `import-decimal`, `import-dates` (values: the param), `import-note` (value:
//! the line), `import-why` (value: why IMPORT waits for the same-key answer, beside the note),
//! `import-off` (value: why IMPORT is off when nothing else on the page says it, beside the note),
//! `import-match-by-name`, `import-band` (value `{heading, message}`), `import-grid`
//! (value `{rows, columns, dimmed}`), `import-from-<n>` for the table's n-th column (value `{table,
//! from, index, generated, needsValue, twiceInFile?}`, `twiceInFile: true` only when the file names it twice) and, while its list is open,
//! `import-from-<n>-file-<file index>` and `import-from-<n>-default`, `import-cell-<row>-<column>` (value `{text, failed}`),
//! `import-same-key` (value: the answer or null) and `import-same-key-stop`, `-update`, `-skip`,
//! `import-key-line` (value: the line in the choice's place), `import-rows`, `import-cancel`,
//! `import-run` (value `{state}`; off with the reason on hover). A new table's page adds
//! `newtable-name`, `newtable-error`, `newtable-columns` (value `{columns, addId}`), per column
//! `newtable-key-<n>`, `newtable-include-<n>`, `newtable-col-name-<n>`, `newtable-col-type-<n>`
//! (and `newtable-col-type-<n>-<type>` while its list is open), `newtable-col-problem-<n>` for the
//! first column the engine says can't be made as it is (value `{code, message}`), and
//! `newtable-key-id`, `newtable-include-id` for dbee's added key.

use dbee_engine::cmd::import::{DateOrder, Decimal, EncodingFound, FileFormat, ImportDraft, ImportInto, ImportTab, NewColumn, NewTable};
use dbee_engine::transfers::TransferFrom;
use dbee_engine::{ConnectionId, EngineError, Json, Tab, TabId};
use egui::{Align, Layout, Rect, ScrollArea, Sense, UiBuilder, pos2, vec2};
use serde_json::json;

use crate::app::{DbeeApp, Notice, Origin};
use crate::automation::Tags;
use crate::components::button::{BoxButton, IconButton, TextButton};
use crate::components::checkbox::Checkbox;
use crate::components::dropdown::Dropdown;
use crate::components::error_band::Band;
use crate::components::icon::Icon;
use crate::components::input::Input;
use crate::components::menu::Item;
use crate::components::segmented::Segmented;
use crate::components::toast::Kind;
use crate::components::tooltip::Hint;
use crate::connections::tilde;
use crate::database_import::count;
use crate::picker::{self, Answer, Ask, Wanted};
use crate::theme::size::{BAR_H, BUTTON_GAP, FILTER_BAR_PAD_X, GRID_CELL_PAD_X, GRID_HEADER_GAP, GRID_HEADER_H, ROW_H};
use crate::theme::{self, Text, Words};
use crate::tree::thousands;

/// A column on this page is at least this wide: room for its FROM dropdown.
const COLUMN_MIN_W: f32 = 96.0;
/// The FROM row's height, its dropdowns centred in it.
const FROM_ROW_H: f32 = 36.0;
/// FILE is never narrower than this; the file's facts beside it give way first.
const FILE_LEAST_W: f32 = 160.0;
/// The grid is never shorter than its header and this many rows: a shorter page scrolls.
const GRID_LEAST_ROWS: f32 = 3.0;
/// The row-number gutter, where the FROM row's label stands.
const GUTTER_W: f32 = 48.0;
/// Between a label and its dropdown, and between the read-as pairs.
const LABEL_GAP: f32 = 8.0;
const PAIR_GAP: f32 = 16.0;
const DELIMITER_W: f32 = 140.0;

/// Where the page keeps, for the frame it drew in, how tall its bottom bar is.
const FOOT_ID: &str = "dbee-import-foot";

/// How tall the bottom bar (CANCEL and IMPORT) of the import page drawn in this frame is: the
/// notices stand on it, so that they never cover its buttons. 0 before the page has drawn one.
pub(crate) fn foot_h(ctx: &egui::Context) -> f32 {
    ctx.data(|d| d.get_temp::<f32>(egui::Id::new(FOOT_ID))).unwrap_or(0.0)
}
const DECIMAL_W: f32 = 150.0;
const DATES_W: f32 = 200.0;

const DELIMITERS: [(char, &str); 4] = [(',', "Comma  ,"), (';', "Semicolon  ;"), ('\t', "Tab"), ('|', "Bar  |")];
const DECIMALS: [(Decimal, &str, &str); 2] = [(Decimal::Point, "point", "Point  12.50"), (Decimal::Comma, "comma", "Comma  12,50")];
const DATES: [(DateOrder, &str, &str); 3] = [
    (DateOrder::Ymd, "ymd", "Year first  2026-02-01"),
    (DateOrder::Dmy, "dmy", "Day first  01.02.2026"),
    (DateOrder::Mdy, "mdy", "Month first  02/01/2026"),
];
/// ENCODING's words for the engine's `encoding` values; a value not named here is shown as it is.
const ENCODING_WORDS: [(&str, &str); 6] = [
    ("utf-8", "UTF-8"),
    ("utf-16", "UTF-16"),
    ("utf-16le", "UTF-16, little-endian"),
    ("utf-16be", "UTF-16, big-endian"),
    ("windows-1252", "Windows-1252, Western"),
    ("windows-1257", "Windows-1257, Baltic"),
];
const ENCODING_W: f32 = 200.0;
const SAME_KEY: [(Option<&str>, &str); 3] = [(Some("stop"), "Stop"), (Some("update"), "Update"), (Some("skip"), "Skip")];
/// Why IMPORT is off while the same-key choice has no answer, on the page's note line.
const KEY_WHY: &str = "To import, choose STOP, UPDATE or SKIP below.";
const SAME_KEY_HOVERS: [&str; 3] =
    ["Nothing is written; dbee names the row.", "The file's row replaces the table's.", "The table's row stays; the file's is left out."];

/// What the window keeps of one import page between frames: FILE as typed, the same-key answer
/// (none until the user picks one), the picker CHOOSE opened.
#[derive(Debug, Default)]
pub(crate) struct Page {
    file: String,
    same_key: Option<&'static str>,
    ticket: Option<u64>,
    file_error: Option<String>,
    /// The last run's failure: the band's heading by the engine's `outcome` ([`failure`]) and
    /// the engine's words.
    failed: Option<(&'static str, String)>,
    /// A new table's TABLE name as typed (none until the draft gives one) and each column's
    /// NAME as typed, by its place in the draft's columns.
    table: Option<String>,
    names: Vec<String>,
    /// The file TABLE and the NAMEs were typed for: another file starts again on the engine's names.
    named_for: Option<std::path::PathBuf>,
    /// The file's column names the NAMEs were typed for: a read that finds other names in the
    /// file (rewritten, or read with another delimiter or encoding) starts again on the engine's.
    names_from: Vec<String>,
    /// An import refused because its file changed since its preview, while the file is read
    /// again: the draft it was sent for (its `seq`), that draft's file column names and the
    /// `columns` matching it was sent with.
    rematch: Option<(u64, Vec<String>, Json)>,
    /// The page has been drawn once with the pointer at rest: the keyboard was put on an empty FILE.
    focused: bool,
    /// The tab active before the page opened: a finished import goes back to it ([`back_to`]).
    from: Option<TabId>,
}

/// One table column as the FROM row shows it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct From {
    pub table: String,
    pub type_label: String,
    pub key: bool,
    /// The file column's index, `None` for the column's default.
    pub index: Option<usize>,
    /// What the closed dropdown says: the file column's name, `default` or `generated`.
    pub words: String,
    pub generated: bool,
    pub needs_value: bool,
    /// The file names it more than once and none of those columns is chosen: it takes neither.
    pub twice_in_file: bool,
    /// Left as its default and NOT NULL without one: `default` is off in its list.
    pub no_default: bool,
    /// Where its value is in each of the draft's rows.
    pub cell: usize,
}

/// What stands in the same-key choice's place, or the choice.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum KeyLine {
    /// The table has a key with a source: the user answers; the key's columns.
    Choose(String),
    /// A line instead: no key, or the key left without a source.
    Line(String),
}

/// What the page says of a draft.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Said {
    pub facts: String,
    pub from: Vec<From>,
    /// The note line and whether it is in danger.
    pub note: Option<(String, bool)>,
    pub match_by_name: bool,
    pub key: KeyLine,
    /// The band: its heading and message.
    pub band: Option<(String, String)>,
    /// The failed cell: its row and column in the grid, 0-based.
    pub failed: Option<(usize, usize)>,
    /// Why IMPORT is off, the same-key choice aside.
    pub off: Option<String>,
    /// The bottom bar's rows fact.
    pub rows: String,
}

/// `a`, `` `a` and `b` ``, `` `a`, `b` and `c` ``.
fn names(list: &[String]) -> String {
    and_list(&list.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>())
}

/// `a`, `a and b`, `a, b and c`.
fn and_list(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// A line of the page as drawn: each name in backticks in the data face, the backticks dropped.
pub(crate) fn line_words(line: &str) -> Words {
    crate::app::warning_words(None, line)
}

/// What the page says of `draft`, every word from its fields.
pub(crate) fn said(draft: &ImportDraft) -> Said {
    let file_name = |i: usize| draft.file_columns.iter().find(|f| f.index == i).map(|f| f.name.clone());
    let from: Vec<From> = draft
        .table_columns
        .iter()
        .enumerate()
        .map(|(cell, c)| {
            let index = draft.applied.iter().find(|m| m.table == c.name).and_then(|m| m.from);
            let words = match (c.generated, index.and_then(file_name)) {
                (true, _) => "generated".to_owned(),
                (false, Some(name)) => name,
                (false, None) => "default".to_owned(),
            };
            From {
                table: c.name.clone(),
                type_label: c.type_label.clone(),
                key: c.key,
                index: if c.generated { None } else { index },
                words,
                generated: c.generated,
                needs_value: draft.needs_value.contains(&c.name),
                twice_in_file: draft.twice_in_file.contains(&c.name),
                no_default: c.not_null && !c.has_default,
                cell,
            }
        })
        .collect();
    let file = draft.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let matched = from.iter().any(|f| f.index.is_some());
    let unused: Vec<String> = draft.unused.iter().filter_map(|&i| file_name(i)).collect();
    let needs = match draft.needs_value.len() {
        1 => "needs a value: choose its column",
        _ => "need a value: choose their columns",
    };
    let twice = match draft.twice_in_file.as_slice() {
        [] => None,
        [one] => Some(format!("The file has more than one column named `{one}`: choose its column under FROM.")),
        more => Some(format!("The file has more than one column named each of {}: choose their columns under FROM.", names(more))),
    };
    let not_utf8 = match draft.encoding {
        EncodingFound::NotUtf8 { line, cut: None, .. } => Some(format!("`{file}` isn't UTF-8 (line {line}): choose its encoding.")),
        _ => None,
    };
    // The file's end cuts a UTF-8 character: no encoding reads it whole.
    let cut = match draft.encoding {
        EncodingFound::NotUtf8 { line, cut: Some(_), .. } => {
            Some(format!("`{file}` ends in the middle of a UTF-8 character (line {line}): it was cut."))
        }
        _ => None,
    };
    // A file whose header could not be read has no columns to choose from: its encoding first.
    let note = if let Some(line) = not_utf8.as_ref().or(cut.as_ref()) {
        Some((line.clone(), true))
    } else if let Some(line) = &twice {
        Some((line.clone(), true))
    } else if !draft.needs_value.is_empty() {
        Some((format!("{} {needs} from the file.", names(&draft.needs_value)), true))
    } else if !matched && !draft.table_columns.is_empty() {
        Some(("No column matched by name: choose them above.".to_owned(), true))
    } else if !unused.is_empty() {
        Some((format!("Not imported: {}.", names(&unused)), false))
    } else {
        None
    };
    // The first problem the preview or the scan found.
    let shown = draft.rows.len() as u64;
    let problem = draft.scan.problems.first();
    // A problem without a column is the row's as read: it names the row and the file's line.
    let band = problem.map(|p| {
        let read = p.column.is_empty() || p.row > shown;
        let heading = if read { format!("Row {} can't be read", p.row) } else { format!("Row {} can't be stored", p.row) };
        let more = draft.scan.problems.len().saturating_sub(1);
        let tail = if more > 0 { format!(", and {more} more") } else { String::new() };
        let message = match (p.column.as_str(), p.line) {
            ("", Some(line)) => format!("Line {line} of the file: {}{tail}", p.message),
            ("", None) => format!("{}{tail}", p.message),
            (column, _) => format!("{column}: {}{tail}", p.message),
        };
        (heading, message)
    });
    let failed = problem.filter(|p| p.row >= 1 && p.row <= shown && !p.column.is_empty()).and_then(|p| {
        let column = from.iter().position(|f| f.table == p.column).or_else(|| {
            let file = draft.file_columns.iter().find(|f| f.name == p.column)?.index;
            from.iter().position(|f| f.index == Some(file))
        })?;
        Some((usize::try_from(p.row - 1).ok()?, column))
    });
    let key = match &draft.key {
        None => KeyLine::Line("No key: every row is added.".to_owned()),
        Some(cols) => {
            let missing: Vec<String> = cols.iter().filter(|k| from.iter().any(|f| &f.table == *k && f.index.is_none())).cloned().collect();
            if missing.is_empty() {
                KeyLine::Choose(cols.join(", "))
            } else {
                KeyLine::Line(format!("{} isn't in the file: every row is added.", names(&missing)))
            }
        }
    };
    let off = if not_utf8.is_some() {
        Some("Choose the file's encoding.".to_owned())
    } else if let Some((line, true)) = note.as_ref().filter(|_| cut.is_some() || twice.is_some() || !draft.needs_value.is_empty()) {
        Some(line.clone())
    } else if !matched {
        Some("Choose at least one column from the file.".to_owned())
    } else if let Some((heading, _)) = &band {
        Some(format!("{heading}."))
    } else if draft.scan.records == Some(0) {
        Some("The file has no rows.".to_owned())
    } else {
        None
    };
    let records = draft.scan.records.filter(|_| draft.scan.complete);
    let mut facts = Vec::new();
    if let Some(n) = records {
        facts.push(count(n, "row", "rows"));
    }
    facts.push(count(draft.file_columns.len() as u64, "column", "columns"));
    let rows = match records {
        Some(n) if n <= shown => count(n, "row", "rows"),
        Some(n) => format!("First {} of {}", thousands(shown), count(n, "row", "rows")),
        None => format!("First {}", count(shown, "row", "rows")),
    };
    let said = Said { facts: facts.join("  "), match_by_name: draft.applied != draft.by_name, from, note, key, band, failed, off, rows };
    match &draft.new_table {
        Some(nt) => said_new(draft, nt, said),
        None => said,
    }
}

/// What the page says of a new table's draft: its grid shows the included columns with their
/// names and types, each with the value of the file column it comes from; no FROM row, no note
/// line, no same-key choice.
fn said_new(draft: &ImportDraft, nt: &NewTable, said: Said) -> Said {
    // The draft's place of the file column; by its name only when the draft gives none.
    let index = |c: &NewColumn| c.index.or_else(|| draft.file_columns.iter().find(|f| f.name == c.from).map(|f| f.index));
    let from: Vec<From> = nt
        .columns
        .iter()
        .filter(|c| c.include)
        .map(|c| From {
            table: c.name.clone(),
            type_label: c.r#type.clone(),
            key: c.key,
            index: index(c),
            words: c.from.clone(),
            generated: false,
            needs_value: false,
            twice_in_file: false,
            no_default: false,
            cell: index(c).unwrap_or(usize::MAX),
        })
        .collect();
    let problem = draft.scan.problems.first();
    let shown = draft.rows.len() as u64;
    let failed = problem.filter(|p| p.row >= 1 && p.row <= shown).and_then(|p| {
        let column = from.iter().position(|f| f.table == p.column || f.words == p.column)?;
        Some((usize::try_from(p.row - 1).ok()?, column))
    });
    // A column the engine says can't be made as it is (a name taken twice, a key whose values
    // repeat): its own words.
    let problem = nt.columns.iter().filter(|c| c.include).find_map(|c| c.problem.as_ref());
    let off = if from.is_empty() {
        Some("No column is included.".to_owned())
    } else if let Some(p) = problem {
        Some(p.message.clone())
    } else if let Some((heading, _)) = &said.band {
        Some(format!("{heading}."))
    } else if draft.scan.records == Some(0) {
        Some("The file has no rows.".to_owned())
    } else {
        None
    };
    Said { from, note: None, match_by_name: false, key: KeyLine::Line(String::new()), failed, off, ..said }
}

/// `newColumns` for `import.preview` and `schema.importNewTable`: the draft's columns, `names` as
/// typed, `change` applied to column `n`.
fn new_columns(nt: &NewTable, names: &[String], change: Option<(usize, &dyn Fn(&mut NewColumn))>) -> Json {
    let list: Vec<Json> = nt
        .columns
        .iter()
        .enumerate()
        .map(|(n, c)| {
            let mut c = c.clone();
            if let Some(name) = names.get(n).filter(|name| !name.trim().is_empty()) {
                c.name = name.trim().to_owned();
            }
            if let Some((at, f)) = change
                && at == n
            {
                f(&mut c);
            }
            let mut one = json!({ "from": c.from, "name": c.name, "type": c.r#type, "key": c.key, "include": c.include });
            // The draft's place of the file column: it tells apart two file columns of one name.
            if let Some(i) = c.index {
                one["index"] = json!(i);
            }
            one
        })
        .collect();
    Json::Array(list)
}

/// `columns` for `import.preview`: every table column with its file column's index, `change`
/// applied (a table column and its new source).
pub(crate) fn columns(said: &Said, change: Option<(&str, Option<usize>)>) -> Json {
    let list: Vec<Json> = said
        .from
        .iter()
        .filter(|f| !f.generated)
        .map(|f| {
            let from = match change {
                Some((table, to)) if table == f.table => to,
                _ => f.index,
            };
            json!({ "table": f.table, "from": from })
        })
        .collect();
    Json::Array(list)
}

/// The read-as choices as the last preview used them, for the next preview's params.
fn read_as(draft: &ImportDraft) -> Json {
    let mut p = json!({
        "decimal": DECIMALS.iter().find(|d| d.0 == draft.used.decimal).map_or("point", |d| d.1),
        "dates": DATES.iter().find(|d| d.0 == draft.used.dates).map_or("ymd", |d| d.1),
    });
    if let Some(d) = draft.used.delimiter.filter(|_| draft.format == FileFormat::Csv) {
        p["delimiter"] = json!(d.to_string());
    }
    if let Some(e) = encoding_param(&draft.encoding) {
        p["encoding"] = json!(e);
    }
    p
}

/// The `encoding` param that reads the file as `found` says it was read, when it is one the user
/// chose or dbee found other than UTF-8; `None` lets dbee detect it again.
fn encoding_param(found: &EncodingFound) -> Option<&'static str> {
    match found {
        EncodingFound::Utf16 => Some("utf-16"),
        EncodingFound::Utf16Le => Some("utf-16le"),
        EncodingFound::Utf16Be => Some("utf-16be"),
        EncodingFound::Windows1252 => Some("windows-1252"),
        EncodingFound::Windows1257 => Some("windows-1257"),
        _ => None,
    }
}

/// ENCODING shows when the file is not UTF-8, or was read as another encoding, so that a choice or
/// a guess can be changed.
fn shows_encoding(found: &EncodingFound) -> bool {
    !matches!(found, EncodingFound::Utf8 | EncodingFound::Utf8Bom)
}

/// What the page asked for this frame.
enum Asked {
    Preview(Json),
    /// A preview that asks again for the matching an import refused for a changed file was
    /// sent with: the band that says why stays.
    Rematch(Json),
    Run(Json),
    Cancel,
    Close,
}

/// Draws the import tab `id`; never draws the value panel (`false`).
pub(crate) fn show(app: &mut DbeeApp, ui: &mut egui::Ui, id: TabId) -> bool {
    let Some(Tab::Import(tab)) = app.session.state().tab(id).cloned() else { return false };
    let mut asked: Vec<Asked> = Vec::new();
    let ctx = ui.ctx().clone();
    {
        let DbeeApp { view, tags, session, .. } = app;
        let from = view.work.active.1;
        let page = view.imports.entry(id).or_insert_with(|| Page { from, ..Page::default() });
        if page.file.is_empty()
            && let Some(d) = &tab.draft
        {
            page.file = tilde(&d.path.display().to_string());
        }
        // CHOOSE's answer.
        let picked = choose_answer(page, &mut view.pick);
        let busy = tab.previewing.is_some();
        // FILE's file could not be read: what the page still shows is another file's, so its
        // rows are dimmed and its facts are not said beside FILE.
        let stale = page.file_error.is_some() && tab.draft.as_ref().is_some_and(|d| crate::export_dialog::untilde(page.file.trim()) != d.path);
        // The page's import: the transfer started from this tab.
        let transfer = session.state().transfers.iter().find(|t| !t.kind.is_export() && matches!(t.from, TransferFrom::Tab(f) if f == id));
        let running = tab.running.is_some() || transfer.is_some();
        // The job is the tab's before its transfer is listed and after it ends: IMPORT stays off
        // and CANCEL stops it, not closing the page, until its outcome is in.
        let run = match transfer {
            None if running => Run { words: "Importing".to_owned(), state: "running" },
            _ => Run::of(transfer),
        };
        let mut said = tab.draft.as_deref().map(said);
        follow_draft(page, &tab, id, &mut said, &mut asked);
        let t = theme::tokens(&ctx);
        let body = ui.available_rect_before_wrap();
        let mut ui = ui.new_child(UiBuilder::new().id_salt(("dbee-import", id.0)).max_rect(body).layout(Layout::top_down(Align::Min)));
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        // The bottom bar is pinned to the page's foot, so IMPORT is in view however short the
        // window; on a page too narrow for the same-key choice beside ROWS, CANCEL and IMPORT, the
        // choice takes a line of its own above them. Everything above it scrolls as one page.
        let draft = tab.draft.as_deref();
        let bottom_h = match (draft, said.as_ref()) {
            (Some(_), Some(s)) if bottom_width(&ui, s, &run) > body.width() => 2.0 * BAR_H,
            (Some(_), Some(_)) => BAR_H,
            _ => 0.0,
        };
        ctx.data_mut(|d| d.insert_temp(egui::Id::new(FOOT_ID), bottom_h));
        let split = (body.bottom() - bottom_h).max(body.top());
        let page_h = split - body.top();
        let names = page.names.clone();
        let table_name = page.table.clone().unwrap_or_default();
        // IMPORT waits for the same-key answer: the note line says so.
        let key_why = matches!((said.as_ref().map(|s| &s.key), page.same_key), (Some(KeyLine::Choose(_)), None)).then_some(KEY_WHY);
        // IMPORT is off for a reason nothing else on the page shows (not the note line, a band or
        // FILE's error): the note line says it too.
        let off_why = said.as_ref().and_then(|s| {
            let shown = s.note.as_ref().is_some_and(|(line, _)| s.off.as_ref() == Some(line))
                || s.band.is_some()
                || page.failed.is_some()
                || page.file_error.is_some();
            s.off.clone().filter(|_| !shown)
        });
        let base = |draft: &ImportDraft, said: &Said| {
            let mut p = read_as(draft);
            p["tab"] = json!(id.0);
            p["path"] = json!(draft.path);
            match &draft.new_table {
                Some(nt) => {
                    p["newColumns"] = new_columns(nt, &names, None);
                    p["addId"] = json!(nt.add_id);
                    p["table"] = json!(table_name.trim());
                }
                None => p["columns"] = columns(said, None),
            }
            p
        };
        let mut top =
            ui.new_child(UiBuilder::new().max_rect(Rect::from_min_max(body.min, pos2(body.right(), split))).layout(Layout::top_down(Align::Min)));
        top.spacing_mut().item_spacing = vec2(0.0, 0.0);
        ScrollArea::vertical().id_salt(("import-page-scroll", id.0)).auto_shrink([false, false]).show(&mut top, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let start = ui.cursor().top();
            // ---- the file bar
            file_part(ui, id, page, &mut view.pick, said.as_ref(), (stale, busy, running, picked), tags, &mut asked);
            let (Some(draft), Some(said)) = (tab.draft.as_deref(), said.as_ref()) else {
                // Nothing read yet.
                bar(ui, BAR_H, |ui| {
                    let words = if busy { "Reading the file…" } else { "Choose the file to import, or type its path and press Enter." };
                    let r = ui.label(Text::Small.rich(words).color(t.text_muted));
                    tags.tag_value("import-note", &r, words);
                });
                return;
            };
            // ---- the read-as row: its pairs go on as many lines as the page's width needs
            read_as_row(ui, id, draft, said, &base, (busy, running), tags, &mut asked);
            // ---- a new table: its name row and its COLUMNS, under the read-as row
            if let Some(nt) = &draft.new_table {
                new_table_part(ui, id, draft, nt, page, busy || running, tags, &mut asked);
            }
            // ---- the note line, MATCH BY NAME at its right
            note_line(ui, id, draft, said, (key_why, off_why.as_deref()), (busy, running), tags, &mut asked);
            // ---- the band: the last run's failure, else what the preview found
            let failed = page.failed.as_ref().map(|(heading, m)| ((*heading).to_owned(), m.clone()));
            if let Some((heading, message)) = failed.as_ref().or(said.band.as_ref()) {
                let band = Band { heading, message, one_line: true, ..Band::default() };
                let shown = band.show(ui, egui::Id::new(("import-band", id.0)));
                tags.tag_value("import-band", &shown.response, json!({ "heading": heading, "message": message }));
            }
            // ---- the grid with its FROM row: the room left above the bottom bar, never less than
            // its header and three rows; a page too short for that scrolls to it.
            let from_row = if draft.new_table.is_none() { FROM_ROW_H } else { 0.0 };
            let room = (page_h - (ui.cursor().top() - start)).max(from_row + GRID_HEADER_H + GRID_LEAST_ROWS * ROW_H);
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), room), Sense::hover());
            let mut grid = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)));
            grid_part(&mut grid, id, draft, said, busy || running || stale, tags, &mut asked);
        });
        // ---- the bottom bar
        if let (Some(draft), Some(said)) = (draft, said.as_ref()) {
            let foot = Rect::from_min_max(pos2(body.left(), split), body.max);
            let mut bottom = ui.new_child(UiBuilder::new().max_rect(foot).layout(Layout::left_to_right(Align::Center)));
            // The import names the file as previewed: the engine refuses one changed since.
            let run_params = || {
                let mut p = base(draft, said);
                if let Some(stamp) = &draft.stamp {
                    p["stamp"] = json!(stamp);
                }
                p
            };
            bottom_bar(&mut bottom, page, said, (busy, &run), tags, &mut asked, run_params);
        }
    }
    act(app, id, &tab, asked);
    false
}

/// CHOOSE's answer, once it is in: the file picked goes into FILE (`true`), or what the picker
/// said in its place stands under it.
fn choose_answer(page: &mut Page, pick: &mut picker::Pickers) -> bool {
    let mut picked = false;
    if let Some(answer) = page.ticket.and_then(|t| pick.take(t)) {
        page.ticket = None;
        match answer {
            Answer::Picked(path) => {
                page.file = tilde(&path.display().to_string());
                page.file_error = None;
                picked = true;
            }
            other => page.file_error = picker::said(&other).map(str::to_owned),
        }
    }
    picked
}

/// The page's state as the tab's draft has it: a new table's TABLE and NAMEs, the matching an
/// import was sent with asked for again for a file read again, and IMPORT off while FILE names
/// another file than the draft's.
fn follow_draft(page: &mut Page, tab: &ImportTab, id: TabId, said: &mut Option<Said>, asked: &mut Vec<Asked>) {
    // A new table: TABLE and each NAME start as the draft says, then as typed.
    if let Some(d) = tab.draft.as_deref()
        && page.named_for.as_ref() != Some(&d.path)
    {
        page.named_for = Some(d.path.clone());
        page.table = None;
        page.names.clear();
    }
    if let Some(nt) = tab.draft.as_ref().and_then(|d| d.new_table.as_ref())
        && !nt.columns.iter().map(|c| &c.from).eq(page.names_from.iter())
    {
        page.names_from = nt.columns.iter().map(|c| c.from.clone()).collect();
        page.names.clear();
    }
    if let Some(nt) = tab.draft.as_ref().and_then(|d| d.new_table.as_ref()) {
        let table = page.table.get_or_insert_with(|| nt.name.clone());
        if table.trim().is_empty()
            && let Some(s) = said.as_mut()
            && s.off.is_none()
        {
            s.off = Some("A name can't be empty.".to_owned());
        }
        if page.names.len() != nt.columns.len() {
            page.names = nt.columns.iter().map(|c| c.name.clone()).collect();
        }
        // An included column whose NAME is empty: the field's error, and IMPORT off.
        if page.names.iter().zip(&nt.columns).any(|(name, c)| c.include && name.trim().is_empty())
            && let Some(s) = said.as_mut()
            && s.off.is_none()
        {
            s.off = Some("A column name can't be empty.".to_owned());
        }
    }
    // The file read again after an import found it changed: when it names its columns as
    // before, in the same order, the matching that import was sent with is asked for again;
    // else the band says that its columns were matched afresh.
    if let Some(d) = tab.draft.as_deref()
        && let Some((_, header, columns)) = page.rematch.take_if(|(seq, ..)| d.seq != *seq)
    {
        if d.file_columns.iter().map(|c| &c.name).eq(header.iter()) {
            let mut p = read_as(d);
            p["tab"] = json!(id.0);
            p["path"] = json!(d.path);
            p["columns"] = columns;
            asked.push(Asked::Rematch(p));
        } else {
            let heading = page.failed.as_ref().map_or(IMPORT_FAILED, |f| f.0);
            page.failed = Some((heading, MATCHED_AGAIN.to_owned()));
        }
    }
    // FILE names a file the draft is not of (typed, or its read refused): IMPORT would send
    // the draft's file, so it waits for FILE's file to be read.
    if let (Some(d), Some(s)) = (tab.draft.as_deref(), said.as_mut())
        && crate::export_dialog::untilde(page.file.trim()) != d.path
        && s.off.is_none()
    {
        s.off = Some(page.file_error.clone().unwrap_or_else(|| "Press Enter to read the file named in FILE.".to_owned()));
    }
}

/// The file bar: FILE, CHOOSE and the file's facts (`said`'s, unless `stale`; `Reading…` while
/// `busy`), off while `running`; under it FILE's error. A file named (typed and Enter, or
/// `picked`) is asked to be read.
fn file_part(
    ui: &mut egui::Ui,
    id: TabId,
    page: &mut Page,
    pick: &mut picker::Pickers,
    said: Option<&Said>,
    (stale, busy, running, picked): (bool, bool, bool, bool),
    tags: &mut Tags,
    asked: &mut Vec<Asked>,
) {
    let t = theme::tokens(ui.ctx());
    let mut choose = false;
    let mut enter = false;
    bar(ui, BAR_H, |ui| {
        if running {
            ui.disable();
        }
        ui.label(Text::Label.rich("File").color(t.text_muted));
        ui.add_space(LABEL_GAP);
        // While the preview is read again the fact says so; the draft's facts come back with it.
        let facts = said.filter(|_| !stale).map(|s| if busy { "Reading…" } else { s.facts.as_str() });
        let facts_w = |f: &str| ui.painter().layout_job(Text::Label.job(f, t.text_muted)).size().x + PAIR_GAP;
        let room = ui.available_width() - BoxButton::outline("Choose").width(ui) - BUTTON_GAP;
        // The facts stand beside FILE while FILE keeps its least width; a narrower page
        // leaves them out: ROWS and the grid say them.
        let facts = facts.filter(|f| room - facts_w(f) >= FILE_LEAST_W);
        let w = (room - facts.map_or(0.0, facts_w)).max(FILE_LEAST_W);
        let r = ui.add(Input::data(&mut page.file).error(page.file_error.is_some()).desired_width(w).id(egui::Id::new(("import-file", id.0))));
        tags.tag_value("import-file", &r, page.file.as_str());
        // A new page starts on FILE. Not in a frame with a press: egui gives the keyboard
        // up there for the click elsewhere.
        if !page.focused && !ui.input(|i| i.pointer.any_pressed() || i.pointer.any_click()) {
            page.focused = true;
            if page.file.is_empty() {
                r.request_focus();
            }
        }
        enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.add_space(BUTTON_GAP);
        let c = ui.add(BoxButton::outline("Choose"));
        tags.tag("import-choose", &c);
        choose = c.clicked();
        if let Some(f) = facts {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let r = ui.label(Text::Label.rich(f).color(t.text_muted));
                tags.tag_value("import-facts", &r, f);
            });
        }
    });
    if choose {
        let ask = Ask {
            title: "Import from",
            wanted: Wanted::Open,
            dir: None,
            filters: vec![("CSV, JSON, JSON Lines".to_owned(), &["csv", "tsv", "txt", "json", "jsonl", "ndjson"])],
        };
        match picker::open(pick, ask, ui.ctx()) {
            Ok(ticket) => page.ticket = Some(ticket),
            Err(words) => page.file_error = Some(words),
        }
    }
    if let Some(e) = &page.file_error {
        bar(ui, ROW_H, |ui| {
            let r = ui.label(Text::Small.rich(e.as_str()).color(t.danger));
            tags.tag_value("import-file-error", &r, e.as_str());
        });
    }
    // A file named (typed and Enter, or picked) is read.
    let path = crate::export_dialog::untilde(page.file.trim());
    if (enter || picked) && !page.file.trim().is_empty() {
        asked.push(Asked::Preview(json!({ "tab": id.0, "path": path })));
    }
}

/// The read-as row: its pairs go on as many lines as the page's width needs; a change previews
/// the file again with `base`'s params and the pair's.
fn read_as_row(
    ui: &mut egui::Ui,
    id: TabId,
    draft: &ImportDraft,
    said: &Said,
    base: &impl Fn(&ImportDraft, &Said) -> Json,
    (busy, running): (bool, bool),
    tags: &mut Tags,
    asked: &mut Vec<Asked>,
) {
    let t = theme::tokens(ui.ctx());
    let pairs: Vec<ReadAs> = READ_AS
        .into_iter()
        .filter(|p| draft.format == FileFormat::Csv || *p != ReadAs::Delimiter)
        .filter(|p| *p != ReadAs::Encoding || shows_encoding(&draft.encoding))
        .collect();
    let widths: Vec<f32> =
        pairs.iter().map(|p| ui.painter().layout_job(Text::Label.job(p.label(), t.text_muted)).size().x + LABEL_GAP + p.width()).collect();
    for line in read_as_lines(&widths, ui.available_width() - 2.0 * FILTER_BAR_PAD_X) {
        bar(ui, BAR_H, |ui| {
            ui.add_enabled_ui(!busy && !running, |ui| {
                for (n, pair) in line.iter().filter_map(|&i| pairs.get(i)).enumerate() {
                    if n > 0 {
                        ui.add_space(PAIR_GAP);
                    }
                    ui.label(Text::Label.rich(pair.label()).color(t.text_muted));
                    ui.add_space(LABEL_GAP);
                    if let Some(p) = read_as_pair(ui, id, *pair, draft, tags) {
                        let mut params = base(draft, said);
                        // Another delimiter or encoding may split or name the file's
                        // columns otherwise: they are matched, or suggested, again.
                        if matches!(pair, ReadAs::Delimiter | ReadAs::Encoding) {
                            match_again(&mut params);
                        }
                        params[pair.param()] = json!(p);
                        asked.push(Asked::Preview(params));
                    }
                }
            });
        });
    }
}

/// The note line, MATCH BY NAME at its right: the draft's note, why IMPORT waits for the
/// same-key answer (`key_why`), and why it is off when nothing else on the page says it
/// (`off_why`).
fn note_line(
    ui: &mut egui::Ui,
    id: TabId,
    draft: &ImportDraft,
    said: &Said,
    (key_why, off_why): (Option<&str>, Option<&str>),
    (busy, running): (bool, bool),
    tags: &mut Tags,
    asked: &mut Vec<Asked>,
) {
    let t = theme::tokens(ui.ctx());
    if said.note.is_some() || said.match_by_name || key_why.is_some() || off_why.is_some() {
        bar(ui, BAR_H, |ui| {
            let by_name_w = if said.match_by_name { TextButton::new("Match by name").width(ui) + PAIR_GAP } else { 0.0 };
            if let Some((line, danger)) = &said.note {
                let colour = if *danger { t.danger } else { t.text_muted };
                let words = line_words(line);
                let r = ui
                    .scope(|ui| {
                        ui.set_max_width((ui.available_width() - by_name_w).max(0.0));
                        ui.add(egui::Label::new(words.small_job(colour)).wrap())
                    })
                    .inner;
                tags.tag_value("import-note", &r, line.as_str());
            }
            if let Some(why) = key_why {
                if said.note.is_some() {
                    ui.add_space(PAIR_GAP);
                }
                let r = ui
                    .scope(|ui| {
                        ui.set_max_width((ui.available_width() - by_name_w).max(0.0));
                        ui.add(egui::Label::new(Text::Small.rich(why).color(t.text_muted)).wrap())
                    })
                    .inner;
                tags.tag_value("import-why", &r, why);
            }
            if let Some(why) = off_why {
                if said.note.is_some() || key_why.is_some() {
                    ui.add_space(PAIR_GAP);
                }
                let r = ui
                    .scope(|ui| {
                        ui.set_max_width((ui.available_width() - by_name_w).max(0.0));
                        ui.add(egui::Label::new(Text::Small.rich(why).color(t.text_muted)).wrap())
                    })
                    .inner;
                tags.tag_value("import-off", &r, why);
            }
            if said.match_by_name {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let r = ui.add_enabled(!busy && !running, TextButton::new("Match by name"));
                    tags.tag("import-match-by-name", &r);
                    if r.clicked() {
                        let mut p = read_as(draft);
                        p["tab"] = json!(id.0);
                        p["path"] = json!(draft.path);
                        let list: Vec<Json> = draft.by_name.iter().map(|m| json!({ "table": m.table, "from": m.from })).collect();
                        p["columns"] = Json::Array(list);
                        asked.push(Asked::Preview(p));
                    }
                });
            }
        });
    }
}

/// Runs what the page asked for this frame.
fn act(app: &mut DbeeApp, id: TabId, tab: &ImportTab, asked: Vec<Asked>) {
    for a in asked {
        match a {
            Asked::Preview(params) => {
                // What the page shows next is the new preview's: the last run's band ends, and so
                // does what was said about the last file named.
                if let Some(page) = app.view.imports.get_mut(&id) {
                    page.failed = None;
                    page.file_error = None;
                    page.rematch = None;
                }
                let _ = app.start("import.preview", params, Origin::Menu);
            }
            Asked::Rematch(params) => {
                let _ = app.start("import.preview", params, Origin::Menu);
            }
            Asked::Run(params) => {
                let command = if matches!(tab.into, ImportInto::NewTable { .. }) { "schema.importNewTable" } else { "table.import" };
                let _ = app.start(command, params, Origin::Menu);
            }
            Asked::Cancel => {
                // This page's import by its job, whichever connection is active.
                let job = app
                    .session
                    .state()
                    .transfers
                    .iter()
                    .find(|t| !t.kind.is_export() && matches!(t.from, TransferFrom::Tab(f) if f == id))
                    .map(|t| t.job)
                    .or_else(|| match app.session.state().tab(id) {
                        Some(Tab::Import(t)) => t.running,
                        _ => None,
                    });
                let _ = app.start("import.cancel", json!({ "job": job }), Origin::Menu);
            }
            Asked::Close => {
                app.view.imports.remove(&id);
                let _ = app.start("tab.close", json!({ "tab": id.0 }), Origin::Menu);
            }
        }
    }
}

/// A bar `h` tall across the width, its contents left to right, `FILTER_BAR_PAD_X` in from the
/// sides, centred, with a 1 px line under it.
fn bar(ui: &mut egui::Ui, h: f32, add: impl FnOnce(&mut egui::Ui)) {
    let t = theme::tokens(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.bottom() - 0.5, egui::Stroke::new(1.0, t.line));
    let inner = rect.shrink2(vec2(FILTER_BAR_PAD_X, 0.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
    child.spacing_mut().item_spacing = vec2(0.0, 0.0);
    add(&mut child);
}

/// The read-as row's choices, in their order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadAs {
    Encoding,
    Delimiter,
    Decimal,
    Dates,
}

const READ_AS: [ReadAs; 4] = [ReadAs::Encoding, ReadAs::Delimiter, ReadAs::Decimal, ReadAs::Dates];

impl ReadAs {
    fn label(self) -> &'static str {
        match self {
            ReadAs::Encoding => "Encoding",
            ReadAs::Delimiter => "Delimiter",
            ReadAs::Decimal => "Decimal",
            ReadAs::Dates => "Dates",
        }
    }

    fn width(self) -> f32 {
        match self {
            ReadAs::Encoding => ENCODING_W,
            ReadAs::Delimiter => DELIMITER_W,
            ReadAs::Decimal => DECIMAL_W,
            ReadAs::Dates => DATES_W,
        }
    }

    /// Its key in `import.preview`'s params.
    fn param(self) -> &'static str {
        match self {
            ReadAs::Encoding => "encoding",
            ReadAs::Delimiter => "delimiter",
            ReadAs::Decimal => "decimal",
            ReadAs::Dates => "dates",
        }
    }
}

/// The read-as pairs `widths` wide laid on lines `room` wide, [`PAIR_GAP`] between two on a line:
/// each line the indexes of its pairs, a pair never split; a pair wider than the room has a line
/// of its own.
fn read_as_lines(widths: &[f32], room: f32) -> Vec<Vec<usize>> {
    let mut lines: Vec<Vec<usize>> = Vec::new();
    let mut used = 0.0;
    for (i, w) in widths.iter().enumerate() {
        match lines.last_mut() {
            Some(line) if used + PAIR_GAP + w <= room => {
                line.push(i);
                used += PAIR_GAP + w;
            }
            _ => {
                lines.push(vec![i]);
                used = *w;
            }
        }
    }
    lines
}

/// One read-as dropdown, opening on what the last preview used; the value chosen when it differs.
fn read_as_pair(ui: &mut egui::Ui, id: TabId, pair: ReadAs, draft: &ImportDraft, tags: &mut Tags) -> Option<String> {
    match pair {
        ReadAs::Encoding => {
            // Not UTF-8 and nothing chosen yet: no value, the choice waits.
            let now = encoding_param(&draft.encoding);
            let unread = matches!(draft.encoding, EncodingFound::NotUtf8 { cut: None, .. });
            let word = |e: &str| ENCODING_WORDS.iter().find(|w| w.0 == e).map_or_else(|| e.to_owned(), |w| w.1.to_owned());
            let shown = match (now, unread) {
                (Some(e), _) => word(e),
                (None, true) => "Choose".to_owned(),
                (None, false) => word("utf-8"),
            };
            let mut chosen = None;
            let r = Dropdown::new(("import-encoding", id.0), &shown).width(ENCODING_W).muted(unread).error(unread).show(ui, |ui| {
                // The encodings the engine reads, as its draft lists them.
                for e in draft.encodings.iter().map(String::as_str) {
                    let item = ui.add(Item::new(&word(e)).choice(Some(now == Some(e))));
                    tags.tag(&format!("import-encoding-{e}"), &item);
                    if item.clicked() {
                        chosen = Some(e.to_owned());
                        ui.close();
                    }
                }
            });
            tags.tag_value("import-encoding", &r.response, json!(now));
            chosen.filter(|c| Some(c.as_str()) != now)
        }
        ReadAs::Delimiter => {
            let now = draft.used.delimiter.unwrap_or(',');
            // A delimiter the list does not name is shown as the character the preview used.
            let words = DELIMITERS.iter().find(|d| d.0 == now).map_or_else(|| format!("Other  {now}"), |d| d.1.to_owned());
            let mut chosen = None;
            let r = Dropdown::new(("import-delimiter", id.0), &words).width(DELIMITER_W).show(ui, |ui| {
                for (i, (c, w)) in DELIMITERS.into_iter().enumerate() {
                    let item = ui.add(Item::new(w).choice(Some(c == now)));
                    tags.tag(&format!("import-delimiter-{i}"), &item);
                    if item.clicked() {
                        chosen = Some(c);
                        ui.close();
                    }
                }
            });
            tags.tag_value("import-delimiter", &r.response, now.to_string());
            chosen.filter(|c| *c != now).map(|c| c.to_string())
        }
        ReadAs::Decimal => {
            let now = DECIMALS.iter().find(|d| d.0 == draft.used.decimal).unwrap_or(&DECIMALS[0]);
            let mut chosen = None;
            let r = Dropdown::new(("import-decimal", id.0), now.2).width(DECIMAL_W).show(ui, |ui| {
                for d in DECIMALS {
                    if ui.add(Item::new(d.2).choice(Some(d.0 == now.0))).clicked() {
                        chosen = Some(d.1);
                        ui.close();
                    }
                }
            });
            tags.tag_value("import-decimal", &r.response, now.1);
            chosen.filter(|c| *c != now.1).map(str::to_owned)
        }
        ReadAs::Dates => {
            let now = DATES.iter().find(|d| d.0 == draft.used.dates).unwrap_or(&DATES[0]);
            let mut chosen = None;
            let r = Dropdown::new(("import-dates", id.0), now.2).width(DATES_W).show(ui, |ui| {
                for d in DATES {
                    if ui.add(Item::new(d.2).choice(Some(d.0 == now.0))).clicked() {
                        chosen = Some(d.1);
                        ui.close();
                    }
                }
            });
            tags.tag_value("import-dates", &r.response, now.1);
            chosen.filter(|c| *c != now.1).map(str::to_owned)
        }
    }
}

/// The height of a COLUMNS row: a 28 input and 4.
const COLUMNS_ROW_H: f32 = 32.0;
const COLUMNS_NAME_W: f32 = 200.0;
const COLUMNS_TYPE_W: f32 = 160.0;
const COLUMNS_KEY_W: f32 = 32.0;
const COLUMNS_INCLUDE_W: f32 = 32.0;
/// On a narrow page NAME and then TYPE give way down to these, so FROM FILE keeps
/// [`COLUMNS_FROM_LEAST_W`] as long as it can; TYPE keeps room for a name such as `DATETIME(6)`.
const COLUMNS_NAME_NARROW_W: f32 = 96.0;
const COLUMNS_TYPE_NARROW_W: f32 = 112.0;
const COLUMNS_FROM_LEAST_W: f32 = 80.0;

/// NAME's and TYPE's widths on a COLUMNS row `room` wide: their full widths while FROM FILE keeps
/// its least width; a narrower page shrinks NAME first, then TYPE, neither below its narrow width.
fn columns_widths(room: f32) -> (f32, f32) {
    let left = room - COLUMNS_KEY_W - COLUMNS_INCLUDE_W - 32.0 - 2.0 * BUTTON_GAP - COLUMNS_FROM_LEAST_W;
    let name = (left - COLUMNS_TYPE_W).clamp(COLUMNS_NAME_NARROW_W, COLUMNS_NAME_W);
    let ty = (left - name).clamp(COLUMNS_TYPE_NARROW_W, COLUMNS_TYPE_W);
    (name, ty)
}

/// A new table's name row (`TABLE public.` and the name) and its COLUMNS: per file column KEY (at
/// most one, a click on the one on turns it off), INCLUDE, NAME, TYPE (the engine's names) and the
/// file column it comes from; dbee's added `id` first while the draft adds one. A change reruns
/// the preview with the whole list; a NAME is sent once it loses the keyboard.
#[allow(clippy::too_many_arguments)]
fn new_table_part(
    ui: &mut egui::Ui,
    id: TabId,
    draft: &ImportDraft,
    nt: &NewTable,
    page: &mut Page,
    off: bool,
    tags: &mut Tags,
    asked: &mut Vec<Asked>,
) {
    let t = theme::tokens(ui.ctx());
    let preview = |columns: Json, add_id: bool| {
        let mut p = read_as(draft);
        p["tab"] = json!(id.0);
        p["path"] = json!(draft.path);
        p["newColumns"] = columns;
        p["addId"] = json!(add_id);
        Asked::Preview(p)
    };
    // The name row.
    bar(ui, BAR_H, |ui| {
        ui.add_enabled_ui(!off, |ui| {
            ui.label(Text::Label.rich("Table").color(t.text_muted));
            ui.add_space(LABEL_GAP);
            let table = page.table.get_or_insert_with(|| nt.name.clone());
            let empty = table.trim().is_empty();
            let r = ui.add(Input::data(table).error(empty).desired_width(240.0).id(egui::Id::new(("newtable-name", id.0))));
            tags.tag_value("newtable-name", &r, table.as_str());
            if empty {
                ui.add_space(PAIR_GAP);
                let e = ui.label(Text::Small.rich("A name can't be empty.").color(t.danger));
                tags.tag_value("newtable-error", &e, "A name can't be empty.");
            }
        });
    });
    // COLUMNS: its header, then a row per column.
    let (name_w, type_w) = columns_widths(ui.available_width() - 2.0 * FILTER_BAR_PAD_X);
    let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), GRID_HEADER_H), Sense::hover());
    ui.painter().rect_filled(head, 0.0, t.fill);
    let mut x = head.left() + FILTER_BAR_PAD_X;
    for (words, w) in [
        ("Key", COLUMNS_KEY_W),
        ("Include", COLUMNS_INCLUDE_W + 32.0),
        ("Name", name_w + BUTTON_GAP),
        ("Type", type_w + BUTTON_GAP),
        ("From file", 0.0),
    ] {
        let g = ui.painter().layout_job(Text::Label.job(words, t.text_muted));
        ui.painter().galley(pos2(x, head.center().y - g.size().y / 2.0), g, t.text_muted);
        x += w;
    }
    let r = ui.interact(head, egui::Id::new(("newtable-columns", id.0)), Sense::hover());
    tags.tag_value("newtable-columns", &r, json!({ "columns": nt.columns.len(), "addId": nt.add_id }));
    // The first column the engine says can't be made as it is: its words on one line under the
    // header, and its NAME with the error edge when the name is the problem.
    let problem = nt.columns.iter().enumerate().filter(|(_, c)| c.include).find_map(|(n, c)| c.problem.as_ref().map(|p| (n, p)));
    if let Some((n, p)) = problem {
        bar(ui, ROW_H, |ui| {
            let r = ui.add(egui::Label::new(Words::from(p.message.as_str()).small_job(t.danger)).truncate());
            tags.tag_value(&format!("newtable-col-problem-{n}"), &r, json!({ "code": p.code, "message": p.message }));
        });
    }
    let mut change: Option<Asked> = None;
    let row = |ui: &mut egui::Ui, add: &mut dyn FnMut(&mut egui::Ui)| {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), COLUMNS_ROW_H), Sense::hover());
        ui.painter().hline(rect.x_range(), rect.bottom() - 0.5, egui::Stroke::new(1.0, t.line));
        let mut child =
            ui.new_child(UiBuilder::new().max_rect(rect.shrink2(vec2(FILTER_BAR_PAD_X, 0.0))).layout(Layout::left_to_right(Align::Center)));
        child.spacing_mut().item_spacing = vec2(0.0, 0.0);
        if off {
            child.disable();
        }
        add(&mut child);
    };
    let names = page.names.clone();
    ScrollArea::vertical().id_salt(("newtable-columns-scroll", id.0)).max_height(COLUMNS_ROW_H * 6.0).auto_shrink([false, true]).show(ui, |ui| {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        // dbee's added key column.
        if nt.add_id {
            row(ui, &mut |ui| {
                let k = ui.add_sized(vec2(COLUMNS_KEY_W, COLUMNS_ROW_H), IconButton::plain(Icon::Key).on(true).ink(t.key));
                tags.tag_value("newtable-key-id", &k, true);
                let mut include = true;
                let c = ui.add_sized(vec2(COLUMNS_INCLUDE_W + 32.0, COLUMNS_ROW_H), Checkbox::new(&mut include, ""));
                c.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, c.enabled(), true, format!("Include {}", nt.id_name)));
                tags.tag_value("newtable-include-id", &c, true);
                if k.clicked() || c.clicked() {
                    change = Some(preview(new_columns(nt, &names, None), false));
                }
                let id_words = format!("{}  added", nt.id_name);
                ui.label(Words::from("").name(id_words.as_str()).small_job(t.text));
            });
        }
        for (n, c) in nt.columns.iter().enumerate() {
            row(ui, &mut |ui| {
                let ink = if c.key { t.key } else { t.text_faint };
                let k = ui.add_sized(vec2(COLUMNS_KEY_W, COLUMNS_ROW_H), IconButton::plain(Icon::Key).on(c.key).ink(ink));
                tags.tag_value(&format!("newtable-key-{n}"), &k, c.key);
                if k.clicked() {
                    // At most one key: this one moves it here, or turns it off.
                    let on = !c.key;
                    let list: Vec<NewColumn> = nt.columns.iter().enumerate().map(|(m, o)| NewColumn { key: on && m == n, ..o.clone() }).collect();
                    let moved = NewTable { columns: list, ..nt.clone() };
                    change = Some(preview(new_columns(&moved, &names, None), !on));
                }
                let mut include = c.include;
                let i = ui.add_sized(vec2(COLUMNS_INCLUDE_W + 32.0, COLUMNS_ROW_H), Checkbox::new(&mut include, ""));
                // No words beside it: its name for a screen reader says which column it keeps.
                i.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, i.enabled(), c.include, format!("Include {}", c.name)));
                tags.tag_value(&format!("newtable-include-{n}"), &i, c.include);
                if include != c.include {
                    let flip = move |o: &mut NewColumn| o.include = include;
                    change = Some(preview(new_columns(nt, &names, Some((n, &flip as &dyn Fn(&mut NewColumn)))), nt.add_id));
                }
                let mut send = false;
                if let Some(name) = page.names.get_mut(n) {
                    let empty = name.trim().is_empty();
                    let twice = c.include && c.problem.as_ref().is_some_and(|p| p.code == "nameTwice");
                    let r = ui.add(Input::data(name).error(empty || twice).desired_width(name_w).id(egui::Id::new(("newtable-col-name", id.0, n))));
                    tags.tag_value(&format!("newtable-col-name-{n}"), &r, name.as_str());
                    send = r.lost_focus() && name.trim() != c.name && !name.trim().is_empty();
                }
                if send {
                    change = Some(preview(new_columns(nt, &page.names, None), nt.add_id));
                }
                ui.add_space(BUTTON_GAP);
                let mut chosen = None;
                let r = Dropdown::new(("newtable-col-type", id.0, n), &c.r#type).width(type_w).show(ui, |ui| {
                    for ty in &nt.type_choices {
                        let item = ui.add(Item::new(ty).choice(Some(*ty == c.r#type)));
                        tags.tag(&format!("newtable-col-type-{n}-{ty}"), &item);
                        if item.clicked() {
                            chosen = Some(ty.clone());
                            ui.close();
                        }
                    }
                });
                tags.tag_value(&format!("newtable-col-type-{n}"), &r.response, c.r#type.as_str());
                if let Some(ty) = chosen.filter(|ty| *ty != c.r#type) {
                    let set = move |o: &mut NewColumn| o.r#type = ty.clone();
                    change = Some(preview(new_columns(nt, &names, Some((n, &set as &dyn Fn(&mut NewColumn)))), nt.add_id));
                }
                ui.add_space(BUTTON_GAP);
                ui.label(Words::from("").name(c.from.as_str()).small_job(t.text_muted));
            });
        }
    });
    asked.extend(change);
}

fn bottom_bar(
    ui: &mut egui::Ui,
    page: &mut Page,
    said: &Said,
    (busy, run): (bool, &Run),
    tags: &mut Tags,
    asked: &mut Vec<Asked>,
    base: impl Fn() -> Json,
) {
    let t = theme::tokens(ui.ctx());
    let running = run.state != "ready";
    let rect = ui.max_rect();
    ui.painter().hline(rect.x_range(), rect.top() + 0.5, egui::Stroke::new(1.0, t.line));
    // One line, or two: the same-key choice above, the rest below.
    let (key_rect, end_rect) = if rect.height() >= 2.0 * BAR_H - 0.5 {
        let mid = rect.top() + BAR_H;
        (Rect::from_min_max(rect.min, pos2(rect.right(), mid)), Rect::from_min_max(pos2(rect.left(), mid), rect.max))
    } else {
        (rect, rect)
    };
    let mut left = ui.new_child(UiBuilder::new().max_rect(key_rect).layout(Layout::left_to_right(Align::Center)));
    let mut end = ui.new_child(UiBuilder::new().max_rect(end_rect).layout(Layout::right_to_left(Align::Center)));
    let ui = &mut left;
    ui.add_space(FILTER_BAR_PAD_X);
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    let mut key_off = None;
    match &said.key {
        KeyLine::Choose(cols) => {
            let words = Words::from("When ").name(cols.as_str()).plain(" is already there");
            ui.label(words.small_job(t.text));
            ui.add_space(LABEL_GAP);
            let mut choice = page.same_key;
            let seg = ui.add_enabled_ui(!running, |ui| Segmented::caps(&mut choice, &SAME_KEY).show(ui)).inner;
            tags.tag_value("import-same-key", &seg.row, json!(page.same_key));
            for (((v, _), r), hover) in SAME_KEY.iter().zip(&seg.segments).zip(SAME_KEY_HOVERS) {
                let r = r.clone().hint(hover);
                tags.tag(&format!("import-same-key-{}", v.unwrap_or_default()), &r);
            }
            page.same_key = choice;
            if page.same_key.is_none() {
                key_off = Some(format!("Choose what happens when a row's {} is already there.", backticked(cols)));
            }
        }
        KeyLine::Line(line) => {
            let r = ui.label(line_words(line).small_job(t.text_muted));
            tags.tag_value("import-key-line", &r, line.as_str());
        }
    }
    let off = if busy { Some("Reading the file.".to_owned()) } else { said.off.clone().or(key_off) };
    end.spacing_mut().item_spacing = vec2(0.0, 0.0);
    {
        let ui = &mut end;
        ui.add_space(FILTER_BAR_PAD_X);
        let r = ui.add_enabled(off.is_none() && !running, BoxButton::primary(&run.words));
        let r = match &off {
            Some(why) if !running => r.hint_disabled(why.as_str()),
            _ => r,
        };
        tags.tag_value_as("import-run", &r, json!({ "state": run.state, "words": run.words }), r.enabled());
        if r.clicked() {
            let mut p = base();
            if let Some(answer) = page.same_key {
                p["sameKey"] = json!(answer);
            }
            page.failed = None;
            asked.push(Asked::Run(p));
        }
        ui.add_space(BUTTON_GAP);
        // CANCEL stops a running import (the ink button then), else closes the page; it is off
        // while the import commits or stops.
        let c = match run.state {
            "ready" => ui.add(BoxButton::outline("Cancel")),
            "running" => ui.add(BoxButton::primary("Cancel")),
            "committing" => ui.add_enabled(false, BoxButton::outline("Cancel")).hint_disabled(COMMITTING),
            _ => ui.add_enabled(false, BoxButton::outline("Stopping")),
        };
        tags.tag_value_as("import-cancel", &c, json!(run.state), c.enabled());
        if c.clicked() {
            asked.push(if running { Asked::Cancel } else { Asked::Close });
        }
        ui.add_space(PAIR_GAP);
        let r = ui.label(Text::Label.rich(said.rows.as_str()).color(t.text_muted));
        tags.tag_value("import-rows", &r, said.rows.as_str());
    }
}

/// The width the bottom bar needs on one line: the same-key choice (or its line), ROWS, CANCEL and
/// IMPORT with their gaps and the bar's insets.
fn bottom_width(ui: &egui::Ui, said: &Said, run: &Run) -> f32 {
    let t = theme::tokens(ui.ctx());
    let text = |job: egui::text::LayoutJob| ui.painter().layout_job(job).size().x;
    let key = match &said.key {
        KeyLine::Choose(cols) => {
            let mut none: Option<&str> = None;
            text(Words::from("When ").name(cols.as_str()).plain(" is already there").small_job(t.text))
                + LABEL_GAP
                + Segmented::caps(&mut none, &SAME_KEY).drawn_width(ui)
        }
        KeyLine::Line(line) => text(line_words(line).small_job(t.text_muted)),
    };
    let cancel = BoxButton::outline("Cancel").width(ui).max(BoxButton::outline("Stopping").width(ui));
    let end = text(Text::Label.job(&said.rows, t.text_muted)) + PAIR_GAP + cancel + BUTTON_GAP + BoxButton::primary(&run.words).width(ui);
    FILTER_BAR_PAD_X + key + PAIR_GAP + end + FILTER_BAR_PAD_X
}

/// `import.preview`, run with `params`, refused with `e`: a read of another file than the draft's
/// (or of the first file) says why under FILE, where the file was named. `true` when it did.
pub(crate) fn preview_refused(app: &mut DbeeApp, params: &Json, e: &EngineError) -> bool {
    let Some(id) = params.get("tab").and_then(Json::as_u64).map(TabId) else { return false };
    let Some(Tab::Import(tab)) = app.session.state().tab(id) else { return false };
    let Some(path) = params["path"].as_str() else { return false };
    if tab.draft.as_ref().is_some_and(|d| d.path == std::path::Path::new(path)) {
        return false;
    }
    app.view.imports.entry(id).or_default().file_error = Some(crate::app::notice_text(e));
    true
}

/// The end of an import the page ran (`table.import` with `tab`): done closes the page, brings the
/// table's tab back to the front when the page was there ([`back_to`]) and says what was imported;
/// a failure stays on the page as its band, with a notice when
/// the page is not the active tab; a cancel says nothing, unless its new table could not be
/// dropped again. `false` for an import no page ran.
pub(crate) fn ended(app: &mut DbeeApp, params: &Json, result: &Result<Json, EngineError>) -> bool {
    let Some(id) = params.get("tab").and_then(Json::as_u64).map(TabId) else { return false };
    let Some(Tab::Import(tab)) = app.session.state().tab(id).cloned() else { return false };
    let table = match &tab.into {
        ImportInto::Table(t) => t.clone(),
        // A new table: the name it was made with.
        ImportInto::NewTable { schema } => dbee_core::TableRef {
            schema: schema.clone(),
            name: result.as_ref().ok().and_then(|d| d["table"].as_str()).or(params["table"].as_str()).unwrap_or_default().to_owned(),
        },
    };
    let new = matches!(tab.into, ImportInto::NewTable { .. });
    match result {
        Ok(done) => {
            let from = app.view.imports.remove(&id).and_then(|p| p.from);
            let front = app.session.state().active == Some(id);
            let _ = app.start("tab.close", json!({ "tab": id.0 }), Origin::Menu);
            if front {
                back_to(app, from, tab.connection, &table);
            }
            let said = if new {
                let rows = count(done["rows"].as_u64().unwrap_or(0), "row", "rows");
                Words::from("Created ").name(format!("{}.{}", table.schema, table.name)).plain(format!(" with {rows}."))
            } else {
                imported(done, &table.name, params.get("sameKey").is_some())
            };
            app.post_afresh(crate::transfers::warned(Notice::new(Kind::Success, said), done));
        }
        Err(e) if e.code() == "cancelled" && e.data()["leftTable"].is_null() => {}
        Err(e) => {
            let reason = crate::app::reason(e);
            let page = app.view.imports.entry(id).or_default();
            page.failed = Some(failure(e));
            // Into a table: the matching made for the file as previewed is kept when the file
            // read again names its columns as before.
            if e.code() == "fileChanged"
                && !new
                && let Some(d) = tab.draft.as_deref()
            {
                page.rematch = Some((d.seq, d.file_columns.iter().map(|c| c.name.clone()).collect(), params["columns"].clone()));
            }
            // The file is no longer the one previewed: the page reads it again, its columns
            // matched, or suggested, again as for another delimiter, the band staying to say why
            // what the page shows changed.
            if e.code() == "fileChanged" {
                let mut again = params.clone();
                match_again(&mut again);
                if let Some(p) = again.as_object_mut() {
                    p.remove("stamp");
                    p.remove("sameKey");
                }
                let _ = app.start("import.preview", again, Origin::Menu);
            }
            // Elsewhere the engine's words say what is left: nothing, or a new table to drop by hand.
            if app.session.state().active != Some(id) {
                let text = Words::from("The import into ").name(table.name.as_str()).plain(format!(" failed. {}", reason.trim()));
                app.post_afresh(Notice::new(Kind::Error, text).stays());
            }
        }
    }
    true
}

/// After a finished import whose page was in front: the tab `from` (the one active before the page
/// opened) when it is still an open tab of `table` on `connection`, else the first open tab of
/// `table`, comes to the front (the engine has loaded those again); with none, `table` opens in a
/// tab of its own. Never a second tab of the table.
fn back_to(app: &mut DbeeApp, from: Option<TabId>, connection: ConnectionId, table: &dbee_core::TableRef) {
    let tabs: Vec<TabId> = app
        .session
        .state()
        .tabs
        .iter()
        .filter_map(|t| match t {
            Tab::Table(t) if t.connection == connection && t.table == *table => Some(t.id),
            _ => None,
        })
        .collect();
    match from.filter(|f| tabs.contains(f)).or_else(|| tabs.first().copied()) {
        Some(tab) => {
            let _ = app.start("tab.activate", json!({ "tab": tab.0 }), Origin::Menu);
        }
        None => {
            let _ = app.start("table.open", json!({ "schema": table.schema, "table": table.name, "connection": connection.0 }), Origin::Menu);
        }
    }
}

/// The band's words when a file read again because it changed since its preview names other
/// columns than before: the matching the page shows is not the one the user made.
const MATCHED_AGAIN: &str = "The file changed since it was previewed: its columns were matched again. Check them, then import.";

/// `params` for a preview that matches the file's columns to the table, or suggests a new
/// table's, afresh: without the matching, the new table's columns and its added id that the page
/// had for the file as it read before.
fn match_again(params: &mut Json) {
    if let Some(p) = params.as_object_mut() {
        for key in ["columns", "newColumns", "addId"] {
            p.remove(key);
        }
    }
}

/// The band's heading over a failed import that stored nothing (the engine's `outcome:
/// "rolledBack"`).
const NOTHING_IMPORTED: &str = "Nothing was imported";
/// The band's heading over a failed import whose rows may or may not be stored (`outcome:
/// "unknown"`): the engine's words under it say so, the heading claims nothing.
const DID_NOT_FINISH: &str = "The import did not finish";
/// The band's heading over a failure that gives no `outcome` (a refusal, a bug): it claims
/// nothing about the rows.
const IMPORT_FAILED: &str = "The import failed";

/// The band's heading and words for the failed import `e`, by the engine's `outcome`: under
/// [`NOTHING_IMPORTED`] the engine's words without their own closing `Nothing was imported.`
/// ([`said_once`]); under [`DID_NOT_FINISH`] and [`IMPORT_FAILED`] the engine's words whole.
fn failure(e: &EngineError) -> (&'static str, String) {
    let reason = crate::app::reason(e);
    match e.data()["outcome"].as_str() {
        Some("rolledBack") => (NOTHING_IMPORTED, said_once(&reason)),
        Some("unknown") => (DID_NOT_FINISH, reason.trim().to_owned()),
        _ => (IMPORT_FAILED, reason.trim().to_owned()),
    }
}

/// The engine's words for a failed import under the band [`NOTHING_IMPORTED`], without their
/// own closing `Nothing was imported.` (or `; nothing was imported.`): the heading says it.
fn said_once(message: &str) -> String {
    let m = message.trim_end();
    if let Some(rest) = m.strip_suffix(" Nothing was imported.") {
        rest.to_owned()
    } else if let Some(rest) = m.strip_suffix("; nothing was imported.") {
        format!("{rest}.")
    } else {
        m.to_owned()
    }
}

/// `Imported 1,204 rows into prices: 1,180 added, 24 updated.`, the rows written (the engine's
/// `rows` counts the skipped too) and each count the engine gives; without a key (`keyed` false)
/// `Imported 1,204 rows into prices.`
fn imported(done: &Json, table: &str, keyed: bool) -> Words {
    let n = |k: &str| done[k].as_u64().unwrap_or(0);
    let written = if keyed { n("inserted").saturating_add(n("updated")) } else { n("rows") };
    let head = Words::from(format!("Imported {} into ", count(written, "row", "rows"))).name(table);
    if !keyed {
        return head.plain(".");
    }
    let parts: Vec<String> = [("inserted", "added"), ("updated", "updated"), ("skipped", "skipped, already there")]
        .into_iter()
        .filter(|(key, _)| n(key) > 0)
        .map(|(key, word)| format!("{} {word}", thousands(n(key))))
        .collect();
    if parts.is_empty() { head.plain(".") } else { head.plain(format!(": {}.", parts.join(", "))) }
}

/// CANCEL's hover while the import commits.
const COMMITTING: &str = "Nearly done: the import is being committed.";

/// What IMPORT says and the page's state: `ready`, `running` (`Importing 41%`, or the rows so far
/// when the total is not known), `committing` or `stopping`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Run {
    pub words: String,
    pub state: &'static str,
}

impl Run {
    fn of(t: Option<&dbee_engine::transfers::Transfer>) -> Run {
        let Some(t) = t else { return Run { words: "Import".into(), state: "ready" } };
        let p = &t.progress;
        let rows = p.rows.load(std::sync::atomic::Ordering::Relaxed);
        Run::said(p.share(), rows, !t.cancellable(), t.stopping())
    }

    /// From the transfer's share (0 to 1), rows so far, and whether it commits or stops.
    fn said(share: Option<f64>, rows: u64, committing: bool, stopping: bool) -> Run {
        if stopping {
            return Run { words: "Importing".into(), state: "stopping" };
        }
        if committing {
            return Run { words: "Committing".into(), state: "committing" };
        }
        let words = match share {
            Some(s) if s.is_finite() => format!("Importing {}%", (s.clamp(0.0, 1.0) * 100.0).floor() as u32),
            _ if rows > 0 => format!("Importing {}", thousands(rows)),
            _ => "Importing".to_owned(),
        };
        Run { words, state: "running" }
    }
}

/// `` `id` `` or `` `order_id, line` ``.
fn backticked(cols: &str) -> String {
    format!("`{cols}`")
}

fn grid_part(ui: &mut egui::Ui, id: TabId, draft: &ImportDraft, said: &Said, busy: bool, tags: &mut Tags, asked: &mut Vec<Asked>) {
    let t = theme::tokens(ui.ctx());
    let widths: Vec<f32> = said
        .from
        .iter()
        .enumerate()
        .map(|(c, f)| {
            let mark = if f.key { Icon::Key.size().x + GRID_HEADER_GAP } else { 0.0 };
            let head = mark + ui.painter().layout_job(Text::Header.job(&format!("{}  {}", f.table, f.type_label), t.text)).size().x;
            let cells = draft
                .rows
                .iter()
                .take(20)
                .filter_map(|r| said.from.get(c).and_then(|f| r.get(f.cell)).cloned().flatten())
                .map(|v| ui.painter().layout_job(Text::Data.job(&v, t.text)).size().x)
                .fold(0.0, f32::max);
            (head.max(cells) + 24.0).clamp(COLUMN_MIN_W, 320.0)
        })
        .collect();
    // The room left above the bottom bar, however little: a short page scrolls the grid in it.
    let room = ui.available_rect_before_wrap().height().max(0.0);
    let shown = ScrollArea::both().id_salt(("import-grid-scroll", id.0)).auto_shrink([false, false]).min_scrolled_height(0.0).max_height(room).show(
        ui,
        |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let total: f32 = GUTTER_W + widths.iter().sum::<f32>();
            // The FROM row; a new table has none: its COLUMNS are its matching.
            if draft.new_table.is_none() {
                let (row, _) = ui.allocate_exact_size(vec2(total, FROM_ROW_H), Sense::hover());
                ui.painter().rect_filled(row, 0.0, t.card);
                ui.painter().hline(row.x_range(), row.bottom() - 0.5, egui::Stroke::new(1.0, t.line));
                let label = ui.painter().layout_job(Text::Label.job("From", t.text_muted));
                ui.painter().galley(pos2(row.left() + 12.0, row.center().y - label.size().y / 2.0), label, t.text_muted);
                let mut x = row.left() + GUTTER_W;
                for (n, (f, w)) in said.from.iter().zip(&widths).enumerate() {
                    let cell = Rect::from_min_size(pos2(x + 4.0, row.top()), vec2(w - 8.0, FROM_ROW_H));
                    let mut child = ui.new_child(UiBuilder::new().max_rect(cell).layout(Layout::left_to_right(Align::Center)));
                    from_dropdown(&mut child, (id, n), f, draft, said, busy, tags, asked);
                    x += w;
                }
            }
            // The header: name and type, the key's mark.
            let (head, _) = ui.allocate_exact_size(vec2(total, GRID_HEADER_H), Sense::hover());
            ui.painter().rect_filled(head, 0.0, t.fill);
            ui.painter().hline(head.x_range(), head.bottom() - 0.5, egui::Stroke::new(1.0, t.line));
            let mut x = head.left() + GUTTER_W;
            for (f, w) in said.from.iter().zip(&widths) {
                let cell = Rect::from_min_size(pos2(x, head.top()), vec2(*w, GRID_HEADER_H));
                let p = ui.painter().with_clip_rect(ui.clip_rect().intersect(cell));
                let mut left = x + GRID_CELL_PAD_X;
                // The key column's mark: the key icon, as the table tab's header has it.
                if f.key {
                    Icon::Key.paint(&p, pos2(left + Icon::Key.size().x / 2.0, head.center().y), t.key);
                    left += Icon::Key.size().x + GRID_HEADER_GAP;
                }
                let job = Words::from("").name(f.table.as_str()).plain(format!("  {}", f.type_label));
                let g = ui.painter().layout_job(job.small_job(t.text));
                p.galley(pos2(left, head.center().y - g.size().y / 2.0), g, t.text);
                x += w;
            }
            // The rows as they will be stored.
            let faded = if busy { 0.5 } else { 1.0 };
            for (r, values) in draft.rows.iter().enumerate() {
                let (line, _) = ui.allocate_exact_size(vec2(total, ROW_H), Sense::hover());
                ui.painter().hline(line.x_range(), line.bottom() - 0.5, egui::Stroke::new(1.0, t.line));
                let n = ui.painter().layout_job(Text::Data.job(&(r + 1).to_string(), t.text_faint));
                ui.painter().galley(pos2(line.left() + GUTTER_W - 8.0 - n.size().x, line.center().y - n.size().y / 2.0), n, t.text_faint);
                let mut x = line.left() + GUTTER_W;
                for (c, w) in widths.iter().enumerate() {
                    let cell = Rect::from_min_size(pos2(x, line.top()), vec2(*w, ROW_H));
                    let failed = said.failed == Some((r, c));
                    let generated = said.from.get(c).is_some_and(|f| f.generated);
                    let value = said.from.get(c).and_then(|f| values.get(f.cell)).cloned().flatten();
                    let from_file = said.from.get(c).is_some_and(|f| f.index.is_some());
                    let (text, colour) = match (&value, from_file, generated) {
                        (Some(v), _, _) => (v.clone(), t.text),
                        (None, _, true) => ("generated".to_owned(), t.text_faint),
                        (None, true, _) => ("NULL".to_owned(), t.text_faint),
                        (None, false, _) => ("default".to_owned(), t.text_faint),
                    };
                    if failed {
                        ui.painter().rect_filled(cell.shrink(1.0), 0.0, t.deleted);
                        ui.painter().rect_stroke(cell.shrink(1.0), 0.0, egui::Stroke::new(1.0, t.danger), egui::StrokeKind::Inside);
                    }
                    let g = ui.painter().layout_job(Text::Data.job(&text, colour.gamma_multiply(faded)));
                    ui.painter().with_clip_rect(cell.shrink2(vec2(8.0, 0.0))).galley(
                        pos2(cell.left() + 8.0, cell.center().y - g.size().y / 2.0),
                        g,
                        colour,
                    );
                    let resp = ui.interact(cell, egui::Id::new(("import-cell", id.0, r, c)), Sense::hover());
                    tags.tag_value(&format!("import-cell-{r}-{c}"), &resp, json!({ "text": value, "failed": failed }));
                    x += w;
                }
            }
        },
    );
    // Tagged as the scroll area was drawn, so a grid that took more room than it was given shows.
    let r = ui.interact(shown.inner_rect, egui::Id::new(("import-grid", id.0)), Sense::hover());
    tags.tag_value("import-grid", &r, json!({ "rows": draft.rows.len(), "columns": said.from.len(), "dimmed": busy }));
}

#[allow(clippy::too_many_arguments)]
fn from_dropdown(
    ui: &mut egui::Ui,
    (id, n): (TabId, usize),
    f: &From,
    draft: &ImportDraft,
    said: &Said,
    busy: bool,
    tags: &mut Tags,
    asked: &mut Vec<Asked>,
) {
    // By the table column's place, so no name can make two ids alike.
    let tag = format!("import-from-{n}");
    let mut value = json!({
        "table": f.table, "from": if f.generated || f.index.is_none() { Json::Null } else { json!(f.words) }, "index": f.index,
        "generated": f.generated, "needsValue": f.needs_value,
    });
    if f.twice_in_file {
        value["twiceInFile"] = json!(true);
    }
    if f.generated {
        let r = ui.add_enabled_ui(false, |ui| Dropdown::new(("import-from", id.0, f.table.as_str()), "generated").muted(true).show(ui, |_| ())).inner;
        let r = r.response.hint_disabled(format!("`{}` is worked out by the database.", f.table));
        tags.tag_value(&tag, &r, value);
        return;
    }
    let mut chosen: Option<Option<usize>> = None;
    let used_by = |i: usize| said.from.iter().filter(|o| o.table != f.table && o.index == Some(i)).map(|o| o.table.clone()).collect::<Vec<_>>();
    let shown = ui
        .add_enabled_ui(!busy, |ui| {
            Dropdown::new(("import-from", id.0, f.table.as_str()), &f.words)
                .muted(f.index.is_none())
                .error(f.needs_value || f.twice_in_file)
                .list_height(320.0)
                .show(ui, |ui| {
                    for fc in &draft.file_columns {
                        let others = used_by(fc.index);
                        let mut words = fc.name.clone();
                        if let Some(ex) = &fc.example {
                            words = format!("{words}   {ex}");
                        }
                        if !others.is_empty() {
                            words = format!("{words}   → {}", others.join(", "));
                        }
                        let r = ui.add(Item::new(&words).choice(Some(f.index == Some(fc.index))));
                        tags.tag_value(&format!("{tag}-file-{}", fc.index), &r, fc.name.as_str());
                        if r.clicked() {
                            chosen = Some(Some(fc.index));
                            ui.close();
                        }
                    }
                    ui.separator();
                    let r = ui.add_enabled(!f.no_default, Item::new("default").choice(Some(f.index.is_none())));
                    let r = if f.no_default { r.hint_disabled(format!("`{}` has no default and can't be empty.", f.table)) } else { r };
                    tags.tag_value(&format!("{tag}-default"), &r, "default");
                    if r.clicked() {
                        chosen = Some(None);
                        ui.close();
                    }
                })
        })
        .inner;
    // Named for the table column it feeds, not only the file column it shows.
    let feeds = format!("{} from {}", f.table, f.words);
    shown.response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, shown.response.enabled(), &feeds));
    tags.tag_value(&tag, &shown.response, value);
    if let Some(to) = chosen.filter(|to| *to != f.index) {
        let mut p = read_as(draft);
        p["tab"] = json!(id.0);
        p["path"] = json!(draft.path);
        p["columns"] = columns(said, Some((&f.table, to)));
        asked.push(Asked::Preview(p));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A draft of `prices.csv` into table `prices` (four columns matched by name, `currency` by
    /// its default, `note` not imported), as `document.inspect` shows it.
    fn canned() -> Json {
        let col = |name: &str, ty: &str, key: bool, not_null: bool, has_default: bool| json!({ "name": name, "typeLabel": ty, "notNull": not_null, "hasDefault": has_default, "generated": false, "key": key });
        let by_name = json!([{ "table": "id", "from": 0 }, { "table": "product", "from": 1 }, { "table": "price", "from": 2 },
                             { "table": "valid_from", "from": 3 }, { "table": "currency", "from": null }]);
        json!({
            "seq": 1, "path": "/home/me/prices.csv", "bytes": 142, "format": "csv",
            "detected": { "delimiter": ";", "decimal": "comma", "dates": "dmy", "datesAmbiguous": false, "bom": false },
            "used": { "delimiter": ";", "decimal": "comma", "dates": "dmy", "datesAmbiguous": false, "bom": false },
            "fileColumns": [{ "index": 0, "name": "id", "example": "1" }, { "index": 1, "name": "product", "example": "Coffee" },
                            { "index": 2, "name": "price", "example": "3,50" }, { "index": 3, "name": "valid_from", "example": "01.03.2026" },
                            { "index": 4, "name": "note", "example": "house blend" }],
            "tableColumns": [col("id", "integer", true, true, false), col("product", "text", false, false, false),
                             col("price", "numeric(10,2)", false, false, false), col("valid_from", "date", false, false, false),
                             col("currency", "char(3)", false, true, true)],
            "byName": by_name, "applied": by_name, "unused": [4], "needsValue": [],
            "scan": { "records": 3, "complete": true, "problems": [] }, "key": ["id"], "sameKey": "stop",
            "rows": [["1", "Coffee", "3.50", "2026-03-01", null], ["2", "Tea", "2.80", "2026-03-15", null], ["3", "Cocoa", "3.10", "2026-04-02", null]]
        })
    }

    fn draft(j: Json) -> ImportDraft {
        serde_json::from_value(j).unwrap()
    }

    #[test]
    fn the_name_match_reads_as_the_draft_says() {
        let s = said(&draft(canned()));
        assert_eq!(s.facts, "3 rows  5 columns");
        let words: Vec<&str> = s.from.iter().map(|f| f.words.as_str()).collect();
        assert_eq!(words, ["id", "product", "price", "valid_from", "default"]);
        assert_eq!(s.note, Some(("Not imported: `note`.".to_owned(), false)));
        assert!(!s.match_by_name);
        assert_eq!(s.key, KeyLine::Choose("id".into()));
        assert_eq!((s.off, s.band, s.failed), (None, None, None));
        assert_eq!(s.rows, "3 rows");
    }

    /// A column that needs a value is said in danger and stops IMPORT with the same words; two
    /// are named together.
    #[test]
    fn a_column_that_needs_a_value_stops_the_import() {
        let mut j = canned();
        j["needsValue"] = json!(["currency"]);
        let s = said(&draft(j.clone()));
        let words = "`currency` needs a value: choose its column from the file.";
        assert_eq!(s.note, Some((words.to_owned(), true)));
        assert_eq!(s.off.as_deref(), Some(words));
        assert!(s.from[4].needs_value);
        j["needsValue"] = json!(["sku", "currency"]);
        assert_eq!(said(&draft(j)).off.as_deref(), Some("`sku` and `currency` need a value: choose their columns from the file."));
    }

    /// A value the preview can't store: the band with the engine's words, the cell, IMPORT off; a
    /// row past the preview is named without a cell.
    #[test]
    fn a_problem_gives_the_band_and_the_cell() {
        let mut j = canned();
        j["scan"]["problems"] = json!([{ "row": 2, "line": 3, "column": "price", "message": "\"2,8x\" is not a number" }]);
        let s = said(&draft(j.clone()));
        assert_eq!(s.band, Some(("Row 2 can't be stored".to_owned(), "price: \"2,8x\" is not a number".to_owned())));
        assert_eq!(s.failed, Some((1, 2)));
        assert_eq!(s.off.as_deref(), Some("Row 2 can't be stored."));
        j["scan"]["problems"] = json!([{ "row": 412, "column": "valid_from", "message": "31.02.2026 isn't a date" },
                                       { "row": 500, "column": "price", "message": "x" }]);
        let s = said(&draft(j));
        assert_eq!(s.band, Some(("Row 412 can't be read".to_owned(), "valid_from: 31.02.2026 isn't a date, and 1 more".to_owned())));
        assert_eq!(s.failed, None);
    }

    /// The key left without a source: every row is added, no choice asked; no key at all says so.
    #[test]
    fn the_key_without_a_source_replaces_the_same_key_choice() {
        let mut j = canned();
        j["applied"][0]["from"] = Json::Null;
        let s = said(&draft(j.clone()));
        assert_eq!(s.key, KeyLine::Line("`id` isn't in the file: every row is added.".into()));
        assert!(s.match_by_name, "differs from the name match");
        j["key"] = Json::Null;
        assert_eq!(said(&draft(j)).key, KeyLine::Line("No key: every row is added.".into()));
    }

    /// A change sends every table column with its file column's index; one file column may feed
    /// two table columns.
    #[test]
    fn a_change_sends_the_whole_matching_by_index() {
        let s = said(&draft(canned()));
        assert_eq!(
            columns(&s, Some(("currency", Some(2)))),
            json!([{ "table": "id", "from": 0 }, { "table": "product", "from": 1 }, { "table": "price", "from": 2 },
                   { "table": "valid_from", "from": 3 }, { "table": "currency", "from": 2 }])
        );
        assert_eq!(columns(&s, Some(("id", None)))[0], json!({ "table": "id", "from": null }));
    }

    /// Not UTF-8: the note line names the file and the line, IMPORT asks for the encoding.
    #[test]
    fn a_file_not_in_utf8_asks_for_its_encoding() {
        let mut j = canned();
        j["encoding"] = json!({ "notUtf8": { "line": 3, "byte": 17 } });
        let s = said(&draft(j));
        assert_eq!(s.note, Some(("`prices.csv` isn't UTF-8 (line 3): choose its encoding.".to_owned(), true)));
        assert_eq!(s.off.as_deref(), Some("Choose the file's encoding."));
    }

    /// Not UTF-8 in the header line: no file column was read, so a column that needs a value
    /// cannot take one yet; the note asks for the encoding, not for a column.
    #[test]
    fn a_header_not_in_utf8_asks_for_the_encoding_before_any_column() {
        let mut j = canned();
        j["encoding"] = json!({ "notUtf8": { "line": 1, "byte": 8 } });
        j["fileColumns"] = json!([]);
        j["applied"] = json!([]);
        j["needsValue"] = json!(["product"]);
        let s = said(&draft(j));
        assert_eq!(s.note, Some(("`prices.csv` isn't UTF-8 (line 1): choose its encoding.".to_owned(), true)));
        assert_eq!(s.off.as_deref(), Some("Choose the file's encoding."));
    }

    /// The encoding a preview read the file with goes into the next preview and the import; a
    /// file read as UTF-8, or not UTF-8 with nothing chosen, sends none, so dbee detects it.
    #[test]
    fn the_encoding_read_with_is_asked_again() {
        let mut j = canned();
        j["encoding"] = json!("windows1257");
        assert_eq!(read_as(&draft(j.clone()))["encoding"], json!("windows-1257"));
        j["encoding"] = json!("utf16");
        assert_eq!(read_as(&draft(j.clone()))["encoding"], json!("utf-16"));
        j["encoding"] = json!("utf16le");
        assert_eq!(read_as(&draft(j.clone()))["encoding"], json!("utf-16le"));
        j["encoding"] = json!("utf16be");
        assert_eq!(read_as(&draft(j.clone()))["encoding"], json!("utf-16be"));
        for e in [json!("utf8"), json!("utf8Bom"), json!({ "notUtf8": { "line": 3, "byte": 17 } })] {
            j["encoding"] = e.clone();
            assert!(read_as(&draft(j.clone())).get("encoding").is_none(), "{e}");
        }
        assert!(!shows_encoding(&EncodingFound::Utf8) && !shows_encoding(&EncodingFound::Utf8Bom));
        assert!(shows_encoding(&EncodingFound::Windows1252) && shows_encoding(&EncodingFound::NotUtf8 { line: 1, byte: 1, cut: None }));
    }

    /// The note line and the key line draw their names in the data face, without the backticks.
    #[test]
    fn a_line_draws_its_names_without_backticks() {
        assert_eq!(line_words("Not imported: `note`."), Words::from("Not imported: ").name("note").plain("."));
        assert_eq!(line_words("`id` isn't in the file: every row is added.").to_string(), "id isn't in the file: every row is added.");
        assert_eq!(line_words("No key: every row is added."), Words::from("No key: every row is added."));
    }

    /// The read-as pairs share a line while they fit and wrap whole when they don't.
    #[test]
    fn the_read_as_pairs_wrap_whole() {
        let w = [200.0, 210.0, 260.0];
        assert_eq!(read_as_lines(&w, 1000.0), [vec![0, 1, 2]]);
        assert_eq!(read_as_lines(&w, 500.0), [vec![0, 1], vec![2]]);
        assert_eq!(read_as_lines(&w, 356.0), [vec![0], vec![1], vec![2]]);
        assert_eq!(read_as_lines(&w, 100.0), [vec![0], vec![1], vec![2]], "too wide: a line each");
        assert_eq!(read_as_lines(&w[1..], 500.0), [vec![0, 1]], "JSON: no delimiter");
    }

    /// A running import's IMPORT says its share, else its rows, then COMMITTING; STOPPING wins.
    #[test]
    fn a_running_import_says_how_far_it_is() {
        assert_eq!(Run::said(Some(0.414), 0, false, false), Run { words: "Importing 41%".into(), state: "running" });
        assert_eq!(Run::said(None, 12400, false, false).words, "Importing 12,400");
        assert_eq!(Run::said(None, 0, false, false).words, "Importing");
        assert_eq!(Run::said(Some(1.0), 3, true, false), Run { words: "Committing".into(), state: "committing" });
        assert_eq!(Run::said(Some(0.5), 3, false, true).state, "stopping");
        assert_eq!(Run::of(None), Run { words: "Import".into(), state: "ready" });
    }

    /// What a done import says: rows, then added and what the same-key answer did; no key, rows only.
    #[test]
    fn a_done_import_says_what_it_did() {
        let done = json!({ "rows": 1204, "inserted": 1180, "updated": 24, "skipped": 0 });
        assert_eq!(imported(&done, "prices", true).to_string(), "Imported 1,204 rows into prices: 1,180 added, 24 updated.");
        assert_eq!(imported(&done, "prices", false), Words::from("Imported 1,204 rows into ").name("prices").plain("."));
        // `rows` counts the rows skipped too: only what was written is said imported.
        let one = json!({ "rows": 1, "inserted": 0, "updated": 0, "skipped": 1 });
        assert_eq!(imported(&one, "prices", true).to_string(), "Imported 0 rows into prices: 1 skipped, already there.");
        let mixed = json!({ "rows": 5, "inserted": 2, "updated": 1, "skipped": 2 });
        assert_eq!(imported(&mixed, "prices", true).to_string(), "Imported 3 rows into prices: 2 added, 1 updated, 2 skipped, already there.");
    }

    /// A failure's words drop their own `Nothing was imported.`, which the band's heading says.
    #[test]
    fn a_failure_says_nothing_was_imported_once() {
        assert_eq!(said_once("Row 2: s.t already has a row with id 2. Nothing was imported."), "Row 2: s.t already has a row with id 2.");
        assert_eq!(said_once("The connection was lost at row 812; nothing was imported."), "The connection was lost at row 812.");
        assert_eq!(said_once("Row 2: an earlier row has id 7 too. No table was made."), "Row 2: an earlier row has id 7 too. No table was made.");
    }

    /// The band's heading says nothing was imported only when the engine's `outcome` says the
    /// import rolled back; when it may have stored rows (`unknown`) or gives no outcome, the
    /// heading claims nothing and the engine's words stand whole.
    #[test]
    fn the_band_says_nothing_was_imported_only_for_a_rollback() {
        let db = |message: &str, data: Json| EngineError::Db { code: "server", message: message.into(), data };
        let rolled = db("Row 2: s.t already has a row with id 2. Nothing was imported.", json!({ "outcome": "rolledBack" }));
        assert_eq!(failure(&rolled), ("Nothing was imported", "Row 2: s.t already has a row with id 2.".to_owned()));
        let lost = "The connection failed while the import into app.notes was committing (connection lost): the rows may or may not be \
                    stored. Look at app.notes before importing again.";
        let unknown = db(lost, json!({ "outcome": "unknown", "leftTable": { "schema": "app", "name": "notes" } }));
        assert_eq!(failure(&unknown), ("The import did not finish", lost.to_owned()));
        let refused = EngineError::BadParams { id: "table.import".into(), msg: "app.v is a view: rows cannot be imported into it.".into() };
        assert_eq!(failure(&refused), ("The import failed", "app.v is a view: rows cannot be imported into it.".to_owned()));
        let bare = db("Row 2: s.t already has a row with id 2. Nothing was imported.", json!({}));
        assert_eq!(failure(&bare), ("The import failed", "Row 2: s.t already has a row with id 2. Nothing was imported.".to_owned()));
    }

    /// A cancel whose new table could not be dropped again (`leftTable`) stays on the page as its
    /// band, in the engine's words; a cancel that left nothing says nothing.
    #[test]
    fn a_cancel_that_left_its_new_table_says_so() {
        let home = dbee_testkit::temp_home(None, None);
        let options = dbee_engine::SessionOptions { config_dir: Some(home.home.join("config")), drivers: dbee_drivers::all(), ..Default::default() };
        let mut app = DbeeApp::new(dbee_engine::Session::new(options).unwrap(), None);
        let file = Some(home.home.join("new.sqlite"));
        let config = dbee_config::ConnectionConfig { name: "New".into(), kind: dbee_config::DbKind::Sqlite, file, ..Default::default() };
        app.session.run_blocking("connection.open", json!({ "config": config, "createFile": true }), std::time::Duration::from_secs(30)).unwrap();
        let Ok(dbee_engine::Outcome::Done(page)) = app.run("schema.importNewTable", json!({ "dialog": true })) else { panic!("the page") };
        let (id, params) = (TabId(page["tab"].as_u64().unwrap()), json!({ "tab": page["tab"], "table": "prices" }));
        let said = "Cancelled; nothing was written or changed. The new table main.prices could not be dropped again (locked): drop it by hand.";
        let cancelled = |data: Json| -> Result<Json, EngineError> { Err(EngineError::Db { code: "cancelled", message: said.into(), data }) };
        assert!(ended(&mut app, &params, &cancelled(json!({ "outcome": "rolledBack" }))));
        assert_eq!(app.view.imports.get(&id).and_then(|p| p.failed.clone()), None, "a cancel says nothing");
        let left = json!({ "outcome": "rolledBack", "leftTable": { "schema": "main", "name": "prices" } });
        assert!(ended(&mut app, &params, &cancelled(left)));
        assert_eq!(app.view.imports.get(&id).and_then(|p| p.failed.clone()), Some(("Nothing was imported", said.to_owned())), "the band");
    }

    /// The scan stopped before the end: the rows are not counted; past the preview, the bottom
    /// bar says how many show.
    #[test]
    fn the_rows_facts_follow_the_scan() {
        let mut j = canned();
        j["scan"] = json!({ "records": 1204, "complete": true, "problems": [] });
        assert_eq!(said(&draft(j.clone())).rows, "First 3 of 1,204 rows");
        j["scan"]["complete"] = json!(false);
        let s = said(&draft(j));
        assert_eq!((s.facts.as_str(), s.rows.as_str()), ("5 columns", "First 3 rows"));
    }

    /// A problem without a column is the row's as read, also for a row the preview shows: the
    /// band names the row and the file's line, and no cell is marked.
    #[test]
    fn a_problem_without_a_column_is_read_not_stored() {
        let mut j = canned();
        j["scan"]["problems"] = json!([{ "row": 1, "line": 2, "message": "the row has 3 fields, where the header has 2" }]);
        let s = said(&draft(j));
        assert_eq!(s.band, Some(("Row 1 can't be read".to_owned(), "Line 2 of the file: the row has 3 fields, where the header has 2".to_owned())));
        assert_eq!(s.failed, None);
    }
}
