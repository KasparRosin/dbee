//! The window's side of the exports and imports: the words their entries say when they are off,
//! shared by the File menu, the tree's right-click menus and the
//! bar buttons.
//!
//! The engine says why a command can't run in short codes (`read-only connection`, `an export is
//! running`); the export and import entries say it in plain sentences, on hover only ([`words`]). The File menu's
//! Export Table… and Import into Table… act on the active table tab, which the engine's `enabled`
//! does not ask for (a call naming `schema` and `table` needs none), so the window greys them
//! itself without one ([`file_menu`]).
//!
//! The footer shows the active connection's transfer from `State::transfers` ([`activity`]): its
//! share (`12 OF 48` when items are counted, else `41%`), its object or step, its timer and CANCEL,
//! once it has run 300 ms.
//!
//! An export's job that ends says how in a notice ([`ended`]): `Exported 48,210 rows
//! to orders.csv` with OPEN FOLDER (`ui.showInFolder`), for 8 s; a failure `The export failed: …
//! No file was written.`, until closed, or with the files of several tables written before it,
//! the engine's words that name them; a cancel nothing, unless it came after such files: then
//! the engine's sentence that names them, with OPEN FOLDER. A database import's says what it
//! imported, or why it failed and what was not changed.

use dbee_engine::cmd::query::NO_RESULT;
use dbee_engine::cmd::{LOST, NOT_CONNECTED, READ_ONLY};
use std::sync::atomic::Ordering;
use std::time::Duration;

use dbee_engine::transfers::{EXPORT_RUNNING, IMPORT_RUNNING, Step, Transfer};
use dbee_engine::{CommandInfo, EngineError, Json, State, Tab, Which};
use serde_json::json;

use crate::app::{Notice, sentence};
use crate::components::status::{self, Activity, Share};
use crate::components::table_bars::Cell;
use crate::components::toast::Kind;
use crate::theme::Words;
use crate::tree::thousands;

/// Why Export Table… and Import into Table… are off without a table tab.
pub(crate) const OPEN_TABLE_FIRST: &str = "Open a table first.";

/// Why File ▸ Export Tables… is off without a schema selected in the tree.
pub(crate) const SELECT_A_SCHEMA_FIRST: &str = "Select a schema or a table in the tree first.";

/// The commands of the export and import entries (menus and right-click), whose reasons [`words`] says.
pub const ENTRIES: &[&str] =
    &["table.export", "table.import", "schema.exportTables", "schema.importNewTable", "query.export", "database.export", "database.import"];

/// Why a query result's export is off while its query runs: the result bar's EXPORT and Query ▸
/// Export Result… alike.
pub(crate) const WAIT_FOR_THE_QUERY: &str = "Wait for the query to finish.";

/// The commands that act on the active table tab from the File menu.
const ON_TABLE_TAB: &[&str] = &["table.export", "table.import"];

/// An engine reason in plain words: `read-only connection` → `This connection is read-only.`,
/// `an export is running` → `An export is already running.`; a reason it doesn't know, as a sentence.
pub fn words(reason: &str) -> String {
    match reason {
        READ_ONLY => "This connection is read-only.".into(),
        EXPORT_RUNNING => "An export is already running.".into(),
        IMPORT_RUNNING => "An import is already running.".into(),
        NOT_CONNECTED => "Not connected.".into(),
        NO_RESULT => "Run the query first.".into(),
        LOST => "The connection is lost: reconnect first.".into(),
        other => sentence(other),
    }
}

/// The menus' export and import entries as the window shows them: each reason in plain words; Export Table… and
/// Import into Table… off with [`OPEN_TABLE_FIRST`] while no table tab is active, Import into
/// Table… with [`no_rows_into`] on a view's or a foreign table's tab, Export Result… with
/// [`WAIT_FOR_THE_QUERY`] while the active query tab runs, as the result bar's EXPORT, and Export
/// Tables… with [`SELECT_A_SCHEMA_FIRST`] while the tree has no schema selected (an engine reason,
/// such as no connection, comes first).
pub(crate) fn file_menu(state: &State, schema_selected: bool, commands: &mut [CommandInfo]) {
    let table_tab = matches!(state.active_tab(), Some(Tab::Table(_)));
    let query_runs = matches!(state.active_tab(), Some(Tab::Query(q)) if q.running.is_some());
    for c in commands.iter_mut().filter(|c| ENTRIES.contains(&c.id)) {
        if c.enabled && !table_tab && ON_TABLE_TAB.contains(&c.id) {
            c.enabled = false;
            c.disabled_reason = Some(OPEN_TABLE_FIRST.into());
        } else if let Some(why) = no_rows_into(state).filter(|_| c.enabled && c.id == "table.import") {
            c.enabled = false;
            c.disabled_reason = Some(why);
        } else if c.enabled && query_runs && c.id == "query.export" {
            c.enabled = false;
            c.disabled_reason = Some(WAIT_FOR_THE_QUERY.into());
        } else if c.enabled && !schema_selected && c.id == "schema.exportTables" {
            c.enabled = false;
            c.disabled_reason = Some(SELECT_A_SCHEMA_FIRST.into());
        } else if let Some(why) = c.disabled_reason.take() {
            c.disabled_reason = Some(words(&why));
        }
    }
}

/// Why rows cannot be imported into `info`, as the engine says it, ended as a sentence with the
/// name as written: `order_totals is a view.`. `None` for a table.
pub(crate) fn no_rows(info: &dbee_core::TableInfo) -> Option<String> {
    dbee_engine::cmd::import::import_refused(info).map(|why| format!("{why}."))
}

/// [`no_rows`] of the active tab's relation; `None` on a table's tab and on any other.
pub(crate) fn no_rows_into(state: &State) -> Option<String> {
    let Some(Tab::Table(t)) = state.active_tab() else { return None };
    no_rows(state.connection(Which::Id(t.connection))?.catalog.table(&t.table)?)
}

/// A database export's database and the tool it runs, as its hover names them:
/// `shop`, `pg_dump 18.7`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Whole {
    pub database: String,
    pub tool: Option<String>,
}

/// What [`Whole`] `t` is, when it exports a whole database: its database (the connection's when
/// the transfer names none) and the tool the connection's `ToolState` chose (none on SQLite).
pub(crate) fn whole(state: &State, t: &Transfer) -> Option<Whole> {
    let dbee_engine::transfers::TransferFrom::Database(named) = &t.from else { return None };
    if t.kind != dbee_engine::transfers::TransferKind::DatabaseExport {
        return None;
    }
    let connection = state.connection(dbee_engine::Which::Id(t.connection));
    let database = named.clone().or_else(|| connection.map(|c| c.config.database.clone())).unwrap_or_default();
    let chosen = state.tools.iter().find(|(c, _)| *c == t.connection).and_then(|(_, tool)| tool.chosen.as_ref());
    Some(Whole { database, tool: chosen.map(|c| format!("{} {}", c.tool, c.version)) })
}

/// A running transfer as one frame reads it ([`Snapshot::of`]): the plain values the footer and a
/// bar's EXPORT cell show, so each of their states can be built without a running job.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Snapshot {
    pub job: dbee_engine::JobId,
    /// An export of either kind (`export.cancel` stops it), else an import.
    pub export: bool,
    /// The name of the file written or read; empty when there is none.
    pub file: String,
    /// The database a database import goes into, when it names one.
    pub into: Option<String>,
    pub rows: u64,
    /// The rows in all, when known.
    pub total: Option<u64>,
    pub items_done: u64,
    /// The items (tables) in all, when counted.
    pub items_total: Option<u64>,
    /// How far it is, 0 to 1, when a total is known.
    pub share: Option<f64>,
    pub object: Option<String>,
    pub step: Option<Step>,
    /// A cancel was asked for and it has not ended yet.
    pub stopping: bool,
}

impl Snapshot {
    pub(crate) fn of(t: &Transfer) -> Snapshot {
        let p = &t.progress;
        let (object, step) = p.words();
        let export = t.kind.is_export();
        let into = match &t.from {
            dbee_engine::transfers::TransferFrom::Database(Some(d)) if !export && !d.is_empty() => Some(d.clone()),
            _ => None,
        };
        Snapshot {
            job: t.job,
            export,
            file: t.file.as_ref().and_then(|f| f.file_name()).map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
            into,
            rows: p.rows.load(Ordering::Relaxed),
            total: p.total(),
            items_done: p.items_done.load(Ordering::Relaxed),
            items_total: p.items_total(),
            share: p.share(),
            object,
            step,
            stopping: t.stopping(),
        }
    }

    /// It can still be cancelled: not while it commits.
    fn cancellable(&self) -> bool {
        self.step != Some(Step::Committing)
    }
}

/// The footer's activity for `t`, which has run `elapsed` (shown only from 300 ms on, by the
/// caller), and the command its CANCEL runs. `whole` names a database export's database and
/// tool in the hover.
pub(crate) fn activity(t: &Snapshot, whole: Option<&Whole>, elapsed: Duration) -> (Activity, Option<&'static str>) {
    let share = match (t.items_done, t.items_total) {
        (done, Some(total)) => Some(Share::Items { done, total }),
        _ => t.share.map(|part| Share::Part(part as f32)),
    };
    let shown = status::Transfer {
        elapsed: Some(elapsed),
        share,
        object: t.object.clone(),
        step: t.step,
        stopping: t.stopping,
        sentence: hover(t, whole, share),
    };
    let cancel = Some(if t.export { "export.cancel" } else { "import.cancel" });
    (if t.export { Activity::Exporting(shown) } else { Activity::Importing(shown) }, cancel)
}

/// The sentence the footer's word reads on hover: `Exporting 12,400 of 48,210 rows to
/// orders.csv.`, `Exporting to orders.csv: 12,400 rows so far.`, `Exporting shop to shop.dump
/// with pg_dump 18.7: public.orders, 12 of 48.`, `Importing prices.csv: 41%.`
fn hover(t: &Snapshot, whole: Option<&Whole>, share: Option<Share>) -> String {
    let export = t.export;
    let verb = match whole {
        Some(w) if !w.database.is_empty() => format!("Exporting {}", w.database),
        _ if export => "Exporting".to_owned(),
        _ => "Importing".to_owned(),
    };
    let into = t.into.as_deref().map(|d| format!(" into {d}")).unwrap_or_default();
    let with = whole.and_then(|w| w.tool.as_deref()).map(|tool| format!(" with {tool}")).unwrap_or_default();
    let file = &t.file;
    let to = match (export, file.is_empty()) {
        (_, true) => with,
        (true, false) => format!(" to {file}{with}"),
        (false, false) => format!(" {file}{into}"),
    };
    match (share, t.object.as_deref()) {
        (Some(Share::Items { done, total }), Some(o)) => format!("{verb}{to}: {o}, {done} of {total}."),
        (Some(Share::Items { done, total }), None) => format!("{verb}{to}: {done} of {total}."),
        _ if !export => match share {
            Some(s) => format!("{verb}{to}: {}.", s.words()),
            None => format!("{verb}{to}."),
        },
        _ => match t.total {
            Some(total) => format!("{verb} {} of {} rows{to}.", thousands(t.rows), thousands(total)),
            None => format!("{verb}{to}: {} rows so far.", thousands(t.rows)),
        },
    }
}

/// The commands whose job is one export: a file, a folder of files (several tables), or a
/// database's file.
const EXPORTS: &[&str] = &["table.export", "query.export", "schema.exportTables", "database.export"];

/// The notice for the end of `command`'s job, run with `params`, with `result`, when the command
/// is an export (`database` names the database a database export wrote): `Some(None)` says
/// nothing (a cancel that wrote no file), `None` is not an export's.
pub(crate) fn ended(command: &str, params: &Json, result: &Result<Json, EngineError>, database: &str, last: Option<&Json>) -> Option<Option<Notice>> {
    if command == "database.import" {
        return Some(import_ended(params, result, database));
    }
    if !EXPORTS.contains(&command) {
        return None;
    }
    Some(match result {
        // `Exported shop to shop-2026-12-05-1432.dump.`, or with tables picked `Exported 3
        // tables of shop to …`.
        Ok(done) if command == "database.export" => {
            let path = done["path"].as_str().unwrap_or_default();
            let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let text = match params["tables"].as_array().map(Vec::len) {
                Some(1) => Words::from("Exported 1 table of ").name(database).plain(" to "),
                Some(n) => Words::from(format!("Exported {} tables of ", thousands(n as u64))).name(database).plain(" to "),
                None => Words::from("Exported ").name(database).plain(" to "),
            };
            Some(warned(
                Notice::new(Kind::Success, text.name(name).plain(".")).action("Open folder", "ui.showInFolder", json!({ "path": path })),
                done,
            ))
        }
        Err(e) if command == "database.export" && e.code() != "cancelled" => Some(database_failed(e, database, last)),
        Ok(done) if command == "schema.exportTables" => {
            // `Exported 3 tables, 61,904 rows, to shop-2026-12-05-1432`.
            let folder = done["folder"].as_str().unwrap_or_default();
            let name = std::path::Path::new(folder).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let tables = done["files"].as_array().map_or(0, Vec::len);
            let tables = if tables == 1 { "1 table".to_owned() } else { format!("{} tables", thousands(tables as u64)) };
            let rows = done["rows"].as_u64().unwrap_or(0);
            let rows = if rows == 1 { "1 row".to_owned() } else { format!("{} rows", thousands(rows)) };
            let text = Words::from(format!("Exported {tables}, {rows}, to ")).name(name).plain(".");
            Some(warned(Notice::new(Kind::Success, text).action("Open folder", "ui.showInFolder", json!({ "path": folder })), done))
        }
        Ok(done) => {
            let path = done["path"].as_str().unwrap_or_default();
            let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let rows = done["rows"].as_u64().unwrap_or(0);
            let count = if rows == 1 { "1 row".to_owned() } else { format!("{} rows", thousands(rows)) };
            let text = Words::from(format!("Exported {count} to ")).name(name).plain(".");
            Some(warned(Notice::new(Kind::Success, text).action("Open folder", "ui.showInFolder", json!({ "path": path })), done))
        }
        // A cancel says nothing, unless several tables' files were written before it: then the
        // engine's sentence, which names them, with OPEN FOLDER on their folder.
        Err(e) if e.code() == "cancelled" => e.data()["written"].get(0).map(|first| {
            let notice = Notice::new(Kind::Success, e.to_string());
            match first["path"].as_str().and_then(|p| std::path::Path::new(p).parent()).and_then(std::path::Path::to_str) {
                Some(folder) => notice.action("Open folder", "ui.showInFolder", json!({ "path": folder })),
                None => notice,
            }
        }),
        // A cut result's re-run that failed (the engine marks it `rerun`), or a server error of
        // an export of all rows: the rows the tab shows are still there, and EXPORT ROWS SHOWN
        // writes them to the same file.
        Err(e)
            if command == "query.export"
                && params["rows"] != "shown"
                && (e.data()["rerun"] == true || matches!(e.code(), "rerunWrites" | "rerunTemporaryTable" | "server")) =>
        {
            let mut shown = params.clone();
            shown["rows"] = json!("shown");
            let text = rerun_refused(e).unwrap_or_else(|| {
                Words::from(format!("The export failed: {}.{NONE_WRITTEN}", lower_first(crate::app::reason(e).trim().trim_end_matches('.'))))
            });
            Some(Notice::new(Kind::Error, text).stays().action(EXPORT_SHOWN, "query.export", shown))
        }
        // A job that failed inside dbee: said plainly, its own words behind DETAILS. Several
        // tables may have written files before it, which its error does not list.
        Err(e) if e.code() == "internal" => {
            let none = if command == "schema.exportTables" { "" } else { NONE_WRITTEN };
            let text = format!("The export stopped on an error inside dbee.{none}");
            let params = json!({ "title": "The export failed", "text": text, "output": e.to_string() });
            Some(Notice::new(Kind::Error, text.as_str()).stays().action("Details", crate::output_dialog::SHOW_OUTPUT, params))
        }
        Err(e) => {
            // The engine writes a path in the home folder as `~/…` itself.
            let why = crate::app::reason(e);
            let why = why.trim().trim_end_matches('.');
            let data = e.data();
            // Several tables: the engine's words name the files written before the failure.
            let none = if data["written"].as_array().is_some_and(|w| !w.is_empty()) { "" } else { NONE_WRITTEN };
            let text = format!("The export failed: {}.{none}", lower_first(why));
            let notice = Notice::new(Kind::Error, text.as_str()).stays();
            // DETAILS only when the server said more than the first line: its detail and hint.
            let more: Vec<String> = [("DETAIL", "detail"), ("HINT", "hint")]
                .iter()
                .filter_map(|(head, key)| data[*key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| format!("{head}: {s}")))
                .collect();
            if more.is_empty() {
                return Some(Some(notice));
            }
            let output = std::iter::once(why.to_owned()).chain(more).collect::<Vec<_>>().join("\n");
            let params = json!({ "title": "The export failed", "text": text, "output": output });
            Some(notice.action("Details", crate::output_dialog::SHOW_OUTPUT, params))
        }
    })
}

/// The notice for the end of a database import run with `params` into `database`: what was
/// imported; a failure in [`database_failure`]'s words, until closed; a cancel nothing, unless
/// its new database could not be dropped.
fn import_ended(params: &Json, result: &Result<Json, EngineError>, database: &str) -> Option<Notice> {
    let path = params["path"].as_str().unwrap_or_default();
    let file = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match result {
        Ok(done) => {
            let text = match (done["file"].as_str(), done["database"].as_str()) {
                (Some(made), _) => {
                    let name = std::path::Path::new(made).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    Words::from("Imported into the new file ").name(name).plain(".")
                }
                (_, Some(made)) => Words::from("Imported into the new database ").name(made).plain("."),
                _ => Words::from("Imported ").name(file.as_str()).plain("."),
            };
            Some(warned(Notice::new(Kind::Success, left_out(text, &done["pickLeftOut"])), done))
        }
        Err(e) if e.code() == "cancelled" && e.data()["leftDatabase"].is_null() => None,
        Err(e) => {
            let side = Side::Import { file: &file, into_file: params["file"].is_string() };
            let into = params["name"].as_str().unwrap_or(database);
            let data = e.data();
            let text = database_failure(e.code(), &data, &e.to_string(), into, side, params["keepOwners"] == true);
            let notice = Notice::new(Kind::Error, text.clone()).stays();
            Some(match statement_details(e.code(), &data, &file, &text.to_string()) {
                Some(params) => notice.action("Details", crate::output_dialog::SHOW_OUTPUT, params),
                None => notice,
            })
        }
    }
}

/// What DETAILS opens for an import refused at a statement of `file` (error `code` with `data`;
/// `text` the notice's line): the statement, where it is, and what to do. `None` for any other
/// error, and without a statement: nothing more to show than the line.
fn statement_details(code: &str, data: &Json, file: &str, text: &str) -> Option<Json> {
    let statement = data["statement"].as_str().filter(|s| !s.trim().is_empty() && code == "dumpRefused")?;
    let what_to_do = data["whatToDo"]["message"].as_str().map(str::trim).filter(|s| !s.is_empty());
    Some(json!({ "title": "The import failed", "text": text, "line": data["line"], "file": file, "statement": statement, "whatToDo": what_to_do }))
}

/// `text`, then what tables picked from an archive left out (`pickLeftOut`: `{count, listed:
/// [{kind, schema, name, why}]}`): ` 2 left out: foreign key public.a_b_fkey (it needs …), and 1
/// more.`; `text` alone when it left out nothing.
fn left_out(text: Words, left: &Json) -> Words {
    let count = left["count"].as_u64().unwrap_or(0);
    let listed = left["listed"].as_array().map(Vec::as_slice).unwrap_or_default();
    if count == 0 && listed.is_empty() {
        return text;
    }
    let count = count.max(listed.len() as u64);
    if listed.is_empty() {
        return text.plain(format!(" {} left out.", thousands(count)));
    }
    let mut w = text.plain(format!(" {} left out: ", thousands(count)));
    for (i, l) in listed.iter().enumerate() {
        let name = format!("{}.{}", l["schema"].as_str().unwrap_or_default(), l["name"].as_str().unwrap_or_default());
        w = w.plain(format!("{}{} ", if i > 0 { ", " } else { "" }, l["kind"].as_str().unwrap_or("object"))).name(name);
        if let Some(why) = l["why"].as_str().map(str::trim).filter(|w| !w.is_empty()) {
            w = w.plain(format!(" ({why})"));
        }
    }
    match count - listed.len() as u64 {
        0 => w.plain("."),
        more => w.plain(format!(", and {} more.", thousands(more))),
    }
}

/// `notice` with the warnings of a finished export's result (`warnings`: `{code, object?,
/// message}`), one line each under its text; a notice with warnings stays until closed. Past
/// the lines a toast shows, its DETAILS opens the output dialog with every warning, one a line.
pub(crate) fn warned(notice: Notice, done: &Json) -> Notice {
    let warnings = done["warnings"].as_array().map(Vec::as_slice).unwrap_or_default();
    let message = |w: &Json| w["message"].as_str().unwrap_or_default().to_owned();
    let text = notice.text.to_string();
    let notice = warnings.iter().fold(notice, |n, w| n.warning(w["code"].as_str().unwrap_or_default(), w["object"].as_str(), &message(w)));
    if warnings.len() <= crate::theme::size::TOAST_WARNINGS {
        return notice;
    }
    let every = warnings.iter().map(message).collect::<Vec<_>>().join("\n");
    notice.details(crate::output_dialog::SHOW_OUTPUT, json!({ "title": "Warnings", "text": text, "output": every }))
}

/// A cut result's re-run that was refused or failed (`e`): one sentence of what happened, one of
/// what the user can still do, the rows shown counted as the tab counts them. `None` for a failure
/// the engine does not mark `rerun` (an export of a held result, a refusal before the job).
fn rerun_refused(e: &EngineError) -> Option<Words> {
    let data = e.data();
    if data["rerun"] != true {
        return None;
    }
    let can = match data["shown"].as_u64() {
        Some(1) => " The 1 row shown can still be exported.".to_owned(),
        Some(n) => format!(" The {} rows shown can still be exported.", thousands(n)),
        None => " The rows shown can still be exported.".to_owned(),
    };
    let happened = match (e.code(), data["table"].as_str()) {
        ("rerunWrites", _) => Words::from("The statement tried to write, so dbee did not run it again."),
        ("rerunTemporaryTable", Some(table)) => Words::from("The statement reads ")
            .name(table)
            .plain(", a temporary table of this tab's session that another connection cannot read, so dbee did not run it again."),
        ("rerunTemporaryTable", None) => Words::from(
            "The statement reads a temporary table of this tab's session that another connection cannot read, so dbee did not run it again.",
        ),
        // The engine's words up to what it says can still be done, after the words that say the
        // query could not run again (written here when the engine's own do not begin so).
        _ => {
            let said = crate::app::reason(e);
            let said = said.strip_prefix(RERUN_FAILED).map_or_else(|| lower_first(&said), str::to_owned);
            let cut = said.rfind(" The ").filter(|at| said.get(*at..).is_some_and(|rest| rest.contains(" shown can still be exported")));
            let said = cut.and_then(|at| said.get(..at)).unwrap_or(said.as_str());
            let said = said.trim().trim_end_matches('.');
            Words::from(format!("{RERUN_FAILED}{said}."))
        }
    };
    Some(happened.plain(can))
}

/// How the words of a re-run that failed begin.
const RERUN_FAILED: &str = "The query could not run again: ";

/// What a failed export's line ends with, unless the engine names files it wrote.
const NONE_WRITTEN: &str = " No file was written.";
/// The action on a failed re-run's notice: the same export, of the rows the tab shows.
const EXPORT_SHOWN: &str = "Export rows shown";

/// The session's `lastTransfer` (`last`) when it is job `job`'s (every failed transfer's names
/// its job), so a failure's DETAILS never shows another transfer's output.
pub(crate) fn last_for(last: Option<&Json>, job: Option<dbee_engine::JobId>) -> Option<&Json> {
    last.filter(|l| job.is_some_and(|k| l["job"].as_u64() == Some(k.0)))
}

/// A failed database export's notice, until closed: why, in [`database_failure`]'s words, and
/// DETAILS when a tool ran for it: the session's `lastTransfer` (`last`) for this failure holds
/// its command line and output, which DETAILS opens ([`crate::output_dialog`]). The notice keeps
/// them, so a later transfer's outcome does not change what its DETAILS shows.
fn database_failed(e: &EngineError, database: &str, last: Option<&Json>) -> Notice {
    let text = database_failure(e.code(), &e.data(), &e.to_string(), database, Side::Export, false);
    let mut notice = Notice::new(Kind::Error, text.clone()).stays();
    let ran = last.filter(|l| l["code"] == e.code() && (l["command"].is_string() || l["output"].is_string()));
    if let Some(last) = ran {
        let params = json!({ "title": "The export failed", "text": text.to_string(), "command": last["command"], "output": last["output"], "dropped": last["dropped"] });
        notice = notice.action("Details", crate::output_dialog::SHOW_OUTPUT, params);
    }
    notice
}

/// What a failed database transfer did, for its words: an export of a database, or an import
/// of the file named `file` into a new database (`into_file`: a new SQLite file).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Side<'a> {
    Export,
    Import { file: &'a str, into_file: bool },
}

impl Side<'_> {
    /// What every failed line ends with: what was and was not changed.
    fn tail(self) -> &'static str {
        match self {
            Side::Export => NONE_WRITTEN,
            // The engine does not name a new SQLite file it could not remove: nothing is said.
            Side::Import { into_file: true, .. } => "",
            Side::Import { .. } => NONE_LEFT,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Side::Export => "export",
            Side::Import { .. } => "import",
        }
    }
}

/// What a failed import into a new database ends with: the new database is dropped again.
const NONE_LEFT: &str = " No database was left behind.";
/// What an import into a new database refused before it made one ends with.
const NONE_MADE: &str = " No database was made.";

/// Why a database export or import failed, from the engine's error `code`, `data` and
/// `message`: a tool failure whose cause the engine knows (`known`, about `object`) in its own
/// words, else the engine's message (the tool's first line and what it adds); a tool gone since
/// the dialog, or refused, as the dialog
/// says it; a file the import refused as it is, in the engine's sentence; a server error of
/// SQLite's import after the file's name; any other error its message. A new database the failed import left on the server
/// (`leftDatabase`) is named at the end, once, in the engine's own sentence about it, which says
/// what to do with it. A missing role or definer says to turn off Keep owners and grants only
/// when an import sent it on (`keep_owners`): elsewhere there is no such box, and an export's
/// changes what the tool writes, not what it reads.
fn database_failure(code: &str, data: &Json, message: &str, database: &str, side: Side<'_>, keep_owners: bool) -> Words {
    let text = |key: &str| data[key].as_str().map(str::trim).filter(|s| !s.is_empty());
    let left = data["leftDatabase"].as_str().filter(|name| !name.trim().is_empty() && matches!(side, Side::Import { .. }));
    // The engine ends its message with a sentence of its own about the database left
    // (`The new database <name> …`): it ends the line, the rest of the message is the why.
    let (message, tail) = match left {
        Some(name) => {
            let start = format!("The new database {name} ");
            match message.rfind(&start) {
                Some(at) => {
                    let rest = message[at + start.len()..].trim_end();
                    (message[..at].trim_end(), Words::from(" The new database ").name(name).plain(format!(" {rest}")))
                }
                None => (message, Words::default()),
            }
        }
        None => (message, Words::from(side.tail())),
    };
    let file = match side {
        Side::Import { file, .. } => file,
        Side::Export => "",
    };
    match code {
        "toolFailed" => {
            let tool = text("tool").unwrap_or("The tool");
            let object = text("object");
            let noun = side.noun();
            let here = if keep_owners { " doesn't exist here: turn off Keep owners and grants." } else { " doesn't exist on this server." };
            match (text("known"), object) {
                (Some("connectionLost"), _) => Words::default().name(tool).plain(" lost the connection to the server.").and(&tail),
                (Some("diskFull"), _) => Words::from("The disk is full.").and(&tail),
                (Some("lockTimeout"), Some(table)) => Words::default().name(table).plain(" is in use by another session.").and(&tail),
                (Some("lockTimeout"), None) => Words::from("A table is in use by another session.").and(&tail),
                (Some("deadlock"), _) => {
                    Words::from(format!("The {noun} ran into another session's changes (a deadlock).")).and(&tail).plain(" Try again.")
                }
                (Some("authPlugin"), _) => {
                    Words::default().name(tool).plain(" can't log in to this server with its authentication method.").and(&tail)
                }
                (Some("passwordWrong"), Some(user)) => Words::from("The server refused the password of ").name(user).plain(".").and(&tail),
                (Some("passwordWrong"), None) => Words::from("The server refused the password.").and(&tail),
                (Some("databaseMissing"), named) => {
                    Words::from("The database ").name(named.unwrap_or(database)).plain(" isn't on the server.").and(&tail)
                }
                (Some("roleMissing"), Some(role)) => Words::from("Role ").name(role).plain(here).and(&tail),
                (Some("roleMissing"), None) => Words::from(format!("A role the file names{here}")).and(&tail),
                (Some("definerMissing"), Some(user)) => Words::from("User ").name(user).plain(here).and(&tail),
                (Some("definerMissing"), None) => Words::from(format!("A definer the file names{here}")).and(&tail),
                (Some("archiveTooNew"), _) => Words::default().name(tool).plain(" can't read this archive: it is newer.").and(&tail),
                _ => failed_with(database, message.trim(), side, &tail),
            }
        }
        "server" if matches!(side, Side::Import { .. }) => {
            Words::default().name(file).plain(format!(" failed: {}.", message_of(data, message))).and(&tail)
        }
        "dumpRefused" => {
            let why = data["why"]["message"].as_str().unwrap_or(message).trim().trim_end_matches('.');
            let what = data["whatToDo"]["message"].as_str().map(|w| format!(" {}", w.trim())).unwrap_or_default();
            // The why is the sentence: one about a line names it itself. A file of rows only, or
            // one whose head names a database of its own, is refused before a new database is
            // made: none was dropped.
            let before = matches!(data["why"]["code"].as_str(), Some("rowsOnly" | "namesDatabase"));
            let tail = match side {
                Side::Import { .. } if before => Words::from(NONE_MADE),
                _ => tail,
            };
            Words::from(format!("{why}.")).and(&tail).plain(what)
        }
        "dumpIncomplete" => Words::default().name(file).plain(" ends in the middle of a statement: it was cut short.").and(&tail),
        "cancelled" => Words::from(format!("The {} was cancelled.", side.noun())).and(&tail),
        // The SSH server's doing, not the database's: where the connection was to go, and the
        // SSH server's reason when it gave one.
        "forwardRefused" => {
            let to = match (text("host"), data["port"].as_u64()) {
                (Some(host), Some(port)) => format!("{host}:{port}"),
                (Some(host), None) => host.to_owned(),
                _ => "the database server".to_owned(),
            };
            let lead = Words::from("The SSH server wouldn't carry the connection to ").name(to);
            match text("message") {
                Some(why) => lead.plain(format!(": {}.", why.trim_end_matches('.'))).and(&tail),
                None => lead.plain(".").and(&tail),
            }
        }
        "toolMissing" => {
            let tool = data["needs"]["tool"].as_str().filter(|t| !t.is_empty()).unwrap_or("the tool");
            let at_least = data["needs"]["atLeast"].as_str().map(|v| format!(" {v}")).unwrap_or_default();
            Words::from("dbee can't find ").name(tool).plain(format!("{at_least} any more.")).and(&tail)
        }
        "toolRefused" => {
            let (why, what) =
                (data["why"]["message"].as_str().unwrap_or(message).trim(), data["whatToDo"]["message"].as_str().unwrap_or_default().trim());
            crate::app::warning_words(None, if what.is_empty() { why.to_owned() } else { format!("{why} {what}") }.as_str())
        }
        _ => failed_with(database, &lower_first(message.trim()), side, &tail),
    }
}

/// The server's own message of a `server` error, else the engine's.
fn message_of<'a>(data: &'a Json, message: &'a str) -> &'a str {
    data["message"].as_str().unwrap_or(message).trim().trim_end_matches('.')
}

/// `The export of `shop` failed: <why>. No file was written.`, `The import failed: <why>. No
/// database was left behind.`, the line ending with `tail`.
fn failed_with(database: &str, why: &str, side: Side<'_>, tail: &Words) -> Words {
    let why = why.trim().trim_end_matches('.');
    let lead = match side {
        Side::Export => Words::from("The export of ").name(database).plain(" failed"),
        Side::Import { .. } => Words::from("The import failed"),
    };
    if why.is_empty() {
        return lead.plain(".").and(tail);
    }
    lead.plain(format!(": {why}.")).and(tail)
}

/// `text` with its first letter lowered when it starts a sentence (`The file …` → `the file …`),
/// not when it starts a name or a code (`SSL`, `pg_dump`).
fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(first), Some(second)) if first.is_uppercase() && second.is_lowercase() => first.to_lowercase().chain(text.chars().skip(1)).collect(),
        _ => text.to_owned(),
    }
}

/// A bar's EXPORT cell (the table bar's, the result bar's): off with its reason on
/// hover, ready to open its command's dialog, or running its export (the hover the footer's
/// sentence; a click cancels it). Off while its export stops after a cancel.
pub(crate) struct ExportCell {
    pub cell: Cell,
    why: Option<String>,
    hover: Option<String>,
    job: Option<dbee_engine::JobId>,
    command: &'static str,
    /// A click on the running cell cancels its export: not while it commits.
    cancellable: bool,
}

/// Why EXPORT is off while its export stops.
const STOPPING: &str = "The export is stopping.";

impl ExportCell {
    pub(crate) fn off(why: String) -> ExportCell {
        ExportCell { cell: Cell::Off, why: Some(why), hover: None, job: None, command: "", cancellable: false }
    }

    pub(crate) fn ready(command: &'static str) -> ExportCell {
        ExportCell { cell: Cell::Ready, why: None, hover: None, job: None, command, cancellable: false }
    }

    /// Running export `t`, which the cell's `command` started; off while it stops.
    pub(crate) fn running(t: &Snapshot, command: &'static str) -> ExportCell {
        if t.stopping {
            return ExportCell::off(STOPPING.into());
        }
        let (shown, cancel) = activity(t, None, Duration::ZERO);
        let (share, hover) = match shown {
            Activity::Exporting(shown) => (
                shown.share.and_then(|s| match s {
                    Share::Part(p) => Some(p),
                    Share::Items { done, total } => (total > 0).then(|| done as f32 / total as f32),
                }),
                shown.sentence,
            ),
            _ => (None, String::new()),
        };
        ExportCell {
            cell: Cell::Running(share),
            why: None,
            hover: Some(hover),
            job: Some(t.job),
            command,
            cancellable: cancel.is_some() && t.cancellable(),
        }
    }

    /// What a click runs: CANCEL while running (nothing while it commits), else the
    /// command with `params` (its dialog).
    pub(crate) fn click(&self, params: Json) -> Option<(&'static str, Json)> {
        match (self.cell, self.job) {
            (Cell::Off, _) => None,
            (_, Some(job)) => self.cancellable.then(|| ("export.cancel", json!({ "job": job }))),
            (_, None) => Some((self.command, params)),
        }
    }

    /// Tags the cell drawn as `r` with `id` (value `{state, share}`), its reason or sentence on hover.
    pub(crate) fn tag(&self, tags: &mut crate::automation::Tags, id: &str, r: egui::Response) {
        use crate::components::tooltip::Hint;
        let (state, share) = match self.cell {
            Cell::Off => ("off", None),
            Cell::Ready => ("ready", None),
            Cell::Running(share) => ("running", share),
        };
        let r = match (&self.why, &self.hover) {
            (Some(why), _) => r.hint_disabled(why.as_str()),
            (None, Some(hover)) => r.hint(hover.as_str()),
            (None, None) => r,
        };
        // On when a click does something: CANCEL, or the export's dialog.
        tags.tag_value_as(id, &r, json!({ "state": state, "share": share }), self.click(Json::Null).is_some());
    }
}

/// The open tab transfer `t` runs from: the tab it names, or a table tab of its
/// table on its connection; `None` when that tab is closed, or it ran from the tree or a menu with
/// no such tab.
pub(crate) fn tab_of(state: &State, t: &Transfer) -> Option<dbee_engine::TabId> {
    match &t.from {
        dbee_engine::transfers::TransferFrom::Tab(id) => state.tab(*id).map(Tab::id),
        dbee_engine::transfers::TransferFrom::Table(table) => state.tabs.iter().find_map(|tab| match tab {
            Tab::Table(tt) if tab.connection() == Some(t.connection) && tt.table.schema == table.schema && tt.table.name == table.name => Some(tt.id),
            _ => None,
        }),
        _ => None,
    }
}

/// The active connection's transfer, while it runs.
pub(crate) fn running(state: &State) -> Option<&Transfer> {
    let c = state.connection(dbee_engine::Which::Active)?;
    state.transfers.iter().find(|t| t.connection == c.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a failed `database.export` of `shop` posts for the error `code` with `data`, and the
    /// session's `lastTransfer` then.
    fn failed(code: &'static str, message: &str, data: Json, last: Option<Json>) -> Notice {
        let e = EngineError::Db { code, message: message.into(), data };
        let notice = ended("database.export", &json!({}), &Err(e), "shop", last.as_ref());
        notice.flatten().unwrap_or_else(|| panic!("a notice for {code}"))
    }

    fn tool_failed(known: Option<&str>, object: Option<&str>) -> Json {
        json!({ "tool": "pg_dump", "exit": 1, "firstLine": "pg_dump: error: the server said no", "known": known, "object": object })
    }

    /// A failed database export says why: the known causes in their own words, a tool's first
    /// line or the engine's message otherwise; it stays until closed.
    #[test]
    fn past_three_warnings_details_shows_every_one() {
        let warnings: Vec<Json> = (1..=5).map(|i| json!({ "code": format!("code{i}"), "message": format!("Warning {i}.") })).collect();
        let notice = warned(Notice::new(Kind::Success, "Exported 3 tables"), &json!({ "warnings": warnings }));
        let details = notice.details.unwrap_or_else(|| panic!("five warnings get DETAILS"));
        assert_eq!(details.command, crate::output_dialog::SHOW_OUTPUT);
        assert!(crate::output_dialog::Output::from(&details.params).is_ok(), "the output dialog takes it: {}", details.params);
        assert_eq!(details.params["output"], json!("Warning 1.\nWarning 2.\nWarning 3.\nWarning 4.\nWarning 5."), "every warning, one a line");
        assert_eq!(details.params["text"], json!("Exported 3 tables"), "under the notice's words");
        let three = warned(Notice::new(Kind::Success, "Exported 3 tables"), &json!({ "warnings": &warnings[..3] }));
        assert!(three.details.is_none(), "three all show on the notice");
    }

    #[test]
    fn a_running_export_cell_does_not_cancel_while_it_commits() {
        let committing = ExportCell {
            cell: Cell::Running(Some(0.9)),
            why: None,
            hover: Some("Exporting 9 of 10 rows to orders.csv.".into()),
            job: Some(dbee_engine::JobId(4)),
            command: "table.export",
            cancellable: false,
        };
        assert_eq!(committing.click(json!({})), None, "no cancel while it commits");
        let running = ExportCell { cancellable: true, ..committing };
        assert_eq!(running.click(json!({})), Some(("export.cancel", json!({ "job": dbee_engine::JobId(4) }))));
    }

    #[test]
    fn a_failed_database_export_says_why() {
        let said = |code, message: &str, data| failed(code, message, data, None).text.to_string();
        let tool = |known, object| said("toolFailed", "pg_dump: error: the server said no", tool_failed(known, object));
        assert_eq!(tool(Some("connectionLost"), None), "pg_dump lost the connection to the server. No file was written.");
        assert_eq!(tool(Some("diskFull"), None), "The disk is full. No file was written.");
        assert_eq!(tool(Some("lockTimeout"), Some("public.orders")), "public.orders is in use by another session. No file was written.");
        assert_eq!(tool(Some("lockTimeout"), None), "A table is in use by another session. No file was written.");
        assert_eq!(tool(Some("deadlock"), None), "The export ran into another session's changes (a deadlock). No file was written. Try again.");
        assert_eq!(tool(Some("authPlugin"), None), "pg_dump can't log in to this server with its authentication method. No file was written.");
        assert_eq!(tool(Some("passwordWrong"), Some("app")), "The server refused the password of app. No file was written.");
        assert_eq!(tool(Some("databaseMissing"), Some("shop")), "The database shop isn't on the server. No file was written.");
        assert_eq!(tool(None, None), "The export of shop failed: pg_dump: error: the server said no. No file was written.", "the tool's first line");
        let missing = json!({ "family": "postgres", "needs": { "tool": "pg_dump", "atLeast": "18" }, "found": [] });
        assert_eq!(said("toolMissing", "no pg_dump", missing), "dbee can't find pg_dump 18 any more. No file was written.");
        let refusal = json!({ "why": { "code": "verifyFullWithoutCa", "message": "pg_dump 15.4 can't check the server's certificate without a CA file." },
                              "whatToDo": { "code": "setCaFile", "message": "Set a CA file in the connection." } });
        assert_eq!(
            said("toolRefused", "refused", refusal),
            "pg_dump 15.4 can't check the server's certificate without a CA file. Set a CA file in the connection."
        );
        assert_eq!(
            said("file", "The folder is not writable.", json!({})),
            "The export of shop failed: the folder is not writable. No file was written."
        );
        assert!(failed("toolFailed", "x", tool_failed(None, None), None).stays, "a failure stays until closed");
        // Keep owners and grants changes what pg_dump writes, not what it reads: never the remedy.
        let data = tool_failed(Some("roleMissing"), Some("app_owner"));
        let role = EngineError::Db { code: "toolFailed", message: "pg_dump: error: role \"app_owner\" does not exist".into(), data };
        let kept = ended("database.export", &json!({ "keepOwners": true }), &Err(role), "shop", None).flatten().map(|n| n.text.to_string());
        assert_eq!(kept.as_deref(), Some("Role app_owner doesn't exist on this server. No file was written."));
    }

    /// The SSH server refused to carry the tool's connection: said as the SSH server's doing, not
    /// the database's, with where it was to go and the SSH server's reason.
    #[test]
    fn a_forward_the_ssh_server_refused_says_so() {
        let data = json!({ "host": "db.internal", "port": 5432, "message": "administratively prohibited" });
        let said =
            failed("forwardRefused", "The SSH server did not carry the connection to db.internal:5432: administratively prohibited", data, None);
        assert_eq!(
            said.text.to_string(),
            "The SSH server wouldn't carry the connection to db.internal:5432: administratively prohibited. No file was written."
        );
        let bare = failed("forwardRefused", "refused", json!({ "host": "db.internal", "port": 5432 }), None);
        assert_eq!(bare.text.to_string(), "The SSH server wouldn't carry the connection to db.internal:5432. No file was written.");
    }

    /// What a database import of `shop.sql` into a new database posts when it ends with `result`.
    fn imported(result: Result<Json, EngineError>) -> Option<Notice> {
        let params = json!({ "path": "/tmp/shop.sql", "name": "shop_new" });
        ended("database.import", &params, &result, "shop", None).flatten()
    }

    fn import_failed(code: &'static str, message: &str, data: Json) -> String {
        let e = EngineError::Db { code, message: message.into(), data };
        imported(Err(e)).map(|n| n.text.to_string()).unwrap_or_default()
    }

    /// A table export the server stopped has DETAILS when the server said more than its first
    /// line (a detail, a hint); none without.
    #[test]
    fn a_failed_table_export_shows_the_servers_detail() {
        let failed = |data: Json| {
            let e = EngineError::Db { code: "server", message: "permission denied for table orders".into(), data };
            ended("table.export", &json!({}), &Err(e), "shop", None).flatten().unwrap_or_else(|| panic!("a notice"))
        };
        let n = failed(json!({ "message": "permission denied for table orders", "hint": "Ask the table's owner." }));
        assert_eq!(n.text.to_string(), "The export failed: permission denied for table orders. No file was written.");
        let a = n.action.unwrap_or_else(|| panic!("DETAILS"));
        assert_eq!((a.label.as_str(), &a.params["output"]), ("Details", &json!("permission denied for table orders\nHINT: Ask the table's owner.")));
        assert!(failed(json!({ "message": "permission denied for table orders" })).action.is_none(), "nothing more to show");
    }

    /// What an export of the table `s.a` and the view `s.v` posts when it ends with the error
    /// `code` after `s.a.csv` was written, the error as the engine makes it: `message` its words
    /// before those that name the files, ended with a full stop when they lack one.
    fn several_ended(code: &'static str, message: &str) -> Option<Option<Notice>> {
        let data = json!({ "written": [{ "table": "a", "path": "/h/out/s.a.csv", "rows": 3 }],
                           "notWritten": [{ "table": "v", "path": "/h/out/s.v.csv" }] });
        let stop = if message.ends_with('.') { "" } else { "." };
        let e = EngineError::Db { code, message: format!("{message}{stop} Written: s.a.csv. Not written: s.v.csv."), data };
        ended("schema.exportTables", &json!({ "schema": "s", "tables": ["a", "v"], "folder": "/h/out" }), &Err(e), "", None)
    }

    /// An export of several tables that failed after it wrote files says the engine's words,
    /// which name the files written and not written, and never that no file was written; it
    /// stays until closed.
    #[test]
    fn a_failed_export_of_several_tables_names_the_files_it_wrote() {
        let server = "more than one row returned by a subquery used as an expression (SQLSTATE 21000)";
        let n = several_ended("server", server).flatten().unwrap_or_else(|| panic!("a notice"));
        assert_eq!(n.text.to_string(), format!("The export failed: {server}. Written: s.a.csv. Not written: s.v.csv."));
        assert!(n.stays, "a failure stays until closed");
    }

    /// A cancel of an export of several tables after it wrote files says so in the engine's
    /// sentence, as a result, with OPEN FOLDER on their folder; a cancel that wrote nothing says
    /// nothing.
    #[test]
    fn a_cancel_after_files_were_written_names_them() {
        let n = several_ended("cancelled", "Cancelled.").flatten().unwrap_or_else(|| panic!("a notice"));
        assert_eq!((n.kind, n.text.to_string().as_str()), (Kind::Success, "Cancelled. Written: s.a.csv. Not written: s.v.csv."));
        let a = n.action.unwrap_or_else(|| panic!("OPEN FOLDER"));
        assert_eq!((a.label.as_str(), a.command, &a.params), ("Open folder", "ui.showInFolder", &json!({ "path": "/h/out" })));
        let none = EngineError::Db { code: "cancelled", message: "Cancelled; nothing was written or changed.".into(), data: json!({}) };
        assert!(matches!(ended("schema.exportTables", &json!({}), &Err(none), "", None), Some(None)), "a cancel that wrote nothing says nothing");
    }

    /// An export of several tables whose job panicked may have written files before it, which the
    /// error does not list: its notice does not say that no file was written; one table's does.
    #[test]
    fn a_panicked_export_of_several_tables_does_not_say_no_file_was_written() {
        let said = |command: &str| {
            let e = EngineError::Internal { id: command.into(), msg: "index out of bounds".into() };
            ended(command, &json!({}), &Err(e), "", None).flatten().map(|n| n.text.to_string()).unwrap_or_else(|| panic!("a notice"))
        };
        assert_eq!(said("schema.exportTables"), "The export stopped on an error inside dbee.");
        assert_eq!(said("table.export"), "The export stopped on an error inside dbee. No file was written.");
    }

    /// A cut result's re-run that failed offers the rows the tab shows: the write the read-only
    /// run refused in the window's words, a server's error in its own; EXPORT ROWS SHOWN runs the
    /// same export with `rows: "shown"`, and the notice stays. An export of the rows shown, or a
    /// file's error, offers nothing more.
    #[test]
    fn a_failed_rerun_offers_the_rows_shown() {
        let all = json!({ "tab": 3, "result": 1, "path": "/h/f.csv", "format": "csv" });
        let mut shown = all.clone();
        shown["rows"] = json!("shown");
        let fail = |params: &Json, code: &'static str, message: &str| {
            // As the engine marks them: a re-run's failures only.
            let rerun = code == "rerunWrites" || message.starts_with("The query could not run again");
            let e = EngineError::Db { code, message: message.into(), data: json!({ "shown": 10_000, "rerun": rerun }) };
            ended("query.export", params, &Err(e), "", None).flatten().unwrap_or_else(|| panic!("a notice"))
        };
        let wrote = "The statement tried to write, so dbee did not run it again. Nothing was written. The 10000 rows shown can still be exported.";
        let n = fail(&all, "rerunWrites", wrote);
        assert_eq!(n.text.to_string(), "The statement tried to write, so dbee did not run it again. The 10,000 rows shown can still be exported.");
        assert!(n.stays, "a failure stays until closed");
        let a = n.action.unwrap_or_else(|| panic!("EXPORT ROWS SHOWN"));
        assert_eq!((a.label.as_str(), a.command, &a.params), ("Export rows shown", "query.export", &shown));
        let gone = "The query could not run again: relation \"scratch.gone\" does not exist. The 10000 rows shown can still be exported.";
        let n = fail(&all, "server", gone);
        assert_eq!(
            n.text.to_string(),
            "The query could not run again: relation \"scratch.gone\" does not exist. The 10,000 rows shown can still be exported.",
            "one sentence of what happened, one of what can be done"
        );
        assert_eq!(n.action.map(|a| a.label), Some("Export rows shown".to_owned()));
        // A re-run that failed in words of the engine's own (a lost connection): said as a re-run's.
        let lost = EngineError::Db { code: "connectionLost", message: "The connection was lost.".into(), data: json!({ "shown": 3, "rerun": true }) };
        let n = ended("query.export", &all, &Err(lost), "", None).flatten().unwrap_or_else(|| panic!("a notice"));
        assert_eq!(n.text.to_string(), "The query could not run again: the connection was lost. The 3 rows shown can still be exported.");
        let n = fail(&all, "server", "relation \"scratch.gone\" does not exist (SQLSTATE 42P01)");
        assert_eq!(
            n.text.to_string(),
            "The export failed: relation \"scratch.gone\" does not exist (SQLSTATE 42P01). No file was written.",
            "a held result's export the server failed: not a re-run"
        );
        // A statement that reads a temporary table of the tab's session: the same offer.
        let e = EngineError::Db {
            code: "rerunTemporaryTable",
            message: "The statement reads `orders`, a temporary table of this tab's session, which dbee cannot read from another connection, so it did not run it again. The 10000 rows shown can still be exported.".into(),
            data: json!({ "shown": 10_000, "table": "orders", "rerun": true }),
        };
        let n = ended("query.export", &all, &Err(e), "", None).flatten().unwrap_or_else(|| panic!("a notice"));
        assert_eq!(
            n.text.to_string(),
            "The statement reads orders, a temporary table of this tab's session that another connection cannot read, so dbee did not run it again. The 10,000 rows shown can still be exported."
        );
        assert!(n.stays);
        assert_eq!(n.action.map(|a| (a.label, a.params)), Some(("Export rows shown".to_owned(), shown.clone())));
        assert!(fail(&shown, "server", "the server went away").action.is_none(), "the rows shown failed themselves");
        assert!(fail(&all, "file", "dbee can't write ~/f.csv: permission denied").action.is_none(), "a file's error");
    }

    /// An export whose job panicked (`internal`): said plainly, the panic's words behind DETAILS.
    #[test]
    fn a_panicked_export_says_so_plainly_with_details() {
        let e = EngineError::Internal { id: "table.export".into(), msg: "index out of bounds".into() };
        let n =
            ended("table.export", &json!({ "schema": "shop", "table": "orders" }), &Err(e), "", None).flatten().unwrap_or_else(|| panic!("a notice"));
        assert_eq!(n.text.to_string(), "The export stopped on an error inside dbee. No file was written.");
        assert!(n.stays, "a failure stays until closed");
        let a = n.action.unwrap_or_else(|| panic!("DETAILS"));
        assert_eq!(a.label, "Details");
        assert!(a.params["output"].as_str().is_some_and(|o| o.contains("index out of bounds")), "{}", a.params);
    }

    /// A query export's warning that the file cannot name the values' zone (`zoneNotNamed`) is on
    /// the success notice in the engine's words, under its code.
    #[test]
    fn a_zone_the_file_cannot_name_is_a_warning_on_the_notice() {
        let message = "The values are in the server's own time zone (SYSTEM), which the file cannot name: load it on a session in that zone, or TIMESTAMP values may load as other instants.";
        let done = json!({ "path": "/h/r.sql", "rows": 3, "warnings": [{ "code": "zoneNotNamed", "message": message }] });
        let n = ended("query.export", &json!({ "tab": 3, "path": "/h/r.sql", "format": "sql" }), &Ok(done), "", None)
            .flatten()
            .unwrap_or_else(|| panic!("a notice"));
        assert_eq!(n.text.to_string(), "Exported 3 rows to r.sql.");
        let said: Vec<(String, String)> = n.warnings.iter().map(|w| (w.code.clone(), w.words.to_string())).collect();
        assert_eq!(said, [("zoneNotNamed".to_owned(), message.to_owned())]);
    }

    /// A file refused at a statement (one that names a database of its own) has DETAILS with the
    /// statement, its line and what to do; a file cut short has nothing more than its line.
    #[test]
    fn a_statement_an_import_stopped_at_has_details() {
        let details = |code: &'static str, data: Json| {
            let e = EngineError::Db { code, message: "refused".into(), data };
            imported(Err(e)).and_then(|n| n.action).map(|a| (a.label, a.command, a.params))
        };
        let refused = json!({ "why": { "code": "namesDatabase", "message": "Line 3 switches to a database of its own (USE `shop`;)." },
                              "statement": "USE `shop`;", "line": 3,
                              "whatToDo": { "code": "dumpOneDatabase", "message": "Make the dump of one database." } });
        let (label, command, params) = details("dumpRefused", refused).unwrap_or_else(|| panic!("DETAILS for a refused statement"));
        assert_eq!((label.as_str(), command), ("Details", crate::output_dialog::SHOW_OUTPUT));
        assert_eq!((&params["line"], &params["file"]), (&json!(3), &json!("shop.sql")));
        assert_eq!((&params["statement"], &params["whatToDo"]), (&json!("USE `shop`;"), &json!("Make the dump of one database.")));
        assert!(crate::output_dialog::Output::from(&params).is_ok(), "the dialog opens on it");
        assert_eq!(details("dumpIncomplete", json!({ "madeBy": { "tool": "pg_dump", "version": "18.7" } })), None, "nothing more to show");
    }

    /// A failed import says that no database was left behind, never that a file was not written.
    #[test]
    fn a_failed_database_import_says_what_was_not_changed() {
        assert_eq!(
            import_failed("file", "The file cannot be opened.", json!({})),
            "The import failed: the file cannot be opened. No database was left behind."
        );
        let role = json!({ "tool": "psql", "firstLine": "psql:<stdin>:12: ERROR:  role \"app_owner\" does not exist", "known": "roleMissing", "object": "app_owner" });
        assert_eq!(import_failed("toolFailed", "m", role.clone()), "Role app_owner doesn't exist on this server. No database was left behind.");
        // Keep owners and grants sent on (an archive's): turning it off is what to do.
        let kept = json!({ "path": "/tmp/shop.dump", "name": "shop_new", "keepOwners": true });
        let e = EngineError::Db { code: "toolFailed", message: "m".into(), data: role };
        assert_eq!(
            ended("database.import", &kept, &Err(e), "shop", None).flatten().map(|n| n.text.to_string()).as_deref(),
            Some("Role app_owner doesn't exist here: turn off Keep owners and grants. No database was left behind.")
        );
        let definer = json!({ "tool": "mysql", "firstLine": "ERROR 1449 (HY000) at line 9: The user specified as a definer ('dev'@'%') does not exist",
                              "known": "definerMissing", "object": "'dev'@'%'" });
        assert_eq!(import_failed("toolFailed", "m", definer), "User 'dev'@'%' doesn't exist on this server. No database was left behind.");
        // MySQL's client: the engine's message says more than the client's line, what to do and
        // the servers' versions.
        let line = "ERROR 1227 (42000) at line 3: Access denied; you need (at least one of) the SUPER or SET_USER_ID privilege(s) for this operation";
        let said = format!(
            "{line}. The file names another account than yours as a DEFINER=, which only an account with that privilege may do: import the \
             file as such an account, or remove its DEFINER= clauses. The file was made from MySQL 8.0.46; this server is MySQL 5.7.44."
        );
        let refused = json!({ "tool": "mysql", "firstLine": line, "known": "definerNotAllowed" });
        assert_eq!(import_failed("toolFailed", &said, refused), format!("The import failed: {said} No database was left behind."));
        // SQLite's import runs the file itself: the server's words after the file's name.
        let server = json!({ "serverCode": "1", "message": "no such table: orders" });
        assert_eq!(import_failed("server", "m", server.clone()), "shop.sql failed: no such table: orders. No database was left behind.");
        // Into a new SQLite file, which the engine does not name when it could not remove it:
        // nothing is said of what is left.
        let into_file = json!({ "path": "/tmp/shop.sql", "file": "/tmp/shop-import.sqlite" });
        let e = EngineError::Db { code: "server", message: "m".into(), data: server };
        let said = ended("database.import", &into_file, &Err(e), "shop", None).flatten().map(|n| n.text.to_string());
        assert_eq!(said.as_deref(), Some("shop.sql failed: no such table: orders."));
        assert_eq!(
            import_failed("dumpIncomplete", "m", json!({})),
            "shop.sql ends in the middle of a statement: it was cut short. No database was left behind."
        );
        let deadlock = json!({ "tool": "pg_restore", "known": "deadlock" });
        assert_eq!(
            import_failed("toolFailed", "m", deadlock),
            "The import ran into another session's changes (a deadlock). No database was left behind. Try again."
        );
        assert!(imported(Err(EngineError::Db { code: "cancelled", message: "c".into(), data: json!({}) })).is_none(), "a cancel says nothing");
    }

    /// A failed import into a new database the engine left on the server (`leftDatabase`) ends
    /// with the engine's own sentence about it, which names it once and says what to do, and
    /// with no sentence of the window's about it; "No database was left behind." only without
    /// `leftDatabase` (absent, null or blank).
    #[test]
    fn a_failed_import_that_left_its_new_database_names_it_once() {
        let left = json!({ "leftDatabase": "shop_new" });
        let pg = " The new database shop_new could not be dropped afterwards: drop it yourself.";
        let mysql = " The new database shop_new could not be dropped after that and is still on the server, with what loaded \
                     before it: look at it, then drop it.";
        let kept = " The new database shop_new was kept, as it may hold the whole import: look at it, then use it or drop it.";
        let tool = json!({ "leftDatabase": "shop_new", "tool": "pg_restore", "known": "connectionLost" });
        // The error's code and data, the engine's message before its sentence, and what the window says before it.
        let leads = [
            ("connectionLost", &left, "The connection was lost.", "The import failed: the connection was lost."),
            ("server", &left, "Lost connection to server during query.", "shop.sql failed: Lost connection to server during query."),
            ("toolFailed", &tool, "pg_restore failed.", "pg_restore lost the connection to the server."),
            ("cancelled", &left, "Cancelled.", "The import was cancelled."),
        ];
        for sentence in [pg, mysql, kept] {
            for &(code, data, before, lead) in &leads {
                let said = import_failed(code, &format!("{before}{sentence}"), data.clone());
                assert_eq!(said, format!("{lead}{sentence}"));
                assert_eq!(said.matches("shop_new").count(), 1, "{said}");
                assert!(!said.contains("left behind"), "{said}");
                assert!(sentence != kept || !said.contains("could not be dropped"), "{said}");
            }
        }
        let failed = EngineError::Db { code: "connectionLost", message: format!("The connection was lost.{kept}"), data: left };
        let notice = imported(Err(failed)).unwrap_or_else(|| panic!("a notice for a failed import"));
        assert_eq!(notice.text.name_letters(), "shop_new".len(), "the database is marked as a name: {}", notice.text);
        for none in [json!({}), json!({ "leftDatabase": null }), json!({ "leftDatabase": "" }), json!({ "leftDatabase": "  " })] {
            assert_eq!(
                import_failed("connectionLost", "The connection was lost.", none),
                "The import failed: the connection was lost. No database was left behind."
            );
        }
    }

    /// A file of rows only, refused before anything is made, says why as a sentence of its own (no
    /// line to point at, and the file is the subject already), then what to do.
    #[test]
    fn a_rows_only_file_says_why_in_its_own_sentence() {
        let refused = json!({
            "why": { "code": "rowsOnly", "message": "This file holds rows only: it makes no tables, so it loads only into a database that already has its tables." },
            "whatToDo": { "code": "importIntoItsTables", "message": "Import it into the database that has these tables, or export the whole database with Export Database… to make a new one." }
        });
        assert_eq!(
            import_failed("dumpRefused", "m", refused),
            "This file holds rows only: it makes no tables, so it loads only into a database that already has its tables. No database was made. Import it into the database that has these tables, or export the whole database with Export Database… to make a new one."
        );
    }

    /// A file whose head names a database of its own, refused before anything is made: its why
    /// names the line itself, so the notice says the line once, then that no database was made,
    /// then what to do.
    #[test]
    fn a_file_naming_a_database_of_its_own_says_its_line_once() {
        let why = "Line 3 switches to a database of its own (USE `shop`;): the file would write there, not into a new database.";
        let what = "Make the dump of one database, without --databases or --all-databases, or remove the file's CREATE DATABASE and USE lines.";
        let refused = json!({
            "why": { "code": "namesDatabase", "message": why },
            "statement": "USE `shop`;",
            "line": 3,
            "whatToDo": { "code": "dumpOneDatabase", "message": what }
        });
        let said = import_failed("dumpRefused", &format!("{why} Nothing was imported."), refused);
        assert_eq!(said, format!("{why} No database was made. {what}"));
        assert_eq!(said.matches("Line 3").count(), 1, "{said}");
    }

    /// A finished import says what it imported: a new database or file its name; warnings as an
    /// export's.
    #[test]
    fn a_finished_database_import_says_what_it_did() {
        let new = imported(Ok(json!({ "database": "shop_new", "warnings": [] }))).unwrap();
        assert_eq!(new.text.to_string(), "Imported into the new database shop_new.");
        assert!(new.warnings.is_empty(), "no warning, none listed");
        let damaged = json!({ "code": "foreignKeyDamagedInFile", "object": "main.child", "message": "2 row(s) of the file's own tables reference nothing in the file (first: child → parent)." });
        let file = imported(Ok(json!({ "file": "/tmp/shop-import.sqlite", "warnings": [damaged] }))).unwrap();
        assert_eq!(file.text.to_string(), "Imported into the new file shop-import.sqlite.");
        assert_eq!(file.warnings.len(), 1, "its warning listed");
    }

    /// Tables picked from an archive into a new database: the notice names what the engine left
    /// out (`pickLeftOut`), each entry's kind, name and why, and counts what it did not list.
    #[test]
    fn a_pick_into_a_new_database_names_what_it_left_out() {
        let why = "it needs the table public.customers, which is not picked";
        let policy = json!({ "kind": "policy", "schema": "public", "name": "orders by_customer", "why": why });
        let one = json!({ "database": "shop_new", "pickLeftOut": { "count": 1, "listed": [policy] } });
        assert_eq!(
            imported(Ok(one)).unwrap().text.to_string(),
            format!("Imported into the new database shop_new. 1 left out: policy public.orders by_customer ({why}).")
        );
        let three = json!({ "database": "shop_new", "pickLeftOut": { "count": 3, "listed": [
            { "kind": "foreign key", "schema": "public", "name": "a_b_fkey", "why": "it needs the table public.b, which is not picked" },
            { "kind": "view", "schema": "public", "name": "a_v", "why": "only the picked tables are imported" }] } });
        assert_eq!(
            imported(Ok(three)).unwrap().text.to_string(),
            "Imported into the new database shop_new. 3 left out: foreign key public.a_b_fkey (it needs the table public.b, which is not picked), view public.a_v (only the picked tables are imported), and 1 more."
        );
        let none = json!({ "database": "shop_new", "pickLeftOut": { "count": 0, "listed": [] } });
        assert_eq!(imported(Ok(none)).unwrap().text.to_string(), "Imported into the new database shop_new.");
    }

    /// DETAILS shows only when the tool ran: it carries the toast's line, the command and the
    /// output the session kept for this failure (`lastTransfer`).
    #[test]
    fn details_open_the_tools_command_and_output() {
        let last = json!({ "job": 2, "code": "toolFailed", "message": "m", "command": "pg_dump --file=/x shop", "output": "pg_dump: a\npg_dump: error: b", "dropped": 5 });
        let notice = failed("toolFailed", "pg_dump: error: b", tool_failed(None, None), Some(last));
        let action = notice.action.unwrap_or_else(|| panic!("DETAILS"));
        assert_eq!((action.label.as_str(), action.command), ("Details", crate::output_dialog::SHOW_OUTPUT));
        assert_eq!(action.params["command"], json!("pg_dump --file=/x shop"));
        assert_eq!(action.params["output"], json!("pg_dump: a\npg_dump: error: b"));
        assert_eq!(action.params["dropped"], json!(5), "how many of the tool's first lines were left out");
        assert_eq!(action.params["text"], json!(notice.text.to_string()));
        let no_tool = failed("toolMissing", "m", json!({ "needs": { "tool": "pg_dump", "atLeast": "18" } }), Some(json!({ "code": "toolMissing" })));
        assert!(no_tool.action.is_none(), "nothing ran: no DETAILS");
        let other = Some(json!({ "code": "file", "command": "pg_dump", "output": "x" }));
        assert!(failed("toolFailed", "m", tool_failed(None, None), other).action.is_none(), "another failure's output is not this one's");
    }

    /// DETAILS takes the output of its own job: a `lastTransfer` naming another job is not this
    /// failure's.
    #[test]
    fn details_match_the_output_to_its_job() {
        let last = json!({ "job": 7, "code": "toolFailed", "output": "x" });
        assert!(last_for(Some(&last), Some(dbee_engine::JobId(7))).is_some(), "its own job");
        assert!(last_for(Some(&last), Some(dbee_engine::JobId(8))).is_none(), "another job's output");
        assert!(last_for(Some(&last), None).is_none(), "no job to match");
        let unnamed = json!({ "code": "toolFailed", "output": "x" });
        assert!(
            last_for(Some(&unnamed), Some(dbee_engine::JobId(8))).is_none(),
            "every failed transfer names its job: one that does not is no one's"
        );
    }

    /// A finished export with warnings lists them under its line and stays until closed.
    #[test]
    fn a_finished_exports_warnings_are_listed_and_it_stays() {
        let done = json!({ "path": "/tmp/q.csv", "rows": 3, "warnings": [
            { "code": "sessionSettingsUnknown", "message": "dbee can't tell which session settings this tab changed." },
            { "code": "temporaryTable", "object": "tmp_x", "message": "The re-run can't see tmp_x." },
        ] });
        let notice = ended("query.export", &json!({}), &Ok(done), "", None).flatten().unwrap_or_else(|| panic!("a notice"));
        let codes: Vec<_> = notice.warnings.iter().map(|w| w.code.as_str()).collect();
        assert_eq!(codes, ["sessionSettingsUnknown", "temporaryTable"]);
        assert_eq!(notice.warnings.get(1).map(|w| w.words.name_letters()), Some("tmp_x".len()), "the object is a name");
        let several = json!({ "folder": "/tmp/f", "files": ["a.csv"], "rows": 1, "warnings": [{ "code": "c", "message": "m." }] });
        let notice = ended("schema.exportTables", &json!({}), &Ok(several), "", None).flatten().unwrap_or_else(|| panic!("a notice"));
        assert_eq!(notice.warnings.len(), 1, "several tables list theirs too");
    }

    #[test]
    fn engine_reasons_read_as_m4_sentences() {
        assert_eq!(words(READ_ONLY), "This connection is read-only.");
        assert_eq!(words(EXPORT_RUNNING), "An export is already running.");
        assert_eq!(words(IMPORT_RUNNING), "An import is already running.");
        assert_eq!(words(NOT_CONNECTED), "Not connected.");
        assert_eq!(words(NO_RESULT), "Run the query first.");
        // A reason the engine sends that has no words of the window's: as a sentence.
        assert_eq!(words(dbee_engine::cmd::NO_QUERY_TAB), "No query tab is active.");
    }

    #[test]
    fn a_failure_reads_on_after_its_colon() {
        assert_eq!(lower_first("The file cannot be opened"), "the file cannot be opened");
        assert_eq!(lower_first("SSL failed"), "SSL failed");
        assert_eq!(lower_first("pg_dump ended"), "pg_dump ended");
    }

    fn info(id: &'static str, why: Option<&str>) -> CommandInfo {
        CommandInfo { id, label: id, menu: &["File"], shortcut: None, params: "{}", enabled: why.is_none(), disabled_reason: why.map(str::to_owned) }
    }

    /// Export Table… and Import into Table… are off without a table tab (the engine's `enabled`
    /// does not ask for one); the other entries keep theirs, in plain words.
    #[test]
    fn export_table_is_off_without_a_table_tab() {
        let home = dbee_testkit::temp_home(None, None);
        let options = dbee_engine::SessionOptions { config_dir: Some(home.home.join("config")), ..dbee_engine::SessionOptions::default() };
        let session = dbee_engine::Session::new(options).unwrap();
        let mut commands = vec![
            info("table.export", None),
            info("table.import", Some(READ_ONLY)),
            info("schema.importNewTable", None),
            info("schema.exportTables", None),
            info("database.export", Some(EXPORT_RUNNING)),
            info("tab.close", Some("no tab is open")),
        ];
        file_menu(session.state(), false, &mut commands);
        let got: Vec<(&str, bool, Option<&str>)> = commands.iter().map(|c| (c.id, c.enabled, c.disabled_reason.as_deref())).collect();
        assert_eq!(
            got,
            [
                ("table.export", false, Some(OPEN_TABLE_FIRST)),
                ("table.import", false, Some("This connection is read-only.")),
                ("schema.importNewTable", true, None),
                ("schema.exportTables", false, Some(SELECT_A_SCHEMA_FIRST)),
                ("database.export", false, Some("An export is already running.")),
                ("tab.close", false, Some("no tab is open")),
            ]
        );
    }

    /// A table export of 48,210 rows with 12,400 written, as a frame reads it.
    fn snapshot() -> Snapshot {
        Snapshot {
            job: dbee_engine::JobId(4),
            export: true,
            file: "orders.csv".into(),
            into: None,
            rows: 12_400,
            total: Some(48_210),
            items_done: 0,
            items_total: None,
            share: Some(12_400.0 / 48_210.0),
            object: None,
            step: None,
            stopping: false,
        }
    }

    /// What the footer shows of `t`: the transfer, whether it is an export, and what CANCEL runs.
    fn shown(t: &Snapshot, whole: Option<&Whole>) -> (status::Transfer, bool, Option<&'static str>) {
        match activity(t, whole, Duration::from_millis(400)) {
            (Activity::Exporting(s), cancel) => (s, true, cancel),
            (Activity::Importing(s), cancel) => (s, false, cancel),
            (other, _) => panic!("an export or an import: {other:?}"),
        }
    }

    /// Each state of the footer's transfer from its plain values: a share of rows, rows without a
    /// total, items with the object worked on and a database export's tool, committing,
    /// stopping, and an import into a database.
    #[test]
    fn the_footer_shows_each_state_of_a_transfer() {
        let (s, export, cancel) = shown(&snapshot(), None);
        assert!(export);
        assert_eq!(cancel, Some("export.cancel"));
        assert_eq!(s.share, Some(Share::Part((12_400.0_f64 / 48_210.0) as f32)));
        assert_eq!(s.sentence, "Exporting 12,400 of 48,210 rows to orders.csv.");
        assert_eq!(s.elapsed, Some(Duration::from_millis(400)), "its timer");
        assert!(!s.stopping && s.step.is_none() && s.object.is_none());
        let unknown = Snapshot { total: None, share: None, ..snapshot() };
        let (s, ..) = shown(&unknown, None);
        assert_eq!((s.share, s.sentence.as_str()), (None, "Exporting to orders.csv: 12,400 rows so far."), "no total: the rows so far");
        let tables = Snapshot { file: "shop.dump".into(), items_done: 12, items_total: Some(48), object: Some("public.orders".into()), ..unknown };
        let whole = Whole { database: "shop".into(), tool: Some("pg_dump 18.7".into()) };
        let (s, ..) = shown(&tables, Some(&whole));
        assert_eq!(s.share, Some(Share::Items { done: 12, total: 48 }), "items counted come before any share");
        assert_eq!(s.object.as_deref(), Some("public.orders"));
        assert_eq!(s.sentence, "Exporting shop to shop.dump with pg_dump 18.7: public.orders, 12 of 48.");
        let (s, _, cancel) = shown(&Snapshot { step: Some(Step::Committing), ..snapshot() }, None);
        assert_eq!(
            (s.step, cancel),
            (Some(Step::Committing), Some("export.cancel")),
            "the step, which the footer words and whose CANCEL it turns off"
        );
        let (s, ..) = shown(&Snapshot { stopping: true, ..snapshot() }, None);
        assert!(s.stopping, "STOPPING in CANCEL's place");
        let import =
            Snapshot { export: false, file: "shop.sql".into(), into: Some("shop_copy".into()), rows: 0, total: None, share: Some(0.5), ..snapshot() };
        let (s, export, cancel) = shown(&import, None);
        assert!(!export);
        assert_eq!(cancel, Some("import.cancel"));
        assert_eq!(s.share, Some(Share::Part(0.5)));
        assert_eq!(s.sentence, "Importing shop.sql into shop_copy: 50%.");
    }

    /// A bar's EXPORT cell from its transfer: running with its share and the footer's sentence,
    /// a click cancels it; off while it stops; no cancel while it commits; items give the share.
    #[test]
    fn the_export_cell_follows_its_transfer() {
        let running = ExportCell::running(&snapshot(), "table.export");
        assert!(matches!(running.cell, Cell::Running(Some(_))), "{:?}", running.cell);
        assert_eq!(running.hover.as_deref(), Some("Exporting 12,400 of 48,210 rows to orders.csv."));
        assert_eq!(running.click(json!({})), Some(("export.cancel", json!({ "job": dbee_engine::JobId(4) }))));
        let stopping = ExportCell::running(&Snapshot { stopping: true, ..snapshot() }, "table.export");
        assert_eq!((stopping.cell, stopping.why.as_deref()), (Cell::Off, Some(STOPPING)), "off while it stops");
        assert_eq!(stopping.click(json!({})), None, "a click does nothing while it stops");
        let committing = ExportCell::running(&Snapshot { step: Some(Step::Committing), ..snapshot() }, "table.export");
        assert_eq!(committing.click(json!({})), None, "no cancel while it commits");
        let tables = ExportCell::running(&Snapshot { items_done: 12, items_total: Some(48), ..snapshot() }, "query.export");
        assert_eq!(tables.cell, Cell::Running(Some(0.25)));
    }
}
