//! The menu bar, built from the commands' `menu` paths ([`DbeeApp::commands`]: the engine's and
//! the UI-only ones): File, Edit, View, Query and About in that order ([`MENUS`]), then any other
//! top menu a command names, each listing its commands in registry order, a deeper path as a
//! submenu. About lists Check for Updates under the running version (`dbee <version>`), a heading
//! in `label` capitals that takes no focus; the entry is off while any check runs, the automatic
//! one too, with the engine's reason ([`CHECK_RUNNING`]). Edit lists its commands in groups, a
//! line between each: Undo, Redo | Copy, Select All | Apply, Reset. So does File: New Query Tab, Close Tab | Connect, Disconnect | Export Table…,
//! Export Tables…, Import into Table…, Import as New Table… | Export Database…, Import
//! Database… | Quick Search; a group with none of its commands registered leaves no line. The
//! export and import entries say why they are off in plain sentences, Export Table… and Import
//! into Table… are off without a table tab, and Export Tables… without a schema or a table
//! selected in the tree ([`crate::transfers::file_menu`]).
//!
//! An entry shows its label and its shortcut's keys, and is enabled as the command is now;
//! hovering a disabled entry shows why. A menu with a chosen entry (View > Theme) marks it in a
//! column on the left. Clicking an entry runs the command through [`DbeeApp::start`], as
//! a button would, so a `needs…` answer opens its dialog and an error shows as a notice. It runs
//! with the params of its shortcut's row ([`SHORTCUTS`]), so an entry does what its keys do (Copy
//! copies as tab-separated values); without a shortcut, with `{}`.
//!
//! At the bar's right end stands the update button ([`crate::components::update`]) while the
//! session knows a newer release (`update-button`, and `update-retry` after a failed install); it
//! is not drawn when the titles leave it no room. A click runs `app.update`
//! ([`DbeeApp::update_clicked`]).
//!
//! Automation ids: `menu-<Top>` for the top menus (`menu-File`) and `menu-<command id>` for the
//! entries (`menu-tab.newQuery`), with the value `{label, shortcut, why?, checked?}`; a submenu's
//! button is tagged with its path (`menu-View-Theme`), and About's heading `menu-About-version`,
//! with its words as written. Entries are drawn (and tagged) only while their menu is open.

use dbee_engine::cmd::app::CHECK_RUNNING;
use dbee_engine::{CommandInfo, Json};
use egui::containers::menu::MenuBar;
use serde_json::json;

use crate::DbeeApp;
use crate::app::{CHECK_FOR_UPDATES, Origin};
use crate::automation::Tags;
use crate::components::menu::{self, Item};
use crate::components::tooltip::Hint;
use crate::components::update::{RETRY, UpdateButton};
use crate::shortcuts::SHORTCUTS;

/// The top menus that come first, in this order: About last, so that a later top menu never lands
/// between Query and About.
pub const MENUS: &[&str] = &["File", "Edit", "View", "Query", "About"];

/// The params a menu entry runs with: those of its shortcut's row, else `{}`.
pub fn params_for(shortcut: Option<&str>) -> Json {
    shortcut.and_then(|keys| SHORTCUTS.iter().find(|(k, ..)| *k == keys)).map_or_else(|| json!({}), |(_, _, params)| params.clone())
}

/// The entries that open a dialog or a page (the transfers): from a menu they run menu-style,
/// with `dialog: true`; a programmatic call, with full params, never opens one (AGENTS.md).
pub const OPENS_A_DIALOG: &[&str] =
    &["table.export", "schema.exportTables", "query.export", "database.export", "database.import", "table.import", "schema.importNewTable"];

/// The params entry `id` runs with: [`params_for`] its shortcut, and `dialog: true` for one of
/// [`OPENS_A_DIALOG`].
pub fn entry_params(id: &str, shortcut: Option<&str>) -> Json {
    let mut params = params_for(shortcut);
    if OPENS_A_DIALOG.contains(&id)
        && let Some(p) = params.as_object_mut()
    {
        p.insert("dialog".into(), Json::Bool(true));
    }
    params
}

/// The top menus `commands` name: [`MENUS`] first, then the others as they come.
fn tops(commands: &[CommandInfo]) -> Vec<&str> {
    let mut tops: Vec<&str> = MENUS.iter().copied().filter(|m| commands.iter().any(|c| c.menu.first() == Some(m))).collect();
    for c in commands {
        if let Some(top) = c.menu.first()
            && !tops.contains(top)
        {
            tops.push(top);
        }
    }
    tops
}

/// Draws the menu bar ([`menu::bar`]) into `ui` and runs the entry clicked, if any.
pub(crate) fn bar(app: &mut DbeeApp, ui: &mut egui::Ui) {
    // Nothing is taken, so every entry clicked runs here.
    bar_taking(app, ui, &[]);
}

/// [`bar`], except that the entries of `taken` are the caller's: each drawn enabled when its
/// reason is `None`, else off with that reason on hover, and returned when clicked instead of run
/// (the connection screen's File > Connect runs its form's Connect).
pub(crate) fn bar_taking(app: &mut DbeeApp, ui: &mut egui::Ui, taken: &[(&str, Option<&str>)]) -> Option<&'static str> {
    let mut commands = app.commands();
    crate::transfers::file_menu(app.session.state(), app.schema_selected(), &mut commands);
    // Off while any check runs, the automatic one too, with the engine's words for a second one.
    if app.session.running(CHECK_FOR_UPDATES)
        && let Some(c) = commands.iter_mut().find(|c| c.id == CHECK_FOR_UPDATES)
    {
        c.enabled = false;
        c.disabled_reason = Some(CHECK_RUNNING.to_owned());
    }
    for c in &mut commands {
        if let Some((_, why)) = taken.iter().find(|(id, _)| *id == c.id) {
            c.enabled = why.is_none();
            c.disabled_reason = why.map(str::to_owned);
        }
    }
    let mut chosen: Option<&'static str> = None;
    let checked = crate::ui_commands::theme_id(app.theme_choice);
    let update = app.update_look();
    let mut update_clicked = false;
    let tags = &mut app.tags;
    menu::bar(ui, |ui| {
        let row = ui.max_rect();
        let mut titles_right = row.left();
        MenuBar::new().ui(ui, |ui| {
            // The titles stand side by side: each holds its own room around its word.
            ui.spacing_mut().item_spacing.x = 0.0;
            for top in tops(&commands) {
                let (r, _) = menu::bar_title(ui, top, |ui| entries(ui, &commands, &[top], checked, tags, &mut chosen));
                titles_right = titles_right.max(r.rect.right());
                tags.tag(&format!("menu-{top}"), &r);
            }
        });
        let Some(look) = &update else { return };
        let button = UpdateButton::new(look);
        // Short of room after the titles, it is not drawn.
        let Some(shown) = button.show_in_bar(ui, row, titles_right) else { return };
        let mut value = json!({ "state": look.id(), "label": look.words() });
        if let crate::components::update::UpdateLook::Failed { reason } = look {
            value["reason"] = json!(reason);
        }
        tags.tag_value_as("update-button", &shown.main, value, shown.main.sense.senses_click());
        update_clicked = shown.main.clicked();
        if let Some(retry) = &shown.retry {
            tags.tag_value("update-retry", retry, RETRY);
            update_clicked |= retry.clicked();
        }
    });
    if update_clicked {
        let ctx = ui.ctx().clone();
        app.update_clicked(&ctx);
    }
    let id = chosen?;
    if taken.iter().any(|(t, _)| *t == id) {
        return Some(id);
    }
    let shortcut = commands.iter().find(|c| c.id == id).and_then(|c| c.shortcut);
    app.start(id, entry_params(id, shortcut), Origin::Menu);
    None
}

/// One line of an open menu.
enum Row<'a> {
    Entry(&'a CommandInfo),
    /// The submenu of this name, holding the commands whose menu goes deeper.
    Submenu(&'a str),
    Separator,
}

/// The menus drawn in groups with a line between them, each group's commands in its order. A
/// command of such a menu that no group names comes last, in a group of its own.
const GROUPS: &[(&str, &[&[&str]])] = &[
    (
        "File",
        &[
            &["tab.newQuery", "tab.close"],
            &["connection.open", "connection.close"],
            &["table.export", "schema.exportTables", "table.import", "schema.importNewTable"],
            &["database.export", "database.import"],
            &["ui.quickSearch"],
        ],
    ),
    ("Edit", &[&["edit.undo", "edit.redo"], &["clipboard.copy", "selection.all"], &["edit.apply", "edit.reset"]]),
];

/// What menu `path` lists: the commands whose menu is exactly `path`, and a submenu for each
/// deeper path, in registry order, or in the order of its [`GROUPS`].
fn rows<'a>(commands: &'a [CommandInfo], path: &[&str]) -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    let mut subs: Vec<&str> = Vec::new();
    for c in commands {
        if c.menu.len() > path.len() && c.menu.starts_with(path) {
            if let Some(sub) = c.menu.get(path.len())
                && !subs.contains(sub)
            {
                subs.push(sub);
                rows.push(Row::Submenu(sub));
            }
        } else if c.menu == path {
            rows.push(Row::Entry(c));
        }
    }
    let Some((_, order)) = GROUPS.iter().find(|(top, _)| path == [*top]) else { return rows };
    let mut groups: Vec<Vec<Row<'a>>> = order
        .iter()
        .map(|ids| ids.iter().filter_map(|id| commands.iter().find(|c| c.id == *id && c.menu == path).map(Row::Entry)).collect())
        .collect();
    groups.push(rows.into_iter().filter(|row| !matches!(row, Row::Entry(c) if order.iter().any(|ids| ids.contains(&c.id)))).collect());
    let mut grouped = Vec::new();
    for group in groups.into_iter().filter(|g| !g.is_empty()) {
        if !grouped.is_empty() {
            grouped.push(Row::Separator);
        }
        grouped.extend(group);
    }
    grouped
}

/// The entries under menu `path` ([`rows`]); About's under the running version, a heading.
fn entries(ui: &mut egui::Ui, commands: &[CommandInfo], path: &[&str], checked: &str, tags: &mut Tags, chosen: &mut Option<&'static str>) {
    if path == ["About"] {
        // Nothing else in the window names the version once a connection is open, and a check's
        // answer is measured against it.
        let words = format!("dbee {}", env!("CARGO_PKG_VERSION"));
        let r = menu::heading(ui, &words);
        // A menu's first frame is a sizing pass, which reads every widget as disabled.
        tags.tag_value_as("menu-About-version", &r, words, true);
    }
    // A menu holding the chosen entry is a menu of choices: each entry has the mark's column.
    let choices = commands.iter().any(|c| c.menu == path && c.id == checked);
    for row in rows(commands, path) {
        let c = match row {
            Row::Entry(c) => c,
            Row::Submenu(sub) => {
                let deeper: Vec<&str> = path.iter().copied().chain(std::iter::once(sub)).collect();
                let (r, _) = menu::submenu(ui, sub, |ui| entries(ui, commands, &deeper, checked, tags, chosen));
                tags.tag(&format!("menu-{}", deeper.join("-")), &r);
                continue;
            }
            Row::Separator => {
                menu::separator(ui);
                continue;
            }
        };
        let mut item = Item::new(c.label).choice(choices.then_some(c.id == checked));
        if let Some(keys) = c.shortcut {
            item = item.shortcut(keys);
        }
        let mut r = ui.add_enabled(c.enabled, item);
        let mut value = json!({ "label": c.label, "shortcut": c.shortcut });
        if c.id == checked {
            value["checked"] = json!(true);
        }
        if let Some(why) = &c.disabled_reason {
            r = r.hint_disabled(why.as_str());
            value["why"] = json!(why);
        }
        // A menu's first frame is a sizing pass, which reads every widget as disabled.
        tags.tag_value_as(&format!("menu-{}", c.id), &r, value, c.enabled);
        if r.clicked() {
            *chosen = Some(c.id);
            ui.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &'static str, menu: &'static [&'static str]) -> CommandInfo {
        CommandInfo { id, label: id, menu, shortcut: None, params: "{}", enabled: true, disabled_reason: None }
    }

    #[test]
    fn known_menus_come_first_then_the_others() {
        let commands = vec![info("a", &["Tools"]), info("b", &["Query"]), info("c", &["File"]), info("d", &[]), info("e", &["Help"])];
        assert_eq!(tops(&commands), ["File", "Query", "Tools", "Help"]);
    }

    /// Edit, in light and dark: Undo, Redo | Copy, Select All |
    /// Apply, Reset.
    #[test]
    fn the_edit_menu_has_its_groups() {
        let home = dbee_testkit::temp_home(None, None);
        let options = dbee_engine::SessionOptions { config_dir: Some(home.home.join("config")), ..dbee_engine::SessionOptions::default() };
        let app = DbeeApp::new(dbee_engine::Session::new(options).unwrap(), None);
        let commands = app.commands();
        let edit: Vec<&str> = rows(&commands, &["Edit"])
            .iter()
            .map(|row| match row {
                Row::Entry(c) => c.id,
                Row::Submenu(sub) => sub,
                Row::Separator => "|",
            })
            .collect();
        assert_eq!(edit, ["edit.undo", "edit.redo", "|", "clipboard.copy", "selection.all", "|", "edit.apply", "edit.reset"]);
    }

    fn drawn(commands: &[CommandInfo], path: &[&str]) -> Vec<&'static str> {
        rows(commands, path)
            .iter()
            .map(|row| match row {
                Row::Entry(c) => c.id,
                Row::Submenu(_) => "submenu",
                Row::Separator => "|",
            })
            .collect()
    }

    /// File: New Query Tab, Close Tab | Connect, Disconnect | Export Table…, Import into Table…,
    /// Import as New Table… | Export Database…, Import Database… | Quick Search.
    #[test]
    fn the_file_menu_has_its_groups() {
        let home = dbee_testkit::temp_home(None, None);
        let options = dbee_engine::SessionOptions { config_dir: Some(home.home.join("config")), ..dbee_engine::SessionOptions::default() };
        let app = DbeeApp::new(dbee_engine::Session::new(options).unwrap(), None);
        let commands = app.commands();
        assert_eq!(
            drawn(&commands, &["File"]),
            [
                "tab.newQuery",
                "tab.close",
                "|",
                "connection.open",
                "connection.close",
                "|",
                "table.export",
                "schema.exportTables",
                "table.import",
                "schema.importNewTable",
                "|",
                "database.export",
                "database.import",
                "|",
                "ui.quickSearch"
            ]
        );
    }

    /// A group none of whose commands is registered leaves no line behind (stub commands: the
    /// transfer groups missing).
    #[test]
    fn a_group_with_no_registered_command_draws_no_separator() {
        let commands = vec![info("ui.quickSearch", &["File"]), info("tab.newQuery", &["File"]), info("connection.open", &["File"])];
        assert_eq!(drawn(&commands, &["File"]), ["tab.newQuery", "|", "connection.open", "|", "ui.quickSearch"]);
        let only = vec![info("ui.quickSearch", &["File"])];
        assert_eq!(drawn(&only, &["File"]), ["ui.quickSearch"]);
    }

    #[test]
    fn an_entry_runs_with_its_shortcut_params() {
        assert_eq!(params_for(Some("Ctrl+C")), json!({ "format": "tsv" }));
        assert_eq!(params_for(Some("Ctrl+Shift+Enter")), json!({ "current": true }));
        assert_eq!(params_for(Some("Ctrl+T")), json!({}));
        assert_eq!(params_for(None), json!({}));
        assert_eq!(params_for(Some("Hyper+Q")), json!({}));
    }

    #[test]
    fn a_transfer_entry_runs_menu_style() {
        for id in OPENS_A_DIALOG {
            assert_eq!(entry_params(id, None), json!({ "dialog": true }), "{id}");
        }
        assert_eq!(entry_params("tab.newQuery", Some("Ctrl+T")), json!({}));
    }
}
