//! The window's side of M4's exports and imports: the words their entries say when they are off
//! (flows §1, flows-db §1.2 and §8), shared by the File menu, the tree's right-click menus and the
//! bar buttons.
//!
//! The engine says why a command can't run in short codes (`read-only connection`, `an export is
//! running`); M4's entries say it in plain sentences, on hover only ([`words`]). The File menu's
//! Export Table… and Import into Table… act on the active table tab, which the engine's `enabled`
//! does not ask for (a call naming `schema` and `table` needs none), so the window greys them
//! itself without one ([`file_menu`]).

use dbee_engine::cmd::{LOST, NOT_CONNECTED, READ_ONLY};
use dbee_engine::transfers::{EXPORT_RUNNING, IMPORT_RUNNING};
use dbee_engine::{CommandInfo, State, Tab};

use crate::app::sentence;

/// Why Export Table… and Import into Table… are off without a table tab.
pub(crate) const OPEN_TABLE_FIRST: &str = "Open a table first.";

/// The commands of M4's entries (menus and right-click), whose reasons [`words`] says.
pub(crate) const ENTRIES: &[&str] =
    &["table.export", "table.import", "schema.exportTables", "schema.importNewTable", "query.export", "database.export", "database.import"];

/// The commands that act on the active table tab from the File menu.
const ON_TABLE_TAB: &[&str] = &["table.export", "table.import"];

/// An engine reason in M4's words: `read-only connection` → `This connection is read-only.`; a
/// reason it doesn't know, as a sentence.
pub(crate) fn words(reason: &str) -> String {
    match reason {
        READ_ONLY => "This connection is read-only.".into(),
        EXPORT_RUNNING => "An export is running.".into(),
        IMPORT_RUNNING => "An import is running.".into(),
        NOT_CONNECTED => "Not connected.".into(),
        LOST => "The connection is lost: reconnect first.".into(),
        other => sentence(other),
    }
}

/// The File menu's M4 entries as the window shows them: each reason in M4's words, and Export
/// Table… and Import into Table… off with [`OPEN_TABLE_FIRST`] while no table tab is active (an
/// engine reason, such as no connection, comes first).
pub(crate) fn file_menu(state: &State, commands: &mut [CommandInfo]) {
    let table_tab = matches!(state.active_tab(), Some(Tab::Table(_)));
    for c in commands.iter_mut().filter(|c| ENTRIES.contains(&c.id)) {
        if c.enabled && !table_tab && ON_TABLE_TAB.contains(&c.id) {
            c.enabled = false;
            c.disabled_reason = Some(OPEN_TABLE_FIRST.into());
        } else if let Some(why) = c.disabled_reason.take() {
            c.disabled_reason = Some(words(&why));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_reasons_read_as_m4_sentences() {
        assert_eq!(words(READ_ONLY), "This connection is read-only.");
        assert_eq!(words(EXPORT_RUNNING), "An export is running.");
        assert_eq!(words(IMPORT_RUNNING), "An import is running.");
        assert_eq!(words(NOT_CONNECTED), "Not connected.");
        assert_eq!(words("comes later in M4"), "Comes later in M4.");
    }

    fn info(id: &'static str, why: Option<&str>) -> CommandInfo {
        CommandInfo { id, label: id, menu: &["File"], shortcut: None, params: "{}", enabled: why.is_none(), disabled_reason: why.map(str::to_owned) }
    }

    /// Export Table… and Import into Table… are off without a table tab (the engine's `enabled`
    /// does not ask for one); the other entries keep theirs, in M4's words.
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
                ("database.export", false, Some("An export is running.")),
                ("tab.close", false, Some("no tab is open")),
            ]
        );
    }
}
