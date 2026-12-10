//! UI-only commands: what only the window can do. They are listed with the engine's commands
//! (`engine.commands`, the menus) and run the same way, through [`DbeeApp::run`] or
//! `engine.execute`; they are not journaled.
//!
//! - `ui.quickSearch` (Ctrl+P): opens the quick search over either screen → `{open: true}`.
//! - `ui.toggleValuePanel`: hides or shows the value panel → `{visible}`.
//! - `ui.toggleValueWrap` (View > Wrap Values, the value panel's WRAP): wraps the value panel's
//!   text at its width, or stops wrapping it (it then scrolls sideways) → `{wrap}`. One setting
//!   for the window, for the session.
//! - `ui.themeSystem`, `ui.themeLight`, `ui.themeDark` (View > Theme): choose how the window is
//!   coloured and keep the choice → `{choice, mode}`; `System` follows what the desktop said at
//!   startup. A choice that cannot be kept still applies, and a notice says so.
//! - `clipboard.copy {format}` (Ctrl+C `tsv`, Ctrl+Shift+C `tsvHeader`, the grid's menu): runs
//!   `copy.selection`, puts its text on the clipboard and shows "Copied n rows" →
//!   `{rows, columns, bytes}` (`bytes`: the length of the text). The text itself is not in the
//!   result: it can be large, and it is cell values. A copy whose text would pass the limit
//!   (`COPY_MAX_BYTES`) is `Disabled` with the engine's reason, which a shortcut or the menu shows
//!   as a notice.
//! - `clipboard.copyValue` (the value panel's COPY): runs `value.copy` and puts the whole value
//!   shown in the panel, as stored (a selected row as Copy as JSON writes it), on the clipboard →
//!   `{bytes}`, with no notice (COPY says ✓ COPIED). `Disabled` with `value.copy`'s reason: nothing
//!   selected, NULL, or more than `COPY_MAX_BYTES`.
//! - `ui.showInFolder {path}` (an export's notice's OPEN FOLDER): shows the file in the desktop's
//!   file manager, selected where the system can, else its folder → `{shown: true}`; a path that
//!   is not whole, or whose folder is not there, is `BadParams`; an opener that does not start is
//!   an error the notice says (`dbee couldn't open the folder: …`). An isolated run refuses a path
//!   outside its own folders (`config`), only keeps the path it may show, and a test's stand-in
//!   browser is handed it ([`crate::browser::FOLDER`]).
//! - `ui.showOutput {title?, text?, command?, output?, dropped?}` or `{title?, text?, statement,
//!   line?, file?, whatToDo?}` (a failure's DETAILS): shows a tool's command line
//!   and output, or the statement an import stopped at, in the tool-output dialog →
//!   `{shown: true}`; none of a command, an output and a statement is `BadParams`. While another
//!   dialog is open it is `busy` and that dialog stays.
//! - `clipboard.copyName {schema, table}` (the tree's Copy name): puts the relation's name as
//!   written, without its schema and unquoted, on the clipboard and shows "Copied <name>" →
//!   `{text, bytes}`. It reads the active connection's catalog, so a lost connection still copies;
//!   no connection is `Disabled`, a table the catalog doesn't have is `BadParams`.

use std::sync::Arc;

use dbee_config::ThemeChoice;
use dbee_core::TableRef;
use dbee_engine::cmd::{NOT_CONNECTED, connected};
use dbee_engine::{CommandInfo, EngineError, Json, Outcome, Which};
use serde_json::json;

use crate::DbeeApp;
use crate::components::toast::Kind;
use crate::theme::Words;

/// One UI-only command; the same fields as the engine's `CommandSpec`.
pub struct UiCommand {
    pub id: &'static str,
    pub label: &'static str,
    pub menu: &'static [&'static str],
    pub shortcut: Option<&'static str>,
    pub params: &'static str,
    pub enabled: fn(&DbeeApp) -> Result<(), String>,
    run: fn(&mut DbeeApp, Json) -> Result<Outcome, EngineError>,
}

const COPY: &str = "clipboard.copy";
const COPY_VALUE: &str = "clipboard.copyValue";
const COPY_NAME: &str = "clipboard.copyName";

pub const UI_COMMANDS: &[UiCommand] = &[
    UiCommand {
        id: "ui.quickSearch",
        label: "Quick Search",
        menu: &["File"],
        shortcut: Some("Ctrl+P"),
        params: "{} -> {open}",
        enabled: |app| match &app.view.dialog {
            Some(_) => Err("a dialog is open; close it first".into()),
            None => Ok(()),
        },
        run: quick_search,
    },
    UiCommand {
        id: "ui.toggleValuePanel",
        label: "Toggle Value Panel",
        menu: &["View"],
        shortcut: None,
        params: "{} -> {visible}",
        enabled: |_| Ok(()),
        run: toggle_value_panel,
    },
    UiCommand {
        id: "ui.toggleValueWrap",
        label: "Wrap Values",
        menu: &["View"],
        shortcut: None,
        params: "{} -> {wrap}",
        enabled: |_| Ok(()),
        run: toggle_value_wrap,
    },
    UiCommand {
        id: "ui.themeSystem",
        label: "System",
        menu: &["View", "Theme"],
        shortcut: None,
        params: "{} -> {choice, mode}",
        enabled: |_| Ok(()),
        run: |app, _| choose(app, ThemeChoice::System),
    },
    UiCommand {
        id: "ui.themeLight",
        label: "Light",
        menu: &["View", "Theme"],
        shortcut: None,
        params: "{} -> {choice, mode}",
        enabled: |_| Ok(()),
        run: |app, _| choose(app, ThemeChoice::Light),
    },
    UiCommand {
        id: "ui.themeDark",
        label: "Dark",
        menu: &["View", "Theme"],
        shortcut: None,
        params: "{} -> {choice, mode}",
        enabled: |_| Ok(()),
        run: |app, _| choose(app, ThemeChoice::Dark),
    },
    UiCommand {
        id: COPY,
        label: "Copy",
        menu: &["Edit"],
        shortcut: Some("Ctrl+C"),
        params: "{format: \"tsv\" | \"tsvHeader\" | \"csv\" | \"json\" | \"markdown\"} -> {rows, columns, bytes}; the text goes to the clipboard",
        enabled: |_| Ok(()),
        run: copy,
    },
    UiCommand {
        id: COPY_VALUE,
        label: "Copy Value",
        // The value panel's COPY.
        menu: &[],
        shortcut: None,
        params: "{} -> {bytes}; the value panel's value, whole and as stored, goes to the clipboard",
        enabled: |app| app.session.enabled("value.copy"),
        run: copy_value,
    },
    UiCommand {
        id: "ui.showInFolder",
        label: "Show in Folder",
        // An export's notice's OPEN FOLDER.
        menu: &[],
        shortcut: None,
        params: "{path} -> {shown}; the file shows in the desktop's file manager",
        enabled: |_| Ok(()),
        run: show_in_folder,
    },
    UiCommand {
        id: crate::output_dialog::SHOW_OUTPUT,
        label: "Show Output",
        // A failure's DETAILS.
        menu: &[],
        shortcut: None,
        params: "{title?, text?, command?, output?, dropped?} | {title?, text?, statement, line?, file?, whatToDo?} -> {shown}; the dialog shows the tool's command and output, or the statement",
        enabled: |_| Ok(()),
        run: show_output,
    },
    UiCommand {
        id: COPY_NAME,
        label: "Copy Name",
        // The tree's Copy name; its Ctrl+C is the tree's while a table row has the keyboard.
        menu: &[],
        shortcut: None,
        params: "{schema, table} -> {text, bytes}; the name goes to the clipboard",
        enabled: |app| connected(&app.session),
        run: copy_name,
    },
];

/// The UI-only command `id`.
pub fn find(id: &str) -> Option<&'static UiCommand> {
    UI_COMMANDS.iter().find(|c| c.id == id)
}

/// The UI-only commands as `engine.commands` lists them. `engine` is the engine's list, which
/// `clipboard.copy` takes its enabled state from (`copy.selection`).
pub fn infos(app: &DbeeApp, engine: &[CommandInfo]) -> Vec<CommandInfo> {
    UI_COMMANDS
        .iter()
        .map(|c| {
            let enabled = if c.id == COPY {
                match engine.iter().find(|e| e.id == "copy.selection") {
                    Some(e) if !e.enabled => Err(e.disabled_reason.clone().unwrap_or_default()),
                    _ => Ok(()),
                }
            } else {
                (c.enabled)(app)
            };
            CommandInfo {
                id: c.id,
                label: c.label,
                menu: c.menu,
                shortcut: c.shortcut,
                params: c.params,
                enabled: enabled.is_ok(),
                disabled_reason: enabled.err(),
            }
        })
        .collect()
}

/// Runs `c` as `Session::execute` runs an engine command: the enabled check, then params, which
/// must be an object (`null` counts as `{}`).
pub(crate) fn run(app: &mut DbeeApp, c: &UiCommand, params: Json) -> Result<Outcome, EngineError> {
    (c.enabled)(app).map_err(|why| EngineError::Disabled { id: c.id.to_string(), why })?;
    let params = match params {
        Json::Null => json!({}),
        p @ Json::Object(_) => p,
        _ => return Err(EngineError::BadParams { id: c.id.to_string(), msg: "params must be a JSON object".into() }),
    };
    (c.run)(app, params)
}

/// Why what would open a dialog waits: another dialog keeps what is typed in it.
pub(crate) const DIALOG_OPEN: &str = "another dialog is open: close it first";

fn show_output(app: &mut DbeeApp, params: Json) -> Result<Outcome, EngineError> {
    let out = crate::output_dialog::Output::from(&params)?;
    // Another dialog keeps what is typed in it: the output waits until it is closed.
    if app.view.dialog.as_ref().is_some_and(|d| !matches!(d, crate::dialogs::Dialog::Output(_))) {
        return Err(EngineError::Busy(DIALOG_OPEN.into()));
    }
    app.view.dialog = Some(crate::dialogs::Dialog::Output(Box::new(out)));
    Ok(Outcome::Done(json!({ "shown": true })))
}

fn show_in_folder(app: &mut DbeeApp, params: Json) -> Result<Outcome, EngineError> {
    let bad = |msg: &str| EngineError::BadParams { id: "ui.showInFolder".into(), msg: msg.into() };
    let path = std::path::PathBuf::from(params["path"].as_str().ok_or_else(|| bad("`path` is required (a whole path)"))?);
    if !path.is_absolute() || !path.parent().is_some_and(std::path::Path::is_dir) {
        return Err(bad("`path` must be a whole path in a folder that is there"));
    }
    // An isolated run shows only what lies in its own folders.
    if let Some(allowed) = app.session.allowed_dirs() {
        dbee_engine::allowed_file(allowed, &path).map_err(|e| EngineError::Db {
            code: "config",
            message: e.to_string(),
            data: json!({ "path": path }),
        })?;
    }
    app.show_in_folder(&path).map_err(|why| EngineError::Db {
        code: "opener",
        message: format!("dbee couldn't open the folder: {why}."),
        data: json!({ "path": path }),
    })?;
    Ok(Outcome::Done(json!({ "shown": true })))
}

fn quick_search(app: &mut DbeeApp, _: Json) -> Result<Outcome, EngineError> {
    app.view.quick.show_new(app.session.state());
    Ok(Outcome::Done(json!({ "open": true })))
}

fn toggle_value_panel(app: &mut DbeeApp, _: Json) -> Result<Outcome, EngineError> {
    app.view.value_panel = !app.view.value_panel;
    Ok(Outcome::Done(json!({ "visible": app.view.value_panel })))
}

fn toggle_value_wrap(app: &mut DbeeApp, _: Json) -> Result<Outcome, EngineError> {
    app.view.value_wrap = !app.view.value_wrap;
    Ok(Outcome::Done(json!({ "wrap": app.view.value_wrap })))
}

/// The command id of `choice`, which the menu marks.
pub(crate) fn theme_id(choice: ThemeChoice) -> &'static str {
    match choice {
        ThemeChoice::System => "ui.themeSystem",
        ThemeChoice::Light => "ui.themeLight",
        ThemeChoice::Dark => "ui.themeDark",
    }
}

fn choose(app: &mut DbeeApp, choice: ThemeChoice) -> Result<Outcome, EngineError> {
    app.choose_theme(choice);
    let mode = if app.mode() == egui::Theme::Dark { "dark" } else { "light" };
    Ok(Outcome::Done(json!({ "choice": choice.as_str(), "mode": mode })))
}

fn copy(app: &mut DbeeApp, params: Json) -> Result<Outcome, EngineError> {
    let rename = |e: EngineError| match e {
        EngineError::Disabled { why, .. } => EngineError::Disabled { id: COPY.into(), why },
        EngineError::BadParams { msg, .. } => EngineError::BadParams { id: COPY.into(), msg },
        other => other,
    };
    let done = match app.session.execute("copy.selection", params).map_err(rename)? {
        Outcome::Done(v) => v,
        Outcome::Started(_) => return Err(EngineError::Internal { id: COPY.into(), msg: "copy.selection started a job".into() }),
    };
    let Json::Object(mut done) = done else {
        return Err(EngineError::Internal { id: COPY.into(), msg: "copy.selection returned no object".into() });
    };
    let rows = done.remove("rows").unwrap_or(Json::Null);
    let bytes = match done.remove("text") {
        Some(Json::String(text)) => {
            let n = text.len();
            app.copy_text(text);
            n
        }
        _ => 0,
    };
    app.notice_again(Kind::Success, copied_notice(rows.as_u64().unwrap_or(0)));
    Ok(Outcome::Done(json!({ "rows": rows, "columns": done.remove("columns").unwrap_or(Json::Null), "bytes": bytes })))
}

fn copy_value(app: &mut DbeeApp, _: Json) -> Result<Outcome, EngineError> {
    let rename = |e: EngineError| match e {
        EngineError::Disabled { why, .. } => EngineError::Disabled { id: COPY_VALUE.into(), why },
        other => other,
    };
    let done = match app.session.execute("value.copy", json!({})).map_err(rename)? {
        Outcome::Done(v) => v,
        Outcome::Started(_) => return Err(EngineError::Internal { id: COPY_VALUE.into(), msg: "value.copy started a job".into() }),
    };
    let Json::Object(mut done) = done else {
        return Err(EngineError::Internal { id: COPY_VALUE.into(), msg: "value.copy returned no object".into() });
    };
    let Some(Json::String(text)) = done.remove("text") else {
        return Err(EngineError::Internal { id: COPY_VALUE.into(), msg: "value.copy returned no text".into() });
    };
    let bytes = text.len();
    app.copy_text(text);
    Ok(Outcome::Done(json!({ "bytes": bytes })))
}

fn copy_name(app: &mut DbeeApp, params: Json) -> Result<Outcome, EngineError> {
    let bad = |msg: String| EngineError::BadParams { id: COPY_NAME.into(), msg };
    let text = |k: &str| params.get(k).and_then(Json::as_str).map(str::to_string);
    let (Some(schema), Some(table)) = (text("schema"), text("table")) else {
        return Err(bad("schema and table are needed".into()));
    };
    let catalog = app.session.state().connection(Which::Active).map(|c| Arc::clone(&c.catalog));
    let catalog = catalog.ok_or_else(|| EngineError::Disabled { id: COPY_NAME.into(), why: NOT_CONNECTED.into() })?;
    let wanted = TableRef { schema, name: table };
    let Some(info) = catalog.table(&wanted) else {
        return Err(bad(format!("no table {}.{} in the catalog: refresh the schema for a new one", wanted.schema, wanted.name)));
    };
    let name = info.table.name.clone();
    let bytes = name.len();
    app.notice_again(Kind::Success, copied_name_notice(&name));
    app.copy_text(name.clone());
    Ok(Outcome::Done(json!({ "text": name, "bytes": bytes })))
}

/// The notice after a name copy: `Copied orders`, the name in `data` as written.
pub(crate) fn copied_name_notice(name: &str) -> Words {
    Words::from("Copied ").name(name)
}

/// The notice after a grid copy: `Copied 1 row`, `Copied 1,250 rows`.
pub(crate) fn copied_notice(rows: u64) -> Words {
    let unit = if rows == 1 { "row" } else { "rows" };
    Words::from("Copied ").name(crate::tree::thousands(rows)).plain(format!(" {unit}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copy_notice_counts_rows() {
        assert_eq!(copied_notice(1).to_string(), "Copied 1 row");
        assert_eq!(copied_notice(0).to_string(), "Copied 0 rows");
        assert_eq!(copied_notice(2).to_string(), "Copied 2 rows");
        assert_eq!(copied_notice(10_000).to_string(), "Copied 10,000 rows");
    }

    #[test]
    fn the_copy_name_notice_names_it_as_written() {
        let words = copied_name_notice("Other Ödd");
        assert_eq!(words.to_string(), "Copied Other Ödd");
        assert_eq!(words, Words::from("Copied ").name("Other Ödd"), "the name is a `data` piece");
    }
}
