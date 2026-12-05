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
//! No file was written.`, until closed; a cancel nothing.

use dbee_engine::cmd::query::NO_RESULT;
use dbee_engine::cmd::{LOST, NOT_CONNECTED, READ_ONLY};
use std::time::Duration;

use dbee_engine::transfers::{EXPORT_RUNNING, IMPORT_RUNNING, Transfer};
use dbee_engine::{CommandInfo, EngineError, Json, State, Tab};
use serde_json::json;

use crate::app::{Notice, sentence};
use crate::components::status::{self, Activity, Share, Step};
use crate::components::table_bars::Cell;
use crate::components::toast::Kind;
use crate::theme::Words;
use crate::tree::thousands;

/// Why Export Table… and Import into Table… are off without a table tab.
pub(crate) const OPEN_TABLE_FIRST: &str = "Open a table first.";

/// The commands of the export and import entries (menus and right-click), whose reasons [`words`] says.
pub(crate) const ENTRIES: &[&str] =
    &["table.export", "table.import", "schema.exportTables", "schema.importNewTable", "query.export", "database.export", "database.import"];

/// Why a query result's export is off while its query runs: the result bar's EXPORT and Query ▸
/// Export Result… alike.
pub(crate) const WAIT_FOR_THE_QUERY: &str = "Wait for the query to finish.";

/// The commands that act on the active table tab from the File menu.
const ON_TABLE_TAB: &[&str] = &["table.export", "table.import"];

/// An engine reason in plain words: `read-only connection` → `This connection is read-only.`,
/// `an export is running` → `An export is already running.`; a reason it doesn't know, as a sentence.
pub(crate) fn words(reason: &str) -> String {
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
/// Import into Table… off with [`OPEN_TABLE_FIRST`] while no table tab is active, and Export
/// Result… with [`WAIT_FOR_THE_QUERY`] while the active query tab runs, as the result bar's EXPORT
/// (an engine reason, such as no connection, comes first).
pub(crate) fn file_menu(state: &State, commands: &mut [CommandInfo]) {
    let table_tab = matches!(state.active_tab(), Some(Tab::Table(_)));
    let query_runs = matches!(state.active_tab(), Some(Tab::Query(q)) if q.running.is_some());
    for c in commands.iter_mut().filter(|c| ENTRIES.contains(&c.id)) {
        if c.enabled && !table_tab && ON_TABLE_TAB.contains(&c.id) {
            c.enabled = false;
            c.disabled_reason = Some(OPEN_TABLE_FIRST.into());
        } else if c.enabled && query_runs && c.id == "query.export" {
            c.enabled = false;
            c.disabled_reason = Some(WAIT_FOR_THE_QUERY.into());
        } else if let Some(why) = c.disabled_reason.take() {
            c.disabled_reason = Some(words(&why));
        }
    }
}

/// The command that cancels a transfer of this kind.
pub(crate) fn cancel_command(export: bool) -> &'static str {
    if export { "export.cancel" } else { "import.cancel" }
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

/// The footer's activity for `t`, which has run `elapsed` (shown only from 300 ms on, by the
/// caller), and the command its CANCEL runs: none while it undoes. `whole` names
/// a database export's database and tool in the hover.
pub(crate) fn activity(t: &Transfer, whole: Option<&Whole>, elapsed: Duration) -> (Activity, Option<&'static str>) {
    let s = t.summary();
    let count = |key: &str| s[key].as_u64();
    let share = match (count("itemsDone"), count("itemsTotal")) {
        (Some(done), Some(total)) => Some(Share::Items { done, total }),
        _ => s["share"].as_f64().map(|part| Share::Part(part as f32)),
    };
    let step = s["step"].as_str().and_then(|code| match code {
        "committing" => Some(Step::Committing),
        "swapping" => Some(Step::Swapping),
        "undoing" => Some(Step::Undoing),
        "cleaning" => Some(Step::Cleaning),
        _ => None,
    });
    let object = s["object"].as_str().map(str::to_owned);
    let export = t.kind.is_export();
    let shown = status::Transfer {
        elapsed: Some(elapsed),
        share,
        object: object.clone(),
        step,
        stopping: s["stopping"] == true,
        sentence: hover(t, whole, object.as_deref(), count("rows"), count("total"), share),
        step_hover: String::new(),
    };
    let cancel = (step != Some(Step::Undoing)).then(|| cancel_command(export));
    (if export { Activity::Exporting(shown) } else { Activity::Importing(shown) }, cancel)
}

/// The sentence the footer's word reads on hover: `Exporting 12,400 of 48,210 rows to
/// orders.csv.`, `Exporting to orders.csv: 12,400 rows so far.`, `Exporting shop to shop.dump
/// with pg_dump 18.7: public.orders, 12 of 48.`, `Importing prices.csv: 41%.`
fn hover(t: &Transfer, whole: Option<&Whole>, object: Option<&str>, rows: Option<u64>, total: Option<u64>, share: Option<Share>) -> String {
    let export = t.kind.is_export();
    let file = t.file.as_ref().and_then(|f| f.file_name()).map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    let verb = match whole {
        Some(w) if !w.database.is_empty() => format!("Exporting {}", w.database),
        _ if export => "Exporting".to_owned(),
        _ => "Importing".to_owned(),
    };
    let with = whole.and_then(|w| w.tool.as_deref()).map(|tool| format!(" with {tool}")).unwrap_or_default();
    let to = match (export, file.is_empty()) {
        (_, true) => with,
        (true, false) => format!(" to {file}{with}"),
        (false, false) => format!(" {file}"),
    };
    match (share, object) {
        (Some(Share::Items { done, total }), Some(o)) => format!("{verb}{to}: {o}, {done} of {total}."),
        (Some(Share::Items { done, total }), None) => format!("{verb}{to}: {done} of {total}."),
        _ if !export => match share {
            Some(s) => format!("{verb}{to}: {}.", s.words()),
            None => format!("{verb}{to}."),
        },
        _ => match (rows, total) {
            (Some(rows), Some(total)) => format!("{verb} {} of {} rows{to}.", thousands(rows), thousands(total)),
            (Some(rows), None) => format!("{verb}{to}: {} rows so far.", thousands(rows)),
            _ => format!("{verb}{to}."),
        },
    }
}

/// The commands whose job is one export: a file, a folder of files (several tables), or a
/// database's file.
const EXPORTS: &[&str] = &["table.export", "query.export", "schema.exportTables", "database.export"];

/// The notice for the end of `command`'s job, run with `params`, with `result`, when the command
/// is an export (`database` names the database a database export wrote): `Some(None)` says
/// nothing (a cancel), `None` is not an export's.
pub(crate) fn ended(command: &str, params: &Json, result: &Result<Json, EngineError>, database: &str, last: Option<&Json>) -> Option<Option<Notice>> {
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
            let text = Words::from(format!("Exported {tables}, {rows}, to ")).name(name);
            Some(warned(Notice::new(Kind::Success, text).action("Open folder", "ui.showInFolder", json!({ "path": folder })), done))
        }
        Ok(done) => {
            let path = done["path"].as_str().unwrap_or_default();
            let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let rows = done["rows"].as_u64().unwrap_or(0);
            let count = if rows == 1 { "1 row".to_owned() } else { format!("{} rows", thousands(rows)) };
            let text = Words::from(format!("Exported {count} to ")).name(name);
            Some(warned(Notice::new(Kind::Success, text).action("Open folder", "ui.showInFolder", json!({ "path": path })), done))
        }
        Err(e) if e.code() == "cancelled" => None,
        Err(e) => {
            let why = crate::connections::tilde_in(&e.to_string());
            let why = why.trim().trim_end_matches('.');
            Some(Notice::new(Kind::Error, format!("The export failed: {}. No file was written.", lower_first(why))).stays())
        }
    })
}

/// `notice` with the warnings of a finished export's result (`warnings`: `{code, object?,
/// message}`), one line each under its text; a notice with warnings stays until closed.
fn warned(notice: Notice, done: &Json) -> Notice {
    done["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .fold(notice, |n, w| n.warning(w["code"].as_str().unwrap_or_default(), w["object"].as_str(), w["message"].as_str().unwrap_or_default()))
}

/// What every failed export's line ends with.
const NONE_WRITTEN: &str = " No file was written.";

/// A failed database export's notice, until closed: why, in [`database_failure`]'s words, and
/// DETAILS when a tool ran for it: the session's `lastTransfer` (`last`) for this failure holds
/// its command line and output, which DETAILS opens ([`crate::output_dialog`]). The notice keeps
/// them, so a later transfer's outcome does not change what its DETAILS shows.
fn database_failed(e: &EngineError, database: &str, last: Option<&Json>) -> Notice {
    let text = database_failure(e.code(), &e.data(), &e.to_string(), database);
    let mut notice = Notice::new(Kind::Error, text.clone()).stays();
    let ran = last.filter(|l| l["code"] == e.code() && (l["command"].is_string() || l["output"].is_string()));
    if let Some(last) = ran {
        let params = json!({ "title": "The export failed", "text": text.to_string(), "command": last["command"], "output": last["output"] });
        notice = notice.action("Details", crate::output_dialog::SHOW_OUTPUT, params);
    }
    notice
}

/// Why a database export failed, from the engine's error `code`, `data` and `message`: a tool
/// failure whose cause the engine knows (`known`, about `object`) in its own words, else the
/// tool's first line; a tool gone since the dialog, or refused, as the dialog says it; any other
/// error its message.
fn database_failure(code: &str, data: &Json, message: &str, database: &str) -> Words {
    let text = |key: &str| data[key].as_str().map(str::trim).filter(|s| !s.is_empty());
    match code {
        "toolFailed" => {
            let tool = text("tool").unwrap_or("The tool");
            let object = text("object");
            match (text("known"), object) {
                (Some("connectionLost"), _) => Words::default().name(tool).plain(" lost the connection to the server.").plain(NONE_WRITTEN),
                (Some("diskFull"), _) => Words::from("The disk is full.").plain(NONE_WRITTEN),
                (Some("lockTimeout"), Some(table)) => Words::default().name(table).plain(" is in use by another session.").plain(NONE_WRITTEN),
                (Some("lockTimeout"), None) => Words::from("A table is in use by another session.").plain(NONE_WRITTEN),
                (Some("deadlock"), _) => {
                    Words::from("The export ran into another session's changes (a deadlock).").plain(NONE_WRITTEN).plain(" Try again.")
                }
                (Some("authPlugin"), _) => {
                    Words::default().name(tool).plain(" can't log in to this server with its authentication method.").plain(NONE_WRITTEN)
                }
                (Some("passwordWrong"), Some(user)) => Words::from("The server refused the password of ").name(user).plain(".").plain(NONE_WRITTEN),
                (Some("passwordWrong"), None) => Words::from("The server refused the password.").plain(NONE_WRITTEN),
                (Some("databaseMissing"), named) => {
                    Words::from("The database ").name(named.unwrap_or(database)).plain(" isn't on the server.").plain(NONE_WRITTEN)
                }
                _ => {
                    let line = text("firstLine").unwrap_or(message.trim());
                    failed_with(database, line)
                }
            }
        }
        "toolMissing" => {
            let tool = data["needs"]["tool"].as_str().filter(|t| !t.is_empty()).unwrap_or("the tool");
            let at_least = data["needs"]["atLeast"].as_str().map(|v| format!(" {v}")).unwrap_or_default();
            Words::from("dbee can't find ").name(tool).plain(format!("{at_least} any more.")).plain(NONE_WRITTEN)
        }
        "toolRefused" => {
            let (why, what) =
                (data["why"]["message"].as_str().unwrap_or(message).trim(), data["whatToDo"]["message"].as_str().unwrap_or_default().trim());
            crate::app::warning_words(None, if what.is_empty() { why.to_owned() } else { format!("{why} {what}") }.as_str())
        }
        _ => failed_with(database, &lower_first(message.trim())),
    }
}

/// `The export of `shop` failed: <why>. No file was written.`
fn failed_with(database: &str, why: &str) -> Words {
    let why = why.trim().trim_end_matches('.');
    if why.is_empty() {
        return Words::from("The export of ").name(database).plain(" failed.").plain(NONE_WRITTEN);
    }
    Words::from("The export of ").name(database).plain(format!(" failed: {why}.")).plain(NONE_WRITTEN)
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
}

/// Why EXPORT is off while its export stops.
const STOPPING: &str = "The export is stopping.";

impl ExportCell {
    pub(crate) fn off(why: String) -> ExportCell {
        ExportCell { cell: Cell::Off, why: Some(why), hover: None, job: None, command: "" }
    }

    pub(crate) fn ready(command: &'static str) -> ExportCell {
        ExportCell { cell: Cell::Ready, why: None, hover: None, job: None, command }
    }

    /// Running export `t`, which the cell's `command` started; off while it stops.
    pub(crate) fn running(t: &Transfer, command: &'static str) -> ExportCell {
        if t.summary()["stopping"] == true {
            return ExportCell::off(STOPPING.into());
        }
        let (shown, _) = activity(t, None, Duration::ZERO);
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
        ExportCell { cell: Cell::Running(share), why: None, hover: Some(hover), job: Some(t.job), command }
    }

    /// What a click runs: CANCEL while running, else the command with `params` (its dialog).
    pub(crate) fn click(&self, params: Json) -> Option<(&'static str, Json)> {
        match (self.cell, self.job) {
            (Cell::Off, _) => None,
            (_, Some(job)) => Some(("export.cancel", json!({ "job": job }))),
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
        tags.tag_value_as(id, &r, json!({ "state": state, "share": share }), self.cell != Cell::Off);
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
    }

    /// DETAILS shows only when the tool ran: it carries the toast's line, the command and the
    /// output the session kept for this failure (`lastTransfer`).
    #[test]
    fn details_open_the_tools_command_and_output() {
        let last = json!({ "code": "toolFailed", "message": "m", "command": "pg_dump --file=/x shop", "output": "pg_dump: a\npg_dump: error: b" });
        let notice = failed("toolFailed", "pg_dump: error: b", tool_failed(None, None), Some(last));
        let action = notice.action.unwrap_or_else(|| panic!("DETAILS"));
        assert_eq!((action.label.as_str(), action.command), ("Details", crate::output_dialog::SHOW_OUTPUT));
        assert_eq!(action.params["command"], json!("pg_dump --file=/x shop"));
        assert_eq!(action.params["output"], json!("pg_dump: a\npg_dump: error: b"));
        assert_eq!(action.params["text"], json!(notice.text.to_string()));
        let no_tool = failed("toolMissing", "m", json!({ "needs": { "tool": "pg_dump", "atLeast": "18" } }), Some(json!({ "code": "toolMissing" })));
        assert!(no_tool.action.is_none(), "nothing ran: no DETAILS");
        let other = Some(json!({ "code": "file", "command": "pg_dump", "output": "x" }));
        assert!(failed("toolFailed", "m", tool_failed(None, None), other).action.is_none(), "another failure's output is not this one's");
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

    /// A failed export names a file in the home folder with `~`, as the dialog's FILE does.
    #[test]
    fn a_failed_exports_path_is_written_with_a_tilde() {
        let Some(home) = dbee_config::home_dir() else { return };
        let path = home.join("ro").join("x.csv");
        let e = EngineError::Db { code: "file", message: format!("{} cannot be written: Permission denied", path.display()), data: json!({}) };
        let notice = ended("table.export", &json!({}), &Err(e), "", None).flatten().unwrap_or_else(|| panic!("a notice"));
        assert_eq!(notice.text.to_string(), "The export failed: ~/ro/x.csv cannot be written: Permission denied. No file was written.");
    }

    #[test]
    fn engine_reasons_read_as_m4_sentences() {
        assert_eq!(words(READ_ONLY), "This connection is read-only.");
        assert_eq!(words(EXPORT_RUNNING), "An export is already running.");
        assert_eq!(words(IMPORT_RUNNING), "An import is already running.");
        assert_eq!(words(NOT_CONNECTED), "Not connected.");
        assert_eq!(words(NO_RESULT), "Run the query first.");
        assert_eq!(words("comes later in M4"), "Comes later in M4.");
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
            info("database.export", Some(EXPORT_RUNNING)),
            info("tab.close", Some("no tab is open")),
        ];
        file_menu(session.state(), &mut commands);
        let got: Vec<(&str, bool, Option<&str>)> = commands.iter().map(|c| (c.id, c.enabled, c.disabled_reason.as_deref())).collect();
        assert_eq!(
            got,
            [
                ("table.export", false, Some(OPEN_TABLE_FIRST)),
                ("table.import", false, Some("This connection is read-only.")),
                ("schema.importNewTable", true, None),
                ("database.export", false, Some("An export is already running.")),
                ("tab.close", false, Some("no tab is open")),
            ]
        );
    }
}
