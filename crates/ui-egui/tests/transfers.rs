//! Exports and imports in the window, on the real engine: the menus open each transfer's dialog
//! (`dialog: true`); a programmatic call never does; the footer shows the running transfer from
//! `State::transfers`; the export dialog, the table bar's EXPORT and the outcome's notice.
//!
//! A transfer that must still run while a test looks at it reads a table of the test's own that a
//! session of the test's holds locked ([`hold`]): it runs until the hold is dropped or it is
//! cancelled, with no sleep. A tool's state comes from the machine's tools, or from a folder of
//! stand-in tools the session alone searches (`Setup::tools`, as an isolated run).
//!
//! Safety: every window keeps its files in a throwaway home and connects only to the Docker test
//! servers (`require_testdb!`); the seed is only read; what a test makes on a server it drops at
//! its end.

mod common;

use common::*;
use dbee_ui_egui::tree::thousands;
use serde_json::{Value as Json, json};

/// A pg14 window with `shop.orders` open in a table tab.
fn on_orders(db: &dbee_testkit::TestDb) -> Ui {
    let mut ui = Ui::connected(db);
    ui.open("shop", "orders");
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    ui
}

/// The dialog `ui.inspect` reports.
fn dialog(ui: &mut Ui) -> Json {
    ui.inspect()["dialog"].clone()
}

/// File (or another top menu) ▸ `id`, then a frame for what it opens.
fn menu(ui: &mut Ui, top: &str, id: &str) {
    ui.click(&format!("menu-{top}"));
    ui.frame();
    ui.click(&format!("menu-{id}"));
    ui.frame();
    ui.frame();
}

/// Starts `table.export` of `shop.orders` into the home without waiting for it.
fn start_export(ui: &mut Ui) -> u64 {
    let path = ui.home.home.join("orders.csv");
    let r = ui
        .call("engine.execute", json!({ "command": "table.export", "params": { "schema": "shop", "table": "orders", "path": path }, "wait": false }));
    r["result"]["job"].as_u64().unwrap_or_else(|| panic!("a job: {r}"))
}

/// The transfers `document.inspect` lists.
fn transfers(ui: &mut Ui) -> Vec<Json> {
    ui.document()["transfers"].as_array().cloned().unwrap_or_default()
}

/// A table of the test's own on pg14, `scratch.<unique>` with three rows (`id`, `name`), dropped
/// at the end, also when an assertion fails.
fn own_table(db: &dbee_testkit::TestDb) -> Scratch {
    Scratch::new(db, "t_xfer", |t| {
        format!("CREATE TABLE scratch.{t} (id int PRIMARY KEY, name text); INSERT INTO scratch.{t} VALUES (1, 'a'), (2, 'b'), (3, 'c')")
    })
}

/// Holds `tables` (qualified, comma-separated) locked from a session of its own until dropped: an
/// export that reads one of them waits, so it runs until the hold goes or it is cancelled.
fn hold(db: &dbee_testkit::TestDb, tables: &str) -> dbee_testkit::Held {
    dbee_testkit::hold(pg14_server(db), &format!("LOCK TABLE {tables} IN ACCESS EXCLUSIVE MODE")).unwrap()
}

/// [`hold`] of the test's own table.
fn hold_own(db: &dbee_testkit::TestDb, table: &Scratch) -> dbee_testkit::Held {
    hold(db, &format!("scratch.{}", table.0))
}

/// A pg14 window with `scratch.<table>` open in a table tab, its three rows loaded and counted.
fn on_own(db: &dbee_testkit::TestDb, table: &Scratch) -> Ui {
    let mut ui = Ui::connected(db);
    ui.open("scratch", &table.0);
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    if ui.table()["total"]["exact"] != json!(3) {
        ui.execute("table.count", json!({}));
        ui.until("the rows counted", |ui| ui.table()["total"]["exact"] == json!(3));
    }
    ui
}

/// Starts `table.export` of `scratch.<table>` into `<home>/<table>.csv` without waiting for it.
fn start_export_of(ui: &mut Ui, table: &str) -> u64 {
    let path = ui.home.home.join(format!("{table}.csv"));
    let params = json!({ "schema": "scratch", "table": table, "path": path });
    let r = ui.call("engine.execute", json!({ "command": "table.export", "params": params, "wait": false }));
    r["result"]["job"].as_u64().unwrap_or_else(|| panic!("a job: {r}"))
}

/// The table bar's EXPORT of the active tab into `<home>/<name>`, started from its dialog; the
/// file's path.
fn export_from_dialog(ui: &mut Ui, name: &str) -> std::path::PathBuf {
    export_dialog(ui);
    let path = ui.home.home.join(name);
    type_file(ui, &path);
    ui.click("dialog-ok");
    ui.frame();
    path
}

// ---- The menus open the dialogs; the footer reads the transfers ------------------------------

#[test]
fn each_menu_entry_opens_its_dialog() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    for (top, id, name) in
        [("File", "table.export", "export"), ("File", "database.export", "exportDatabase"), ("File", "database.import", "importDatabase")]
    {
        menu(&mut ui, top, id);
        assert_eq!(dialog(&mut ui), json!(name), "{top} ▸ {id}");
        ui.key("Escape");
        ui.frame();
        assert!(dialog(&mut ui).is_null(), "{name} closed");
    }
    // Query ▸ Export Result… on a query tab with a result.
    ui.execute("tab.newQuery", json!({ "text": "select 1 as n" }));
    ui.execute("query.run", json!({}));
    ui.until("the result", |ui| ui.document()["query"]["results"].as_array().is_some_and(|r| !r.is_empty()));
    menu(&mut ui, "Query", "query.export");
    assert_eq!(dialog(&mut ui), json!("queryExport"), "Query ▸ Export Result…");
}

#[test]
fn a_programmatic_call_never_opens_a_dialog() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    let job = start_export(&mut ui);
    for _ in 0..5 {
        ui.frame();
    }
    assert!(dialog(&mut ui).is_null(), "a call with full params opens nothing");
    ui.until("the export's end", |ui| !ui.harness.state().session().job_running(dbee_engine::JobId(job)));
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "nor does its end");
}

/// `ui.showOutput` while another dialog shows answers `busy` and leaves that dialog as it is:
/// the export dialog being filled in is not thrown away.
#[test]
fn show_output_leaves_another_open_dialog_alone() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    export_dialog(&mut ui);
    let path = ui.home.home.join("kept.csv");
    type_file(&mut ui, &path);
    let r = ui.call("engine.execute", json!({ "command": "ui.showOutput", "params": { "title": "Output", "output": "a line" } }));
    assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("busy")), "{r}");
    ui.frame();
    assert_eq!(dialog(&mut ui), json!("export"));
    assert_eq!(ui.value("dialog-file"), json!(path.display().to_string()), "FILE as typed");
}

/// A real export of the tab's rows, held by a lock on its table: nothing in its first 300 ms,
/// then EXPORTING with the share of the tab's counted rows, the hover sentence, its timer and
/// CANCEL, the table bar's EXPORT running with it; once the lock goes it ends, the footer is
/// empty and the notice counts the rows. (Committing, STOPPING and items with their object are
/// states a real export passes in a moment: `transfers::tests`.)
#[test]
fn a_held_export_runs_in_the_footer_until_it_ends() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = on_own(db, &table);
    let held = hold_own(db, &table);
    export_from_dialog(&mut ui, "held.csv");
    assert!(ui.tag("status-transfer").is_none(), "nothing in its first 300 ms");
    ui.until("EXPORTING in the footer", |ui| ui.tag("status-transfer").is_some());
    let share = ui.value("status-transfer-share");
    assert!(share.as_str().is_some_and(|s| s.ends_with('%')), "a share of the tab's counted rows: {share}");
    assert_eq!(ui.value("status-transfer"), json!("Exporting 0 of 3 rows to held.csv."), "the hover sentence");
    assert!(ui.tag("status-timer").is_some(), "its timer");
    let cancel = ui.tag("status-cancel").expect("CANCEL");
    assert_ne!(cancel.get("enabled"), Some(&json!(false)), "CANCEL on while it runs: {cancel}");
    assert_eq!(ui.value("table-export")["state"], json!("running"), "the table bar's EXPORT runs with it");
    drop(held);
    ui.until("the transfer's end", |ui| ui.tag("status-transfer").is_none());
    assert!(transfers(&mut ui).is_empty());
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Exported 3 rows to held.csv."));
}

/// CANCEL in the footer stops a held export: the transfer goes, no file is left and nothing is
/// said.
#[test]
fn cancel_in_the_footer_stops_the_export_and_says_nothing() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = on_own(db, &table);
    let _held = hold_own(db, &table);
    let path = export_from_dialog(&mut ui, "cancelled.csv");
    ui.until("CANCEL in the footer", |ui| ui.tag("status-cancel").is_some() && ui.tag("status-transfer").is_some());
    ui.click("status-cancel");
    ui.until("the transfer gone", |ui| ui.tag("status-transfer").is_none());
    assert!(transfers(&mut ui).is_empty());
    for _ in 0..10 {
        ui.frame();
    }
    assert!(ui.tag("notice").is_none(), "a cancel says nothing: {:?}", ui.tag("notice"));
    assert!(!path.exists(), "a cancelled export leaves no file");
}

// ---- Export a table: the dialog, the EXPORT cell, the notice ---------------------------------

/// The table bar's EXPORT opens the dialog; one frame more for its first layout.
fn export_dialog(ui: &mut Ui) {
    ui.click("table-export");
    ui.until("the export dialog", |ui| ui.tag("dialog-file").is_some());
}

/// FILE set to `path`, as typed.
fn type_file(ui: &mut Ui, path: &std::path::Path) {
    ui.focus("dialog-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.frame();
}

/// DELIMITER picks a value each time the dialog opens, not only the first: a click on a row of
/// the open list lands on the list, above the dialog. With the list open, Enter never presses
/// EXPORT.
#[test]
fn delimiter_picks_every_time_the_dialog_opens() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    for (row, value) in [("semicolon", ";"), ("tab", "\t"), ("comma", ",")] {
        export_dialog(&mut ui);
        ui.click("dialog-delimiter");
        ui.frame();
        ui.click(&format!("dialog-delimiter-{row}"));
        ui.frame();
        assert_eq!(ui.value("dialog-delimiter"), json!(value), "{row} picked");
        ui.click("dialog-file");
        ui.frame();
        ui.key("Escape");
        ui.frame();
        assert!(dialog(&mut ui).is_null(), "closed");
    }
    export_dialog(&mut ui);
    ui.click("dialog-delimiter");
    ui.frame();
    assert!(ui.tag("dialog-delimiter-tab").is_some(), "the list is open");
    ui.key("Enter");
    ui.frame();
    ui.frame();
    assert!(transfers(&mut ui).is_empty(), "Enter with the list open started no export");
    assert_eq!(dialog(&mut ui), json!("export"), "the dialog stays");
}

#[test]
fn the_export_dialog_opens_prefilled() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    assert_eq!(ui.value("table-export"), json!({ "state": "ready", "share": null }));
    export_dialog(&mut ui);
    assert_eq!(dialog(&mut ui), json!("export"));
    assert_eq!(ui.value("dialog-text"), json!("All rows of shop.orders."), "the scope: no filters, the count estimated");
    assert_eq!(ui.value("dialog-format"), json!("csv"));
    assert_eq!(ui.value("dialog-delimiter"), json!(","));
    assert_eq!(ui.value("dialog-header"), json!(true));
    let file = ui.value("dialog-file");
    let file = file.as_str().unwrap_or_default();
    let name = file.rsplit('/').next().unwrap_or_default();
    assert!(name.starts_with("shop.orders-") && name.ends_with(".csv"), "<schema>.<table>-<stamp>.csv: {file}");
    assert!(ui.tag("dialog-file-error").is_none() && ui.tag("dialog-file-note").is_none());
    // FORMAT changes the extension; JSON's grey line stands in the options row.
    ui.click("dialog-format-json");
    ui.frame();
    assert_eq!(ui.value("dialog-format"), json!("json"));
    assert!(ui.value("dialog-file").as_str().is_some_and(|f| f.ends_with(".json")), "{}", ui.value("dialog-file"));
    assert!(ui.tag("dialog-delimiter").is_none());
    ui.key("Escape");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "Escape presses CANCEL");
    assert!(transfers(&mut ui).is_empty(), "nothing started");
}

/// The export dialog opens with the keyboard on FORMAT's chosen format.
#[test]
fn the_dialog_opens_with_focus_on_format() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    export_dialog(&mut ui);
    ui.frame();
    assert!(ui.focused("dialog-format-csv"), "FORMAT's CSV has the keyboard");
}

/// The first focus is asked for once: a Tab pressed in the frame after the dialog first showed
/// moves the keyboard on from FORMAT, and it stays moved.
#[test]
fn a_tab_right_after_the_dialog_opens_is_kept() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("table.export", json!({ "dialog": true }));
    ui.until("the dialog's first frame", |ui| ui.tag("dialog-format-csv").is_some());
    ui.key("Tab");
    ui.frame();
    ui.frame();
    assert!(ui.tag("dialog-format-csv").is_some(), "the dialog is open");
    assert!(!ui.focused("dialog-format-csv"), "Tab moved the keyboard on from FORMAT");
}

/// Enter presses EXPORT from a format, a check box or FILE, without changing the choice; a
/// focused CANCEL or CHOOSE takes Enter itself.
#[test]
fn enter_exports_from_any_field_but_cancel_or_choose() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    for (at, exports) in [("dialog-format-json", true), ("dialog-choose", false), ("dialog-cancel", false)] {
        export_dialog(&mut ui);
        let path = ui.home.home.join(format!("enter-{}.csv", at.len()));
        type_file(&mut ui, &path);
        let format = ui.value("dialog-format");
        ui.focus(at);
        ui.key("Enter");
        ui.frame();
        ui.frame();
        if exports {
            assert!(dialog(&mut ui).is_null(), "Enter on `{at}` presses EXPORT");
            ui.until("the export ended", |ui| transfers(ui).is_empty());
            assert!(path.exists(), "and exports, with the format it had ({format})");
            ui.until("the notice", |ui| ui.tag("notice").is_some());
            ui.click("notice-close");
        } else if at == "dialog-cancel" {
            assert!(dialog(&mut ui).is_null(), "Enter on CANCEL cancels");
            assert!(!path.exists(), "nothing exported");
        } else {
            assert!(!path.exists(), "Enter on CHOOSE exports nothing");
            ui.key("Escape");
            ui.frame();
        }
    }
}

#[test]
fn export_writes_the_file_and_the_notice_opens_its_folder() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    export_dialog(&mut ui);
    let path = ui.home.home.join("orders.csv");
    type_file(&mut ui, &path);
    ui.key("Enter");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "Enter presses EXPORT, which closes the dialog");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Exported 5,000 rows to orders.csv."), "the seed's 5,000 orders");
    assert_eq!(ui.value("notice-action"), json!("Open folder"));
    assert!(path.exists(), "the file is there");
    ui.click("notice-action");
    ui.frame();
    ui.frame();
    assert_eq!(ui.harness.state().opened_folder(), Some(path.as_path()), "OPEN FOLDER shows the file in its folder");
    let handed = format!("{}{}", dbee_ui_egui::browser::FOLDER, path.display());
    assert_eq!(ui.opened.last(), Some(&handed), "handed to the desktop's opener (the test's stand-in here)");
    assert!(ui.tag("notice").is_none(), "the action closes the notice: {:?}", ui.tag("notice"));
}

#[test]
fn file_errors_show_under_file_and_the_dialog_stays() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    export_dialog(&mut ui);
    let path = ui.home.home.join("no-such-folder").join("orders.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.frame();
    assert_eq!(dialog(&mut ui), json!("export"), "the dialog stays");
    assert_eq!(ui.value("dialog-file-error"), json!("This folder doesn't exist."));
    assert!(transfers(&mut ui).is_empty(), "nothing started");
    // Empty: EXPORT off.
    ui.focus("dialog-file");
    ui.ctrl("A");
    ui.key("Delete");
    ui.frame();
    assert_eq!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "EXPORT off with no file");
}

/// The rect `ui.inspect` gives `id`.
fn rect(ui: &mut Ui, id: &str) -> egui::Rect {
    let r = ui.tag(id).and_then(|t| t.get("rect").cloned()).unwrap_or_else(|| panic!("{id} drawn"));
    let n = |i: usize| r[i].as_f64().unwrap_or_default() as f32;
    egui::Rect::from_min_size(egui::pos2(n(0), n(1)), egui::vec2(n(2), n(3)))
}

/// At the smallest window the dialog's body scrolls; an error under FILE that EXPORT brings is
/// scrolled into view, not left below the fold with only its red edge showing.
#[test]
fn a_file_error_in_the_small_window_is_scrolled_into_view() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.open("shop", "orders");
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    menu(&mut ui, "File", "table.export");
    ui.until("the export dialog", |ui| ui.tag("dialog-file").is_some());
    let path = ui.home.home.join("no-such-folder").join("orders.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.frame();
    ui.frame();
    assert_eq!(ui.value("dialog-file-error"), json!("This folder doesn't exist."));
    // Tags are clipped to what shows: a line cut by the body's edge is shorter than its 16.
    let (error, ok) = (rect(&mut ui, "dialog-file-error"), rect(&mut ui, "dialog-ok"));
    assert!(error.height() >= 15.0, "the whole error line shows, not {:.1} px of it: {error:?}", error.height());
    assert!(error.bottom() <= ok.top() - 20.0, "above the buttons' gap: {error:?}, {ok:?}");
}

#[test]
fn a_file_already_there_is_replaced_without_a_second_question() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    let path = ui.home.home.join("there.csv");
    std::fs::write(&path, "old").unwrap();
    export_dialog(&mut ui);
    type_file(&mut ui, &path);
    assert_eq!(ui.value("dialog-file-note"), json!("Replaces the file there."));
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "no confirm dialog: the note said it");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_ne!(std::fs::read_to_string(&path).unwrap(), "old", "replaced");
}

/// The table bar's EXPORT runs while its held export does, with its share; a click on it
/// cancels the export, the cell is ready again, nothing is said and no file is left.
#[test]
fn the_export_cell_runs_and_cancels_without_a_notice() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = on_own(db, &table);
    let _held = hold_own(db, &table);
    let path = export_from_dialog(&mut ui, "cancelled.csv");
    ui.until("the cell running", |ui| ui.value("table-export")["state"] == "running");
    let share = ui.value("table-export")["share"].clone();
    assert!(share.as_f64().is_some_and(|s| (0.0..=1.0).contains(&s)), "its share: {share}");
    ui.click("table-export");
    ui.until("the cell ready again", |ui| ui.value("table-export")["state"] == "ready");
    ui.until("the transfer gone", |ui| ui.document()["transfers"] == json!([]));
    for _ in 0..10 {
        ui.frame();
    }
    assert!(ui.tag("notice").is_none(), "a cancel says nothing");
    assert!(!path.exists(), "and leaves no file");
}

/// The tab's staged changes are not in the export, and the text line says how many (the engine
/// counts them: `staged` is a number, 0 for none).
#[test]
fn the_text_line_counts_the_staged_changes() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    // Staged only, never applied: nothing is written to the server.
    for row in 0..3 {
        ui.execute("cell.edit", json!({ "row": row, "column": "status", "value": "staged" }));
    }
    ui.frame();
    export_dialog(&mut ui);
    assert_eq!(ui.value("dialog-text"), json!("All rows of shop.orders. The 3 staged changes aren't in it."));
    ui.key("Escape");
    ui.frame();
    ui.execute("edit.reset", json!({}));
}

/// A click on EXPORTING in the footer brings forward the tab the export runs from, while it is
/// open.
#[test]
fn a_click_on_the_footers_transfer_shows_its_tab() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = on_own(db, &table);
    let own = ui.document()["active"].clone();
    let _held = hold_own(db, &table);
    export_from_dialog(&mut ui, "shown.csv");
    ui.execute("tab.newQuery", json!({ "text": "select 1" }));
    ui.frame();
    assert_ne!(ui.document()["active"], own, "another tab in front");
    ui.until("EXPORTING in the footer", |ui| ui.tag("status-transfer").is_some());
    ui.click("status-transfer");
    ui.frame();
    ui.frame();
    assert_eq!(ui.document()["active"], own, "the export's table tab comes forward");
    ui.execute("export.cancel", json!({}));
}

/// A real export that fails: its folder is made read-only while the export waits on its table,
/// so the finished file cannot be put in place. The notice says the export failed, names the
/// file and says no file was written, and stays until closed.
#[cfg(unix)]
#[test]
fn a_failed_export_says_so_until_closed() {
    use std::os::unix::fs::PermissionsExt;
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = on_own(db, &table);
    let held = hold_own(db, &table);
    let folder = ui.home.home.join("locked");
    std::fs::create_dir(&folder).unwrap();
    export_dialog(&mut ui);
    let path = folder.join("failed.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the export running", |ui| !transfers(ui).is_empty());
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
    drop(held);
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let said = ui.value("notice");
    assert!(
        said.as_str().is_some_and(|s| s.starts_with("The export failed: ") && s.contains("failed.csv") && s.ends_with(" No file was written.")),
        "{said}"
    );
    assert!(!path.exists(), "no file");
    // It stays: well past a notice's 8 s on egui's clock.
    ui.frames_while(|_| true, 10.0, |_, _| {});
    assert!(ui.tag("notice").is_some(), "a failure stays until closed");
}

// ---- Several tables, from a schema row ---------------------------------------------------------

/// The schema row `shop`'s Export tables…, and a frame for the dialog's first layout.
fn tables_dialog(ui: &mut Ui) {
    ui.right_click("tree-schema-shop");
    ui.frame();
    ui.frame();
    ui.click("tree-menu-export-tables");
    ui.until("the several tables' dialog", |ui| ui.tag("dialog-folder").is_some());
}

/// The TABLES rows drawn (only the rows in view are), by name, top first.
fn drawn_tables(ui: &mut Ui) -> Vec<String> {
    let ids = ui.inspect()["automation"].as_array().cloned().unwrap_or_default();
    let mut rows: Vec<(f64, String)> =
        ids.iter().filter_map(|w| Some((w["rect"][1].as_f64()?, w["id"].as_str()?.strip_prefix("dialog-tables-row-")?.to_owned()))).collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.into_iter().map(|(_, n)| n).collect()
}

/// `n of n`: the count when every table is ticked.
fn all_of(count: &Json) -> bool {
    count.as_str().and_then(|c| c.split_once(" of ")).is_some_and(|(a, b)| a == b && a != "0")
}

/// A schema of the test's own on pg14, `<unique>`, with tables `a` and `b` of three rows each,
/// dropped at the end (also when an assertion fails); made before the window connects, so its
/// tree lists it.
fn own_schema(db: &'static dbee_testkit::TestDb) -> (String, dbee_testkit::DropAtEnd<'static>) {
    let name = dbee_testkit::unique("xfer");
    let drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("SCHEMA IF EXISTS {name} CASCADE")]);
    let make = format!(
        "CREATE SCHEMA {name}; CREATE TABLE {name}.a (id int PRIMARY KEY); INSERT INTO {name}.a VALUES (1), (2), (3); \
         CREATE TABLE {name}.b (id int PRIMARY KEY); INSERT INTO {name}.b VALUES (1), (2), (3)"
    );
    dbee_testkit::psql(pg14_server(db), &make).unwrap();
    (name, drop)
}

/// A pg14 window whose tree shows only `schema` (its filter), the schema's row in view.
fn on_schema(db: &dbee_testkit::TestDb, schema: &str) -> Ui {
    let mut ui = Ui::connected(db);
    ui.focus("tree-filter");
    ui.text(schema);
    ui.frame();
    ui.until("the schema's row", |ui| ui.tag(&format!("tree-schema-{schema}")).is_some());
    ui
}

/// The schema row `schema`'s Export tables…, and a frame for the dialog's first layout.
fn tables_dialog_of(ui: &mut Ui, schema: &str) {
    ui.right_click(&format!("tree-schema-{schema}"));
    ui.frame();
    ui.frame();
    ui.click("tree-menu-export-tables");
    ui.until("the several tables' dialog", |ui| ui.tag("dialog-folder").is_some());
}

/// FOLDER set to `path`, as typed.
fn type_folder(ui: &mut Ui, path: &std::path::Path) {
    ui.focus("dialog-folder");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.frame();
}

#[test]
fn several_tables_open_with_every_table_ticked() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    tables_dialog(&mut ui);
    assert_eq!(dialog(&mut ui), json!("exportTables"));
    assert_eq!(ui.value("dialog-text"), json!("One file per table from shop, into a folder."));
    assert_eq!(ui.value("dialog-format"), json!("csv"));
    assert_eq!(ui.value("dialog-tables-all"), json!("all"), "every table ticked");
    let count = ui.value("dialog-tables-count");
    assert!(all_of(&count), "{count}");
    let first = drawn_tables(&mut ui).first().cloned().unwrap_or_default();
    assert!(!first.contains('.'), "names alone, under their schema: {first}");
    assert_eq!(ui.value(&format!("dialog-tables-row-{first}")), json!(true));
    let folder = ui.value("dialog-folder");
    let name = folder.as_str().and_then(|f| f.rsplit('/').next()).unwrap_or_default().to_owned();
    assert!(name.starts_with("shop-") && name.len() == "shop-2026-12-05-1432".len(), "a new folder <schema>-<stamp>: {folder}");
    assert!(ui.tag("dialog-file").is_none(), "a folder, not a file");
    // SQL: no TABLE NAME, each file uses its own table's.
    ui.click("dialog-format-sql");
    ui.frame();
    assert!(ui.tag("dialog-sql-table").is_none(), "no TABLE NAME for several tables");
    assert_ne!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "EXPORT on");
}

/// EXPORT off says why under the fields, on the screen and not only on its hover: FILE empty,
/// then SQL's TABLE NAME empty; each answered, the words go.
#[test]
fn export_off_says_why_under_the_fields() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    export_dialog(&mut ui);
    ui.click("dialog-format-sql");
    ui.frame();
    ui.focus("dialog-file");
    ui.ctrl("A");
    ui.key("Backspace");
    ui.frame();
    assert_eq!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "EXPORT off");
    assert_eq!(ui.value("dialog-off"), json!("Name the file to export to."));
    ui.text("/tmp/orders.sql");
    ui.focus("dialog-sql-table");
    ui.ctrl("A");
    ui.key("Backspace");
    ui.frame();
    assert_eq!(ui.value("dialog-off"), json!("Name the table for the INSERTs."));
    ui.text("orders");
    ui.frame();
    assert!(ui.tag("dialog-off").is_none(), "the words go once both are named");
    assert_ne!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "EXPORT on");
}

#[test]
fn nothing_ticked_turns_export_off() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    tables_dialog(&mut ui);
    ui.click("dialog-tables-all");
    ui.frame();
    assert_eq!(ui.value("dialog-tables-all"), json!("none"));
    assert_eq!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "EXPORT off");
    assert_eq!(ui.value("dialog-off"), json!("Tick at least one table."), "its reason on the screen");
    let ok = ui.drawn("dialog-ok").center();
    ui.rest(ok);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Tick at least one table."), "its reason on hover");
    ui.hover_away();
    let first = drawn_tables(&mut ui).first().cloned().unwrap_or_default();
    ui.click(&format!("dialog-tables-row-{first}"));
    ui.frame();
    assert_eq!(ui.value("dialog-tables-all"), json!("mixed"));
    assert_eq!(
        ui.value("dialog-tables-count"),
        json!(format!("1 of {}", ui.value("dialog-tables-count").as_str().and_then(|c| c.split(" of ").nth(1)).unwrap_or_default()))
    );
    assert_ne!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "EXPORT on");
}

/// The real `schema.exportTables` writes the ticked tables into a new folder, which the
/// engine makes (not the window), and the notice counts them.
#[test]
fn several_tables_export_for_real_into_a_new_folder_and_say_their_counts() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    tables_dialog(&mut ui);
    ui.click("dialog-tables-all");
    ui.frame();
    let picked: Vec<String> = drawn_tables(&mut ui).into_iter().take(2).collect();
    for t in &picked {
        ui.click(&format!("dialog-tables-row-{t}"));
        ui.frame();
    }
    let folder = ui.home.home.join("shop-out");
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "EXPORT started it");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let said = ui.value("notice");
    let said = said.as_str().unwrap_or_default();
    assert!(said.starts_with("Exported 2 tables, ") && said.ends_with(" rows, to shop-out."), "{said}");
    assert_eq!(ui.value("notice-action"), json!("Open folder"));
    for t in &picked {
        assert!(folder.join(format!("shop.{t}.csv")).exists(), "{t}'s file in the new folder");
    }
}

/// The real `schema.exportTables` of `a`, `b` and a view `v` whose second row is an error on
/// the server: `a` and `b` are written first, and the notice names them and `v`, and does not
/// say that no file was written.
#[test]
fn a_failed_export_of_several_tables_names_the_files_it_wrote() {
    let db = dbee_testkit::require_testdb!();
    let (schema, _drop) = own_schema(db);
    let boom = format!("CREATE VIEW {schema}.v AS SELECT x.id, (SELECT k.id FROM {schema}.a k WHERE x.id >= 2) AS boom FROM {schema}.a x");
    dbee_testkit::psql(pg14_server(db), &boom).unwrap();
    let mut ui = on_schema(db, &schema);
    tables_dialog_of(&mut ui, &schema);
    let folder = ui.home.home.join("partly");
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let said = ui.value("notice");
    let files = format!(" Written: {schema}.a.csv, {schema}.b.csv. Not written: {schema}.v.csv.");
    assert!(
        said.as_str().is_some_and(|s| s.starts_with("The export failed: ") && s.ends_with(&files) && !s.contains("No file was written")),
        "{said}"
    );
    assert!(folder.join(format!("{schema}.a.csv")).exists() && folder.join(format!("{schema}.b.csv")).exists(), "the files written stay");
}

/// The folder FOLDER names is the engine's to make: a held export of several tables cancelled
/// in the footer leaves none behind.
#[test]
fn a_cancelled_export_of_several_tables_leaves_no_folder() {
    let db = dbee_testkit::require_testdb!();
    let (schema, _drop) = own_schema(db);
    let mut ui = on_schema(db, &schema);
    let _held = hold(db, &format!("{schema}.a, {schema}.b"));
    tables_dialog_of(&mut ui, &schema);
    let folder = ui.home.home.join("never-made");
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    ui.until("CANCEL in the footer", |ui| ui.tag("status-cancel").is_some() && ui.tag("status-transfer").is_some());
    ui.click("status-cancel");
    ui.until("the transfer gone", |ui| ui.document()["transfers"] == json!([]));
    assert!(!folder.exists(), "no folder left behind");
}

/// Files of the tables already in FOLDER: the first EXPORT adds one note and starts nothing; the
/// second replaces them, for real.
#[test]
fn files_already_in_the_folder_are_replaced_after_one_note() {
    let db = dbee_testkit::require_testdb!();
    let (schema, _drop) = own_schema(db);
    let mut ui = on_schema(db, &schema);
    let folder = ui.home.home.join("again");
    std::fs::create_dir(&folder).unwrap();
    tables_dialog_of(&mut ui, &schema);
    let there = folder.join(format!("{schema}.a.csv"));
    std::fs::write(&there, "old").unwrap();
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    ui.frame();
    assert_eq!(dialog(&mut ui), json!("exportTables"), "the dialog stays");
    assert_eq!(ui.value("dialog-folder-note"), json!("Some of these files are there already: EXPORT replaces them."));
    assert!(transfers(&mut ui).is_empty(), "nothing started yet");
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "the second EXPORT replaces them");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Exported 2 tables, 6 rows, to again."));
    assert_eq!(std::fs::read_to_string(&there).unwrap(), "id\n1\n2\n3\n", "replaced by the table's rows");
}

/// While a held export of several tables runs, its schema row spins, the footer counts the
/// tables (`0 OF 2`) and names the one being written, and the row's menu offers Cancel export in
/// Export tables…' place; it cancels the export, the row is still again and nothing is said.
#[test]
fn the_schema_row_spins_and_cancels_its_export() {
    let db = dbee_testkit::require_testdb!();
    let (schema, _drop) = own_schema(db);
    let mut ui = on_schema(db, &schema);
    let _held = hold(db, &format!("{schema}.a, {schema}.b"));
    tables_dialog_of(&mut ui, &schema);
    let folder = ui.home.home.join("running");
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    let row = format!("tree-schema-{schema}");
    ui.until("the schema row running", |ui| ui.tag(&row).is_some_and(|t| t["value"]["running"] == json!(true)));
    ui.until("0 OF 2 in the footer", |ui| ui.tag("status-transfer-share").is_some_and(|t| t["value"].as_str().is_some_and(|s| s.contains(" of "))));
    // The job names its table once its own connection is open: a moment after the count.
    ui.until("the table being written in the footer", |ui| ui.tag("status-transfer-object").is_some());
    let object = ui.value("status-transfer-object");
    assert!(object.as_str().is_some_and(|o| o.starts_with(&format!("{schema}."))), "the table being written: {object}");
    ui.right_click(&row);
    ui.frame();
    ui.frame();
    assert_eq!(ui.value("tree-menu-cancel-transfer")["label"], json!("Cancel export"));
    assert!(ui.tag("tree-menu-export-tables").is_none(), "in Export tables…' place");
    ui.click("tree-menu-cancel-transfer");
    ui.until("the transfer gone", |ui| ui.document()["transfers"] == json!([]));
    ui.frame();
    assert!(ui.value(&row).get("running").is_none(), "the row is still again");
    assert!(ui.tag("notice").is_none(), "a cancel says nothing");
}

/// At 640 × 420 FOLDER comes first, in view without scrolling; TABLES shows All and three names
/// and the dialog's body scrolls under the text line to it.
#[test]
fn several_tables_fit_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    tables_dialog(&mut ui);
    let ok = rect(&mut ui, "dialog-ok");
    let folder = rect(&mut ui, "dialog-folder");
    assert!(folder.height() >= 27.0 && folder.bottom() <= ok.top(), "FOLDER in view whole without scrolling: {folder:?}");
    assert!(ok.bottom() <= 420.0, "buttons in the window: {ok:?}");
    // The wheel over FOLDER scrolls the body down to TABLES.
    ui.frame_with(vec![egui::Event::PointerMoved(folder.center())]);
    ui.frame_with(vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -400.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    }]);
    for _ in 0..12 {
        ui.frame();
    }
    let rows: Vec<String> = drawn_tables(&mut ui);
    let all = rect(&mut ui, "dialog-tables-all");
    assert!(rows.len() >= 3 && all.height() >= 20.0, "All whole and three names under it once the list is in view: {rows:?}");
    assert!(all.bottom() <= ok.top(), "TABLES in view above the buttons: {all:?}");
}

/// The real `table.export` writes a real table of the test
/// server to a real file through the dialog, and the notice counts what it wrote.
#[test]
fn a_table_exports_for_real_from_the_dialog() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    export_dialog(&mut ui);
    let path = ui.home.home.join("orders-real.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let rows: u64 = dbee_testkit::psql(db.server("pg14").unwrap(), "SELECT count(*) FROM shop.orders").unwrap().trim().parse().unwrap();
    let said = ui.value("notice");
    assert_eq!(said, json!(format!("Exported {} rows to orders-real.csv.", thousands(rows))), "the notice counts the rows");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines = text.lines();
    assert!(lines.next().is_some_and(|header| header.split(',').next() == Some("id")), "a header row first: {:?}", text.lines().next());
    assert_eq!(lines.count() as u64, rows, "one line per row");
}

/// A tab's filters and sort are what its export writes (the dialog says "matching the
/// filters"), rows and order alike; the tree's Export… of the same table writes it whole.
#[test]
fn a_filtered_sorted_tab_exports_its_rows_in_its_order() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("table.setFilters", json!({ "filters": [{ "column": "id", "op": "le", "value": "30" }] }));
    ui.until("the filtered page", |ui| ui.table()["loading"].is_null());
    ui.click("grid-header-0");
    ui.until("ascending", |ui| ui.table()["sort"] == json!({ "column": "id", "dir": "asc" }) && ui.table()["loading"].is_null());
    ui.click("grid-header-0");
    ui.until("descending", |ui| ui.table()["sort"] == json!({ "column": "id", "dir": "desc" }) && ui.table()["loading"].is_null());
    export_dialog(&mut ui);
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.ends_with("matching the filters.")), "{text}");
    let path = ui.home.home.join("filtered.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let wanted = dbee_testkit::psql(db.server("pg14").unwrap(), "SELECT id FROM shop.orders WHERE id <= 30 ORDER BY id DESC").unwrap();
    let wanted: Vec<&str> = wanted.lines().collect();
    let written = std::fs::read_to_string(&path).unwrap();
    let ids: Vec<&str> = written.lines().skip(1).map(|l| l.split(',').next().unwrap_or_default()).collect();
    assert_eq!(ids, wanted, "the tab's rows, in the tab's order");
    // The tree's Export… of the same table, its tab still active: the whole table. A row out of
    // view is scrolled to by the first click, which answers `notFound`; the second reaches it.
    ui.key("Escape");
    ui.frame();
    if ui.tag("tree-table-shop.orders").is_none() {
        ui.click("tree-schema-shop");
        ui.frame();
    }
    let first = ui.call("ui.click", json!({ "id": "tree-table-shop.orders", "button": "right" }));
    if first["ok"] != true {
        ui.frame();
        ui.right_click("tree-table-shop.orders");
    }
    ui.frame();
    ui.frame();
    ui.click("tree-menu-export");
    ui.until("the export dialog", |ui| ui.tag("dialog-file").is_some());
    assert_eq!(ui.value("dialog-text"), json!("All rows of shop.orders."), "from the tree: the whole table");
}

// ---- Closing and quitting while a transfer runs ------------------------------------------------

/// Starts the real `table.export` of `table` into `held.csv` in the home, and frames until it
/// runs: the file.
fn start_held_export(ui: &mut Ui, table: &common::Scratch) -> std::path::PathBuf {
    let path = ui.home.home.join("held.csv");
    let params = json!({ "schema": "scratch", "table": table.0, "path": path });
    let r = ui.call("engine.execute", json!({ "command": "table.export", "params": params, "wait": false }));
    assert!(r["result"]["job"].is_u64(), "a job: {r}");
    ui.until("the export running", |ui| !transfers(ui).is_empty());
    path
}

/// A pg14 window with a real export running until it is stopped: the window, the file, and the
/// guards (the lock's last, so it is let go first).
fn exporting(db: &dbee_testkit::TestDb) -> (Ui, std::path::PathBuf, common::Scratch, dbee_testkit::Held) {
    let table = own_table(db);
    let mut ui = on_orders(db);
    let held = hold_own(db, &table);
    let path = start_held_export(&mut ui, &table);
    (ui, path, table, held)
}

/// The desktop asks the window to close (its close button), and a frame.
fn close_request(ui: &mut Ui) {
    ui.sent.clear();
    ui.harness.input_mut().viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
    ui.frame();
}

fn closed(ui: &Ui) -> bool {
    ui.sent.contains(&egui::ViewportCommand::Close)
}

/// A disconnect while an export runs asks first, as for query text: the export's sentence, and
/// nothing stopped. CANCEL keeps the export and the connection; CLOSE ANYWAY stops the export,
/// which leaves no file, then the connection closes.
#[test]
fn disconnecting_asks_about_the_export_and_stops_it_only_after_the_answer() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, path, _table, _held) = exporting(db);
    let name = ui.value("status-connection").as_str().unwrap_or_default().to_owned();
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("confirm"));
    let said = format!("Disconnect from {name}? An export to held.csv is still running. Disconnecting stops it, and no file is left.");
    assert_eq!(ui.value("dialog-text"), json!(said));
    assert_eq!(ui.value("dialog-ok"), json!("Close anyway"));
    ui.click("dialog-cancel");
    for _ in 0..3 {
        ui.frame();
    }
    assert!(dialog(&mut ui).is_null());
    assert_eq!(ui.document()["screen"], "workspace", "still connected");
    assert_eq!(transfers(&mut ui).len(), 1, "the export goes on");
    menu(&mut ui, "File", "connection.close");
    assert_eq!(ui.value("dialog-text"), json!(said), "asked again");
    ui.click("dialog-ok");
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
    assert!(transfers(&mut ui).is_empty(), "the export stopped");
    assert!(!path.exists(), "and left no file");
}

/// A quit with only an export running asks (it would close without asking otherwise); QUIT
/// ANYWAY stops the export, and the window closes once it has stopped.
#[test]
fn quitting_with_only_an_export_asks_then_closes_once_it_has_stopped() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, path, _table, _held) = exporting(db);
    close_request(&mut ui);
    assert!(ui.sent.contains(&egui::ViewportCommand::CancelClose), "the window stays to ask");
    assert_eq!(dialog(&mut ui), json!("confirm"));
    assert_eq!(ui.value("dialog-text"), json!("An export to held.csv is still running. Quitting stops it, and no file is left."));
    assert_eq!(ui.value("dialog-ok"), json!("Quit anyway"));
    assert!(!transfers(&mut ui).is_empty(), "nothing stopped before the answer");
    ui.click("dialog-ok");
    ui.until("the window to close", |ui| closed(ui));
    assert!(transfers(&mut ui).is_empty(), "the export had ended when the window closed");
    assert!(!path.exists(), "no file left");
}

/// A quit with a query running and an export, and nothing else to lose: the close itself asks,
/// naming the query and then the export; CANCEL stops neither.
#[test]
fn a_quit_with_a_query_running_names_the_export_too() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _path, _table, _held) = exporting(db);
    ui.execute("tab.newQuery", json!({ "text": "select pg_sleep(30)" }));
    ui.ok("engine.execute", json!({ "command": "query.run", "params": {}, "wait": false }));
    ui.until("the query running", |ui| !ui.document()["query"]["running"].is_null());
    ui.execute("query.setText", json!({ "text": "" }));
    ui.frame();
    close_request(&mut ui);
    let text = ui.value("dialog-text");
    let both = " is still running. Quitting stops it. An export to held.csv is still running. Quitting stops it, and no file is left.";
    assert!(text.as_str().is_some_and(|t| t.ends_with(both)), "the query, then the export: {text}");
    ui.click("dialog-cancel");
    for _ in 0..3 {
        ui.frame();
    }
    assert!(!transfers(&mut ui).is_empty(), "the export still runs");
    assert!(!ui.document()["query"]["running"].is_null(), "the query still runs");
    ui.execute("query.cancel", json!({}));
    ui.execute("export.cancel", json!({}));
}

/// An export and an open transaction: the transaction's question, which names the export after
/// it; nothing is stopped before it is answered; ROLLBACK stops the export, then closes.
#[test]
fn a_transaction_is_asked_about_first_and_the_export_with_it() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, path, _table, _held) = exporting(db);
    ui.execute("tab.newQuery", json!({ "text": "begin" }));
    ui.execute("query.run", json!({}));
    ui.until("the transaction open", |ui| ui.document()["query"]["running"].is_null());
    ui.execute("query.setText", json!({ "text": "" }));
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("transactionEnd"), "the transaction is the question");
    let text = ui.value("dialog-text");
    let both = " has a transaction that isn't committed yet. An export to held.csv is still running. Disconnecting stops it, and no file is left.";
    assert!(text.as_str().is_some_and(|t| t.ends_with(both)), "the transaction, then the export: {text}");
    assert!(!transfers(&mut ui).is_empty(), "nothing stopped before the answer");
    ui.click("dialog-rollback");
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
    assert!(transfers(&mut ui).is_empty() && !path.exists(), "the export stopped and left no file");
}

// ---- Export a database (Postgres) --------------------------------

/// A pg14 window whose session looks for the database tools only in `folders` (and the user's
/// pick), as an isolated run does, on `home`; of `size`.
fn isolated(db: &dbee_testkit::TestDb, home: dbee_testkit::TempHome, folders: Vec<std::path::PathBuf>, size: egui::Vec2) -> Ui {
    Ui::connected_with(db, Setup { size, home: Some(home), tools: Some(folders), ..Setup::default() })
}

/// A pg14 window that finds no fitting tool: it looks only in an empty folder.
#[cfg(unix)]
fn without_tools(db: &dbee_testkit::TestDb, size: egui::Vec2) -> Ui {
    let home = dbee_testkit::temp_home(None, None);
    let none = stub_tools(&home.home, "no-tools", None);
    isolated(db, home, vec![none], size)
}

/// SCOPE TABLES with only `scratch.<table>` ticked: the keyboard walks the list down to its row.
fn tick_only(ui: &mut Ui, table: &str) {
    ui.click("dialog-scope-tables");
    ui.frame();
    let row = format!("dialog-tables-row-scratch.{table}");
    ui.focus("dialog-tables-all");
    for _ in 0..2_000 {
        if ui.tag(&row).is_some() && ui.focused(&row) {
            break;
        }
        ui.key("ArrowDown");
        ui.frame();
    }
    ui.key("Space");
    ui.frame();
    let count = ui.value("dialog-tables-count");
    assert!(count.as_str().is_some_and(|c| c.starts_with("1 of ")), "one ticked: {count}");
}

/// File ▸ Export Database… on pg14, and frames until its tool line has been looked for.
fn database_dialog(ui: &mut Ui) {
    menu(ui, "File", "database.export");
    ui.until("the database export's dialog", |ui| ui.tag("dialog-file").is_some());
    ui.until("the tool looked for", |ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] != "asking"));
}

/// Unarmed, mysql80 saved without a database: Import Database… names no database the connection
/// has not opened: its line says a new database on the connection, never the connection's name
/// as the database's.
#[test]
fn import_database_on_a_connection_without_a_database_names_none() {
    let db = dbee_testkit::require_testdb!();
    let server = db.server("mysql80").unwrap();
    let t = dbee_testkit::target(server);
    let mut ui = connected_to_target(db, &t, None, egui::vec2(1400.0, 900.0));
    let path = ui.home.home.join("parts.sql");
    std::fs::write(&path, "CREATE TABLE `parts` (`id` int NOT NULL);\n").unwrap();
    import_file(&mut ui, &path);
    let text = ui.value("dialog-text");
    let said = text.as_str().unwrap_or_default();
    assert!(said.starts_with(&format!("Into a new database on {},", t.name())), "{said}");
}

/// A NAME the engine refuses (MySQL takes no `.` in a database name) is said under NAME, not
/// FILE, and goes once NAME is typed in again.
#[test]
fn a_name_the_engine_refuses_is_said_under_name() {
    let db = dbee_testkit::require_testdb!();
    let t = dbee_testkit::target(db.server("mysql80").unwrap());
    let mut ui = connected_to_target(db, &t, None, egui::vec2(1400.0, 900.0));
    let path = ui.home.home.join("parts.sql");
    std::fs::write(&path, "CREATE TABLE `parts` (`id` int NOT NULL);\n").unwrap();
    import_file(&mut ui, &path);
    type_name(&mut ui, "shop.v2");
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.frame();
    let refused = "A MySQL or MariaDB database name can't hold `/`, `\\` or `.`.";
    assert_eq!(ui.value("dialog-name-error"), json!(refused));
    assert!(ui.tag("dialog-file-error").is_none(), "not under FILE");
    type_name(&mut ui, "shop_v2");
    assert!(ui.tag("dialog-name-error").is_none(), "gone once NAME is typed in");
}

/// The real `mysqldump` on mysql80 through Export Database… of a small database of the
/// test's own: the file holds the database's tables and every row (the first and the last
/// customer), and no `CREATE DATABASE` or `USE` that would send an import elsewhere; it ends with
/// the tool's own line of a complete dump.
#[test]
fn a_mysql_database_exports_for_real_from_the_dialog() {
    let db = dbee_testkit::require_testdb!();
    let server = db.server("mysql80").unwrap();
    let (name, _drop) = small_mysql(server);
    let t = dbee_testkit::target(server);
    let mut ui = connected_to_target(db, &t, Some(&name), egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("found"), "the real tool: {}", ui.value("dialog-tool"));
    let path = ui.home.home.join("shop-real.sql");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!(format!("Exported {name} to shop-real.sql.")));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("CREATE TABLE `customers`") && text.contains("CREATE TABLE `orders`"), "the tables");
    assert!(text.contains("'customer1@example.com'") && text.contains("'customer300@example.com'"), "every row");
    assert!(!text.contains("CREATE DATABASE") && !text.lines().any(|l| l.starts_with("USE ")), "no database of its own");
    let last = text.trim_end().lines().last().unwrap_or_default();
    assert!(last.starts_with("-- Dump completed"), "the file ends as a complete dump does: {last}");
}

/// mysql80 through the test sshd under verify-full with the servers' CA file: the MySQL tool
/// reaches the server through the tunnel, so it checks the certificate's chain and not its name.
/// Export Database… and Import Database… each say so in the engine's words, in a line of its own
/// under the tool line.
#[test]
fn through_ssh_under_verify_full_the_tool_line_says_what_the_tool_cannot_check() {
    let db = dbee_testkit::require_testdb!();
    let server = db.server("mysql80").unwrap();
    let config = dbee_config::ConnectionConfig {
        host: server.name.clone(),
        port: server.service_port,
        database: "shop".into(),
        ssl_mode: dbee_config::SslMode::VerifyFull,
        ca_file: Some(db.ca_file.clone()),
        ssh: Some(dbee_config::SshConfig {
            host: "127.0.0.1".into(),
            port: db.sshd.port,
            user: db.sshd.user.clone(),
            auth: dbee_config::SshAuth::Key { path: None },
            ..dbee_config::SshConfig::default()
        }),
        ..config_of(&dbee_testkit::target(server))
    };
    let home = dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
    let mut ui = Ui::connected_with(db, Setup { home: Some(home), config: Some(config), ..Setup::default() });
    let under_the_tool_line = |ui: &mut Ui, sentence: &str| {
        assert_eq!(ui.value("dialog-tool")["state"], json!("found"), "{}", ui.value("dialog-tool"));
        assert_eq!(ui.value("dialog-tls-note"), json!(sentence));
        let (line, note) = (ui.drawn("dialog-tool"), ui.drawn("dialog-tls-note"));
        assert!(note.top() >= line.bottom(), "under the tool line: {line:?}, {note:?}");
        assert!(ui.texts().iter().any(|(_, g)| g.text() == sentence), "drawn: {sentence}");
    };
    database_dialog(&mut ui);
    under_the_tool_line(&mut ui, "Through SSH, mysqldump checks the certificate against the CA but cannot check the server's name.");
    ui.key("Escape");
    ui.frame();
    let path = ui.home.home.join("parts.sql");
    std::fs::write(&path, "CREATE TABLE `parts` (`id` int NOT NULL);\n").unwrap();
    import_file(&mut ui, &path);
    under_the_tool_line(&mut ui, "Through SSH, mysql checks the certificate against the CA but cannot check the server's name.");
}

/// On mysql80 saved without a database: Export Database… shows DATABASE with nothing
/// chosen and EXPORT off; picking a small database of the test's own asks the engine for its
/// tables (the count the server has) and FILE's name; EXPORT then writes its tables and rows with
/// the real `mysqldump`.
#[test]
fn the_database_choice_exports_the_picked_database_for_real() {
    let db = dbee_testkit::require_testdb!();
    let server = db.server("mysql80").unwrap();
    let (name, _drop) = small_mysql(server);
    let t = dbee_testkit::target(server);
    let mut ui = connected_to_target(db, &t, None, egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-database"), Json::Null, "nothing chosen");
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off until a database is chosen");
    ui.click("dialog-database");
    ui.until("DATABASE's list", |ui| ui.tag("dialog-database-0").is_some());
    let mine = (0..512).find(|i| ui.tag(&format!("dialog-database-{i}")).is_some_and(|t| t["value"] == json!(name))).expect("the database listed");
    ui.click(&format!("dialog-database-{mine}"));
    let want = format!("{} · {name}, 2 tables.", t.name());
    ui.until("its tables from the engine", |ui| ui.value("dialog-text") == json!(want));
    let file = file_name(&mut ui);
    assert!(file.starts_with(&format!("{name}-")) && file.ends_with(".sql"), "FILE named after it: {file}");
    let path = ui.home.home.join("picked.sql");
    type_file(&mut ui, &path);
    ui.until("EXPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!(format!("Exported {name} to picked.sql.")));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("CREATE TABLE `customers`") && text.contains("CREATE TABLE `orders`"), "its tables");
    assert!(text.contains("'customer1@example.com'") && text.contains("'customer300@example.com'"), "every row");
}

/// Unarmed, Export Database… of a small SQLite database of the test's own: no tool, nothing to
/// choose but FILE, which ends in `.sqlite`, and a line that says the file is a copy; the file is
/// a database that holds the same tables, rows and view.
#[test]
fn a_sqlite_database_exports_for_real_from_the_dialog() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    menu(&mut ui, "File", "database.export");
    ui.until("the database export's dialog", |ui| ui.tag("dialog-file").is_some());
    assert!(ui.tag("dialog-tool").is_none(), "no tool on SQLite");
    for id in ["dialog-what", "dialog-scope", "dialog-format", "dialog-tables-count"] {
        assert!(ui.tag(id).is_none(), "{id}: nothing to choose on SQLite");
    }
    assert_eq!(ui.value("dialog-sqlite-copy"), json!("The file is a copy of the whole database, made by SQLite."));
    let named = ui.value("dialog-file");
    assert!(named.as_str().is_some_and(|f| f.ends_with(".sqlite")), "{named}");
    let path = ui.home.home.join("copy.sqlite");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let said = ui.value("notice");
    assert!(said.as_str().is_some_and(|s| s.starts_with("Exported ") && s.ends_with(" to copy.sqlite.")), "{said}");
    let copy = rusqlite::Connection::open(&path).unwrap();
    let count = |sql: &str| copy.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!((count("SELECT count(*) FROM customers"), count("SELECT count(*) FROM orders")), (300, 600), "every row");
    assert_eq!(count("SELECT count(*) FROM big_orders"), count("SELECT count(*) FROM orders WHERE total > 500"), "the view");
    let email: String = copy.query_row("SELECT email FROM customers WHERE id = 7", [], |r| r.get(0)).unwrap();
    assert_eq!(email, "zoë@example.com");
}

/// A small SQLite database of the test's own, `dir/small.sqlite`: `customers` (300 rows, `Customer
/// 1` to `Customer 300`, one name past ASCII), `orders` (600 rows) with a foreign key to it and an
/// index, and the view `big_orders`. A whole-database test exports and imports it in a few
/// seconds on any machine, where the seed's 1.5 million rows take minutes on a slow one.
fn small_sqlite(dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("small.sqlite");
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
           INSERT INTO customers SELECT i, 'Customer ' || i, 'customer' || i || '@example.com' FROM n;
         UPDATE customers SET email = 'zoë@example.com' WHERE id = 7;
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL REFERENCES customers (id), total REAL);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 600)
           INSERT INTO orders SELECT i, 1 + i % 300, i * 1.5 FROM n;
         CREATE INDEX orders_customer ON orders (customer_id);
         CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 500;",
    )
    .unwrap();
    path
}

/// A small MySQL database of the test's own on `server` (dropped at the end): `customers` (300
/// rows, `customer1@example.com` to `customer300@example.com`) and `orders` with a foreign key to
/// it. A whole-database export of it takes seconds; the seed's `shop` holds a million rows.
fn small_mysql(server: &'static dbee_testkit::Server) -> (String, dbee_testkit::DropAtEnd<'static>) {
    let name = dbee_testkit::unique("m4_small");
    let guard = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{name}`")]);
    dbee_testkit::mysql(
        server,
        &format!(
            "CREATE DATABASE `{name}`; \
             CREATE TABLE `{name}`.customers (id INT PRIMARY KEY, email VARCHAR(64)); \
             INSERT INTO `{name}`.customers (id, email) WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 300) \
               SELECT n, CONCAT('customer', n, '@example.com') FROM s; \
             CREATE TABLE `{name}`.orders (id INT PRIMARY KEY, customer_id INT, FOREIGN KEY (customer_id) REFERENCES `{name}`.customers (id)); \
             INSERT INTO `{name}`.orders VALUES (1, 1), (2, 300);"
        ),
    )
    .unwrap();
    (name, guard)
}

/// The file name FILE ends in.
fn file_name(ui: &mut Ui) -> String {
    let file = ui.value("dialog-file");
    file.as_str().and_then(|f| f.rsplit('/').next()).unwrap_or_default().to_owned()
}

/// `name` with its `-YYYY-MM-DD-HHMM` stamp taken out: `dbee-2026-12-05-1432.dump` → `dbee.dump`.
fn unstamped(name: &str) -> String {
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let cut = stem.len().saturating_sub("-2026-12-05-1432".len());
    format!("{}.{ext}", &stem[..cut])
}

fn enabled(ui: &mut Ui, id: &str) -> bool {
    ui.tag(id).is_some_and(|t| t.get("enabled") != Some(&json!(false)))
}

#[test]
fn the_database_export_dialog_opens_on_postgres() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    database_dialog(&mut ui);
    assert_eq!(dialog(&mut ui), json!("exportDatabase"));
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.starts_with("pg14 · dbee, ") && t.ends_with(" tables.")), "{text}");
    assert_eq!((ui.value("dialog-what"), ui.value("dialog-scope"), ui.value("dialog-format")), (json!("both"), json!("whole"), json!("archive")));
    assert!(ui.tag("dialog-keep-owners").is_none(), "Keep owners only with SQL");
    assert!(ui.tag("dialog-tables-all").is_none(), "no list for the whole database");
    assert_eq!(unstamped(&file_name(&mut ui)), "dbee.dump");
    let tool = ui.value("dialog-tool");
    assert_eq!((tool["state"].clone(), tool["tool"].clone()), (json!("found"), json!("pg_dump")), "{tool}");
    assert!(tool["path"].as_str().is_some_and(|p| p.ends_with("/pg_dump")), "{tool}");
    assert!(ui.texts().iter().any(|(_, g)| g.text().starts_with("Runs pg_dump ") && g.text().contains("/usr/lib/postgresql/")), "the tool line");
    // The server's own pg_dump (14) runs, whose file any pg_restore reads: nothing is said of it.
    assert!(ui.tag("dialog-needs-tool17").is_none(), "{tool}");
    assert!(enabled(&mut ui, "dialog-ok"), "EXPORT on");
}

#[test]
fn sql_and_what_name_the_file_and_show_keep_owners() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    database_dialog(&mut ui);
    ui.click("dialog-format-sql");
    ui.frame();
    assert_eq!(ui.value("dialog-keep-owners"), json!(false), "off at first");
    assert_eq!(unstamped(&file_name(&mut ui)), "dbee.sql");
    ui.click("dialog-what-structure");
    ui.frame();
    assert_eq!(unstamped(&file_name(&mut ui)), "dbee.sql");
    ui.click("dialog-what-data");
    ui.frame();
    assert_eq!(unstamped(&file_name(&mut ui)), "dbee.sql");
    ui.click("dialog-format-archive");
    ui.frame();
    assert!(ui.tag("dialog-keep-owners").is_none());
    assert_eq!(unstamped(&file_name(&mut ui)), "dbee.dump");
}

#[test]
fn tables_open_with_none_ticked_and_name_the_file() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    database_dialog(&mut ui);
    ui.click("dialog-scope-tables");
    ui.frame();
    assert_eq!(ui.value("dialog-tables-all"), json!("none"), "TABLES opens with none ticked");
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off");
    let ok = ui.drawn("dialog-ok").center();
    ui.rest(ok);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Tick at least one table."), "its reason on hover");
    ui.hover_away();
    let first = drawn_tables(&mut ui).first().cloned().unwrap_or_default();
    assert!(first.contains('.'), "schema.table: {first}");
    ui.click(&format!("dialog-tables-row-{first}"));
    ui.frame();
    assert_eq!(unstamped(&file_name(&mut ui)), "dbee.dump", "the engine's name, whatever is ticked");
    let second = drawn_tables(&mut ui).get(1).cloned().unwrap_or_default();
    ui.click(&format!("dialog-tables-row-{second}"));
    ui.frame();
    assert_eq!(unstamped(&file_name(&mut ui)), "dbee.dump");
    assert!(enabled(&mut ui, "dialog-ok"));
}

/// Export Database…'s EXPORT, off, says why under the fields when nothing else on the screen
/// does: FILE empty, no table ticked; the words go once the reason is gone.
#[test]
fn export_database_off_says_why_under_the_fields() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    database_dialog(&mut ui);
    assert!(ui.tag("dialog-off").is_none(), "EXPORT on: nothing to say");
    ui.focus("dialog-file");
    ui.ctrl("A");
    ui.key("Backspace");
    ui.frame();
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off");
    assert_eq!(ui.value("dialog-off"), json!("Name the file to export to."));
    ui.text("/tmp/dbee.dump");
    ui.frame();
    assert!(ui.tag("dialog-off").is_none(), "named: the words go");
    ui.click("dialog-scope-tables");
    ui.frame();
    assert_eq!(ui.value("dialog-off"), json!("Tick at least one table."));
}

/// On pgnew (18) a pg_dump of 17 or newer runs: the line under the tool names the tool each
/// format's file needs to be read.
#[test]
fn a_tool_of_17_or_newer_says_what_the_file_needs() {
    let db = dbee_testkit::require_testdb!();
    let config = server_config(db.server("pgnew").unwrap());
    let mut ui = Ui::connected_with(db, Setup { config: Some(config), ..Setup::default() });
    database_dialog(&mut ui);
    let tool = ui.value("dialog-tool");
    assert_eq!((tool["state"].clone(), tool["tool"].clone()), (json!("found"), json!("pg_dump")), "{tool}");
    assert_eq!(ui.value("dialog-needs-tool17"), json!("The file will need pg_restore 17 or newer to read it."));
    ui.click("dialog-format-sql");
    ui.frame();
    assert_eq!(ui.value("dialog-needs-tool17"), json!("The file will need psql 17 or newer to read it."));
}

/// With no fitting tool where the session looks (an empty folder, as an isolated run with none
/// installed) the tool's state is missing and EXPORT is off. (A refusal, from the Flatpak
/// sandbox or a TLS mode the tool cannot keep, cannot be made on the test servers: its lines
/// are `database_dialogs::tests`'.)
#[cfg(unix)]
#[test]
fn a_missing_tool_turns_export_off() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = without_tools(db, egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off without a tool");
}

/// A real `pg_dump` of one table of the test's own, ticked under SCOPE TABLES and held by a lock
/// on it: the footer counts the tables and its hover names the database and the tool; once the
/// lock goes the notice says what was exported, with OPEN FOLDER, and the file is there.
#[test]
fn a_database_export_runs_in_the_footer_and_says_its_outcome() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = Ui::connected(db);
    database_dialog(&mut ui);
    let tool = ui.value("dialog-tool");
    assert_eq!(tool["state"], json!("found"), "the real pg_dump: {tool}");
    tick_only(&mut ui, &table.0);
    let held = hold_own(db, &table);
    let path = ui.home.home.join("shop.dump");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "EXPORT started it");
    ui.until("0 OF 1 in the footer", |ui| ui.tag("status-transfer-share").is_some_and(|t| t["value"].as_str().is_some_and(|s| s.contains(" of "))));
    let said = ui.value("status-transfer");
    let with = format!("Exporting dbee to shop.dump with pg_dump {}: ", tool["version"].as_str().unwrap_or_default());
    assert!(said.as_str().is_some_and(|s| s.starts_with(&with)), "{said}, wanted {with}…");
    drop(held);
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Exported 1 table of dbee to shop.dump."));
    assert_eq!(ui.value("notice-action"), json!("Open folder"));
    assert!(path.exists());
}

/// The real `pg_dump` on pg14: the one table ticked is dropped before EXPORT, so
/// `pg_dump` finds no table to dump and fails. The notice gives its first line and stays until
/// closed, and DETAILS opens its command and output, which COPY ALL copies.
#[test]
fn a_failed_database_export_says_why_and_details_shows_the_tools_output() {
    let db = dbee_testkit::require_testdb!();
    let table = Scratch::new(db, "t_gone", |t| format!("CREATE TABLE scratch.{t} (id int)"));
    let mut ui = Ui::connected(db);
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("found"), "the real pg_dump");
    tick_only(&mut ui, &table.0);
    dbee_testkit::psql(pg14_server(db), &format!("DROP TABLE scratch.{}", table.0)).unwrap();
    let path = ui.home.home.join("gone.dump");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let said = ui.value("notice");
    let said = said.as_str().unwrap_or_default().to_owned();
    assert!(
        said.starts_with("The export of dbee failed: pg_dump: error: ")
            && said.contains("no matching tables")
            && said.ends_with(" No file was written."),
        "{said}"
    );
    assert!(!path.exists(), "no file");
    // It stays: well past a notice's 8 s on egui's clock.
    ui.frames_while(|_| true, 10.0, |_, _| {});
    assert!(ui.tag("notice").is_some(), "a failure stays until closed");
    assert_eq!(ui.value("notice-action"), json!("Details"));
    ui.click("notice-action");
    ui.frame();
    ui.frame();
    assert_eq!(dialog(&mut ui), json!("output"));
    assert_eq!(ui.value("dialog-text"), json!(said), "the notice's line");
    let command = ui.value("dialog-command");
    assert!(command.as_str().is_some_and(|c| c.contains("pg_dump") && c.contains("--table=")), "{command}");
    assert!(ui.value("dialog-output").as_u64().is_some_and(|n| n > 0), "the output's lines");
    assert!(ui.texts().iter().any(|(_, g)| g.text().contains("no matching tables")), "the error line in view");
    ui.click("dialog-copy-all");
    ui.frame();
    let copied = ui.copied().unwrap_or_default();
    assert!(copied.contains("pg_dump") && copied.contains("no matching tables"), "{copied}");
    ui.key("Escape");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "Escape closes it");
}

// ---- Every format, and a query result's export ------------------------------------------------

/// A query tab on pg14 that ran `sql`, its result shown.
fn ran(db: &dbee_testkit::TestDb, sql: &str) -> Ui {
    let mut ui = Ui::connected(db);
    ui.execute("tab.newQuery", json!({ "text": sql }));
    ui.execute("query.run", json!({}));
    ui.until("the result", |ui| {
        ui.document()["query"]["running"].is_null() && ui.document()["query"]["results"].as_array().is_some_and(|r| !r.is_empty())
    });
    ui.frame();
    ui
}

/// A new query tab on `ui` that ran `sql`, its result shown.
fn run_in_tab(ui: &mut Ui, sql: &str) {
    ui.execute("tab.newQuery", json!({ "text": sql }));
    ui.execute("query.run", json!({}));
    ui.until("the result", |ui| {
        ui.document()["query"]["running"].is_null() && ui.document()["query"]["results"].as_array().is_some_and(|r| !r.is_empty())
    });
    ui.frame();
}

/// A query of 10,001 rows that reads `scratch.<table>` (its row 1): the tab keeps 10,000 of them,
/// a cut result, whose export runs the query again, so a hold on the table holds the export.
fn cut_sql(table: &Scratch) -> String {
    format!("select g, t.name from generate_series(1, 10001) as g join scratch.{} as t on t.id = 1", table.0)
}

/// The result bar's EXPORT opens the query export dialog.
fn query_dialog(ui: &mut Ui) {
    ui.click("query-export");
    ui.until("the query export dialog", |ui| ui.tag("dialog-file").is_some());
}

#[test]
fn a_query_result_exports_from_the_result_bar() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select id, status from shop.orders order by id limit 3");
    assert_eq!(ui.value("query-export"), json!({ "state": "ready", "share": null }), "EXPORT on once a result shows");
    query_dialog(&mut ui);
    assert_eq!(dialog(&mut ui), json!("queryExport"));
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.starts_with("The 3 rows of select ") && t.ends_with('.')), "all rows held: {text}");
    assert!(ui.tag("dialog-differs").is_none(), "nothing runs again, so nothing differs");
    ui.click("dialog-format-sql");
    ui.frame();
    assert_eq!(ui.value("dialog-sql-table"), json!("query_1"), "TABLE NAME from the tab's title");
    let path = ui.home.home.join("result.sql");
    type_file(&mut ui, &path);
    ui.key("Enter");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "EXPORT started it");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Exported 3 rows to result.sql."));
}

/// While the query runs (its second statement here, the first one's result showing), the result
/// bar's EXPORT and Query ▸ Export Result… are off, with one reason.
#[test]
fn export_waits_for_the_query_to_finish() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select 1 as n");
    ui.execute("query.setText", json!({ "text": "select 1 as n; select pg_sleep(30)" }));
    ui.ok("engine.execute", json!({ "command": "query.run", "params": {}, "wait": false }));
    ui.until("the run", |ui| !ui.document()["query"]["running"].is_null());
    ui.until("the result bar", |ui| ui.tag("query-export").is_some());
    assert_eq!(ui.value("query-export")["state"], json!("off"), "EXPORT off while the query runs");
    let export = ui.drawn("query-export").center();
    ui.rest(export);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Wait for the query to finish."), "its reason on hover");
    ui.hover_away();
    ui.click("menu-Query");
    ui.frame();
    ui.frame();
    let item = ui.tag("menu-query.export").expect("Export Result… in the Query menu");
    assert_eq!((item.get("enabled").cloned(), item["value"]["why"].clone()), (Some(json!(false)), json!("Wait for the query to finish.")), "{item}");
    ui.key("Escape");
    ui.execute("query.cancel", json!({}));
}

/// At 640 × 420 FILE shows whole when the query export dialog opens, whatever its text says: a
/// cut result that won't run again (its sentence, two lines there) and one that runs again with
/// three items that differ (folded to one line there, the whole on hover) never push it under the
/// body's edge.
#[test]
fn a_cut_results_dialog_shows_file_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let rows = Scratch::new(db, "t_locks", |t| format!("CREATE TABLE scratch.{t} AS SELECT g AS id FROM generate_series(1, 10001) AS g"));
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    let three = "create temp table tmp_a as select 1 as a; create temp table tmp_b as select 1 as b; \
                 create temp table tmp_c as select 1 as c; select g from generate_series(1, 10001) as g, tmp_a, tmp_b, tmp_c";
    for (case, sql) in [("locksRows", format!("select id from scratch.{} for update", rows.0)), ("3 differs", three.to_owned())] {
        run_in_tab(&mut ui, &sql);
        ui.execute("query.export", json!({ "dialog": true }));
        ui.until("the query export dialog", |ui| ui.tag("dialog-file").is_some());
        ui.frame();
        if case == "locksRows" {
            let said = "This statement locks rows, so it won't run again: only the 10,000 rows shown are saved.";
            assert_eq!(ui.value("dialog-text"), json!(said), "the engine's reason in the window's words");
        } else {
            let differs = ui.value("dialog-differs");
            assert_eq!(differs.as_array().map(Vec::len), Some(3), "{differs}");
        }
        let (file, ok) = (rect(&mut ui, "dialog-file"), rect(&mut ui, "dialog-ok"));
        assert!(file.height() >= 27.0, "{case}: FILE whole, not {:.1} px of it: {file:?}", file.height());
        assert!(file.bottom() <= ok.top() - 20.0, "{case}: FILE above the buttons' gap: {file:?}, {ok:?}");
        if ui.tag("dialog-differs").is_some() {
            let differs = rect(&mut ui, "dialog-differs");
            assert!(differs.bottom() <= ok.top() - 20.0, "{case}: the differs line in view: {differs:?}, {ok:?}");
        }
        ui.key("Escape");
        ui.frame();
    }
}

#[test]
fn the_options_row_keeps_its_height_across_formats() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select 1 as n");
    query_dialog(&mut ui);
    let mut tops = Vec::new();
    for f in ["csv", "json", "jsonl", "sql"] {
        ui.click(&format!("dialog-format-{f}"));
        ui.frame();
        tops.push((f, rect(&mut ui, "dialog-file").top(), rect(&mut ui, "dialog-ok").top()));
    }
    assert!(tops.windows(2).all(|w| w[0].1 == w[1].1 && w[0].2 == w[1].2), "FILE and the buttons never move: {tops:?}");
}

/// A cut result that runs again: the text says the query runs again, and DIFFERS lists what
/// the re-run's session will not have: nothing for a query of the server's own tables, one item
/// per temporary table of the tab's session it reads.
#[test]
fn a_cut_result_that_runs_again_lists_what_differs() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected(db);
    let cases = [
        (0, "select g from generate_series(1, 10001) as g"),
        (1, "create temp table tmp_one as select 1 as a; select g from generate_series(1, 10001) as g, tmp_one"),
        (
            3,
            "create temp table tmp_a as select 1 as a; create temp table tmp_b as select 1 as b; create temp table tmp_c as select 1 as c; \
             select g from generate_series(1, 10001) as g, tmp_a, tmp_b, tmp_c",
        ),
    ];
    for (n, sql) in cases {
        run_in_tab(&mut ui, sql);
        query_dialog(&mut ui);
        let text = ui.value("dialog-text");
        assert!(text.as_str().is_some_and(|t| t.starts_with("All ") && t.ends_with(". The query runs again to write them.")), "{text}");
        if n == 0 {
            assert!(ui.tag("dialog-differs").is_none(), "no list without items");
        } else {
            let differs = ui.value("dialog-differs");
            let codes: Vec<Json> = differs.as_array().map(|d| d.iter().map(|i| i["code"].clone()).collect()).unwrap_or_default();
            assert_eq!(codes, vec![json!("temporaryTable"); n], "{n} items, each its own: {differs}");
        }
        ui.key("Escape");
        ui.frame();
    }
}

/// A cut result whose re-run the server refuses (the statement writes: `nextval`, which the re-run's
/// read-only transaction refuses) says so in a notice that stays, and its EXPORT ROWS SHOWN writes
/// the 10,000 rows the tab shows into the file asked for. The sequence moved for the tab's own
/// run only.
#[test]
fn a_refused_rerun_exports_the_rows_shown_from_its_notice() {
    let db = dbee_testkit::require_testdb!();
    let t = Scratch::new(db, "rerun_seq", |n| format!("CREATE TABLE scratch.{n} (id serial)"));
    let seq = format!("scratch.{}_id_seq", t.0);
    let mut ui = ran(db, &format!("select nextval('{seq}') as n from generate_series(1, 10001)"));
    query_dialog(&mut ui);
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.ends_with("The query runs again to write them.")), "words cannot tell: {text}");
    let path = ui.home.home.join("seq.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("The statement tried to write, so dbee did not run it again. The 10,000 rows shown can still be exported."));
    assert_eq!(ui.value("notice-action"), json!("Export rows shown"));
    assert!(!path.exists(), "nothing written");
    ui.click("notice-action");
    let exported = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Exported")));
    ui.until("the export's notice", exported);
    assert_eq!(ui.value("notice"), json!("Exported 10,000 rows to seq.csv."));
    let file = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = file.lines().collect();
    assert_eq!(
        (lines.len(), lines.first().copied(), lines.get(1).copied(), lines.last().copied()),
        (10_001, Some("n"), Some("1"), Some("10000")),
        "the header and the rows the tab shows"
    );
    let last = dbee_testkit::psql(pg14_server(db), &format!("SELECT last_value FROM {seq}")).unwrap();
    assert_eq!(last.trim(), "10001", "the sequence moved for the tab's run only");
}

/// A cut result of a temporary table of the tab's session: the re-run is refused, the
/// notice names the table and offers the rows shown, and EXPORT ROWS SHOWN writes them.
#[test]
fn a_rerun_of_a_temporary_table_offers_the_rows_shown() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "create temp table m4_tt as select generate_series(1, 10001) as n; select n from m4_tt order by n");
    query_dialog(&mut ui);
    let path = ui.home.home.join("tt.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Exporting"))));
    assert_eq!(
        ui.value("notice"),
        json!(
            "The statement reads m4_tt, a temporary table of this tab's session that another connection cannot read, so dbee did not run it again. The 10,000 rows shown can still be exported."
        )
    );
    assert!(!path.exists(), "nothing written");
    ui.click("notice-action");
    let exported = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Exported")));
    ui.until("the export's notice", exported);
    let file = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = file.lines().collect();
    assert_eq!((lines.len(), lines.get(1).copied(), lines.last().copied()), (10_001, Some("1"), Some("10000")), "the rows the tab shows");
}

/// EXPORT ROWS SHOWN is the offer of the result its re-run was refused for: once the tab runs
/// another statement the offer is gone, and a click where it was writes no file.
#[test]
fn the_rows_shown_offer_goes_when_the_tab_runs_again() {
    let db = dbee_testkit::require_testdb!();
    let t = Scratch::new(db, "rerun_gone", |n| format!("CREATE TABLE scratch.{n} (id serial)"));
    let seq = format!("scratch.{}_id_seq", t.0);
    let mut ui = ran(db, &format!("select nextval('{seq}') as n from generate_series(1, 10001)"));
    query_dialog(&mut ui);
    let path = ui.home.home.join("gone.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the offer", |ui| ui.tag("notice-action").is_some());
    let at = ui.centre("notice-action");
    ui.execute("query.setText", json!({ "text": "select 2 as other" }));
    ui.execute("query.run", json!({}));
    ui.until("the other result", |ui| {
        ui.document()["query"]["running"].is_null() && ui.document()["query"]["results"][0]["columns"][0]["name"] == json!("other")
    });
    ui.frame();
    assert!(ui.tag("notice-action").is_none(), "the offer went with its result");
    ui.frame_with(vec![
        egui::Event::PointerMoved(at),
        egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
        egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
    ]);
    for _ in 0..20 {
        ui.frame();
    }
    assert!(transfers(&mut ui).is_empty(), "no export started");
    assert!(!path.exists(), "no file written");
}

/// EXPORT ROWS SHOWN belongs to the result the export started from: a held export of a cut
/// result, whose re-run fails on the server once the tab shows another result, offers nothing.
#[test]
fn the_rows_shown_offer_is_bound_when_the_export_starts() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let gone = Scratch::new(db, "t_gone", |n| format!("CREATE TABLE scratch.{n} (id int); INSERT INTO scratch.{n} VALUES (1)"));
    // The re-run waits for the held table, then looks for the second one, dropped meanwhile.
    let sql = format!("{} join scratch.{} as u on u.id = 1", cut_sql(&table), gone.0);
    let mut ui = ran(db, &sql);
    let held = hold_own(db, &table);
    query_dialog(&mut ui);
    let path = ui.home.home.join("bound.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the export running", |ui| !transfers(ui).is_empty());
    ui.execute("query.setText", json!({ "text": "select 2 as other" }));
    ui.execute("query.run", json!({}));
    ui.until("the other result", |ui| {
        ui.document()["query"]["running"].is_null() && ui.document()["query"]["results"][0]["columns"][0]["name"] == json!("other")
    });
    assert!(!transfers(&mut ui).is_empty(), "the export still runs when the tab shows the other result");
    dbee_testkit::psql(pg14_server(db), &format!("DROP TABLE scratch.{}", gone.0)).unwrap();
    drop(held);
    ui.until("the failure's notice", |ui| transfers(ui).is_empty() && ui.tag("notice").is_some());
    ui.frame();
    let said = ui.value("notice");
    let failure = format!("relation \"scratch.{}\" does not exist", gone.0);
    assert!(said.as_str().is_some_and(|s| s.contains(&failure)), "the server's failure: {said}");
    assert!(ui.tag("notice-action").is_none(), "no offer of rows the export was not asked for: {:?}", ui.tag("notice-action"));
    assert!(!path.exists(), "nothing written");
}

/// An export refused at once for a reason that is not FILE's (another export started meanwhile)
/// closes its dialog and says why in a notice that stays until closed: the dialog the user was
/// reading is gone, so its words must not go by themselves.
#[test]
fn a_refusal_that_closes_the_dialog_says_why_until_closed() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = on_own(db, &table);
    let _held = hold_own(db, &table);
    export_dialog(&mut ui);
    let path = ui.home.home.join("second.csv");
    type_file(&mut ui, &path);
    start_export_of(&mut ui, &table.0);
    ui.until("the first export", |ui| !transfers(ui).is_empty());
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "the refusal is not FILE's: the dialog closes");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("An export is running."));
    ui.frames_while(|_| true, 10.0, |_, _| {});
    assert!(ui.tag("notice").is_some(), "it stays until closed, well past a notice's 4 s");
    ui.click("status-cancel");
    ui.until("the transfer gone", |ui| ui.tag("status-transfer").is_none());
}

#[test]
fn the_result_bars_export_runs_cancels_and_says_why_it_is_off() {
    let db = dbee_testkit::require_testdb!();
    let table = own_table(db);
    let mut ui = ran(db, "set search_path to shop");
    let hover = |ui: &mut Ui| ui.tag("query-export").and_then(|t| t.get("enabled").cloned());
    assert_eq!(ui.value("query-export")["state"], "off", "a statement without rows");
    assert_eq!(hover(&mut ui), Some(json!(false)));
    let export = ui.drawn("query-export").center();
    ui.rest(export);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "This statement returned no rows."), "its reason on hover");
    ui.hover_away();
    // A cut result, then its export from the bar, held by the lock on the table it reads; a
    // click cancels it.
    run_in_tab(&mut ui, &cut_sql(&table));
    ui.until("the result", |ui| ui.tag("query-export").is_some_and(|t| t["value"]["state"] == "ready"));
    let _held = hold_own(db, &table);
    query_dialog(&mut ui);
    let path = ui.home.home.join("q.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the cell running", |ui| ui.value("query-export")["state"] == "running");
    ui.click("query-export");
    ui.until("ready again", |ui| ui.value("query-export")["state"] == "ready" && ui.document()["transfers"] == json!([]));
    assert!(!path.exists(), "the cancelled export left no file");
    // Another export on the connection: off, in plain words.
    start_export_of(&mut ui, &table.0);
    ui.until("off while another export runs", |ui| ui.value("query-export")["state"] == "off");
    let export = ui.drawn("query-export").center();
    ui.rest(export);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "An export is already running."), "its reason on hover");
    ui.execute("export.cancel", json!({}));
}

// ---- The tool block, the sandbox line, the refusal line, LOOK AGAIN ----------------------------

/// No fitting `pg_dump` (the session's one folder holds stand-in tools 13.22, older than pg14
/// needs): the block says what is needed for which server, what was found and why it does not
/// fit, and what to install; LOOK AGAIN searches again and finds the 18.7 installed meanwhile.
#[cfg(unix)]
#[test]
fn a_missing_tool_shows_the_block_and_look_again_finds_it() {
    let db = dbee_testkit::require_testdb!();
    let home = dbee_testkit::temp_home(None, None);
    let tools = stub_tools(&home.home, "tools", Some("13.22"));
    let mut ui = isolated(db, home, vec![tools], egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"), "{}", ui.value("dialog-tool"));
    // The block draws the engine's tool state as given: read it back.
    let d = ui.document();
    let state = d["tools"].as_array().and_then(|t| t.iter().find(|t| t["tools"]["family"] == "postgres")).map(|t| t["tools"].clone());
    let state = state.unwrap_or_else(|| panic!("the tool state: {}", d["tools"]));
    let (tool, at_least) = (state["needs"]["tool"].as_str().unwrap_or_default(), state["needs"]["atLeast"].as_str().unwrap_or_default());
    let first = format!("dbee needs {tool} {at_least} or newer for PostgreSQL ");
    assert!(ui.texts().iter().any(|(_, g)| g.text().starts_with(&first)), "the block's first line: {first}");
    let found = ui.value("dialog-tool-found");
    let found_tool = state["found"][0]["tool"].as_str().unwrap_or_default();
    assert!(
        found.as_str().is_some_and(|f| f.starts_with(&format!("Found: {found_tool} ")) && f.contains(&format!("older than {at_least}"))),
        "{found}"
    );
    assert_eq!(ui.value("dialog-install"), state["install"]["line"], "the install sentence as the engine gives it");
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off without a tool");
    let ok = ui.drawn("dialog-ok").center();
    ui.rest(ok);
    let why = format!("dbee needs {tool} {at_least} or newer.");
    assert!(ui.texts().iter().any(|(_, g)| g.text() == why), "its reason on hover: {why}");
    ui.hover_away();
    // Tools of a fitting version installed meanwhile, in the same folder: LOOK AGAIN finds them.
    stub_tools(&ui.home.home, "tools", Some("18.7"));
    ui.click("dialog-look-again");
    ui.until("the tool found again", |ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] == "found"));
    assert!(ui.tag("dialog-tool-found").is_none() && ui.tag("dialog-look-again").is_none(), "no block once found");
    assert!(enabled(&mut ui, "dialog-ok"), "EXPORT on");
}

/// A tool in a folder others can write to is not run: its `Found:` line gives the engine's
/// reason, which names what others can write.
#[cfg(unix)]
#[test]
fn a_tool_that_is_not_trusted_is_found_with_the_engines_reason() {
    use std::os::unix::fs::PermissionsExt;
    let db = dbee_testkit::require_testdb!();
    let home = dbee_testkit::temp_home(None, None);
    let tools = stub_tools(&home.home, "tools", Some("18.7"));
    std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut ui = isolated(db, home, vec![tools], egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"), "{}", ui.value("dialog-tool"));
    let d = ui.document();
    let state = d["tools"].as_array().and_then(|t| t.iter().find(|t| t["tools"]["family"] == "postgres")).map(|t| t["tools"].clone());
    let state = state.unwrap_or_else(|| panic!("the tool state: {}", d["tools"]));
    let why = &state["found"][0]["why"];
    assert_eq!(why["code"], json!("notTrusted"), "{state}");
    let reason = why["message"].as_str().unwrap_or_default().trim_end_matches('.');
    assert!(reason.contains("writable by others"), "the engine names what others can write: {reason}");
    let found = ui.value("dialog-tool-found");
    assert!(found.as_str().is_some_and(|f| f.contains(&format!(", {reason}."))), "{found} gives the engine's reason: {reason}");
}

/// A `toolMissing` that comes late, as the job's error after the dialog closed (the tool the
/// dialog found is gone when the export's job looks for it), opens nothing unasked: its notice
/// stays until closed, and REOPEN brings the dialog back as it was, with the block.
#[cfg(unix)]
#[test]
fn a_tool_missing_that_comes_late_says_so_and_reopen_brings_the_dialog_back() {
    let db = dbee_testkit::require_testdb!();
    let home = dbee_testkit::temp_home(None, None);
    let tools = stub_tools(&home.home, "tools", Some("18.7"));
    let mut ui = isolated(db, home, vec![tools.clone()], egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("found"), "the stand-in pg_dump");
    // An archive, which the stand-in makes; only the structure.
    ui.click("dialog-what-structure");
    ui.frame();
    let path = ui.home.home.join("late.dump");
    type_file(&mut ui, &path);
    assert!(enabled(&mut ui, "dialog-ok"), "EXPORT on: {:?}", ui.tag("dialog-ok"));
    std::fs::remove_dir_all(&tools).unwrap();
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "EXPORT started it");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "no dialog opens unasked");
    let said = ui.value("notice");
    assert!(said.as_str().is_some_and(|s| s.starts_with("dbee can't find pg_dump ") && s.ends_with(" No file was written.")), "{said}");
    assert_eq!(ui.value("notice-action"), json!("Reopen"));
    ui.click("notice-action");
    ui.until("the dialog back", |ui| ui.inspect()["dialog"] == json!("exportDatabase"));
    ui.frame();
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    assert!(ui.tag("dialog-look-again").is_some(), "the block");
    assert_eq!(ui.value("dialog-file"), json!(path.display().to_string()), "FILE as it was");
    assert_eq!(ui.value("dialog-what"), json!("structure"), "WHAT as it was");
    assert!(!path.exists());
}

/// At 640 × 420 what stops the export is in view when the dialog opens: it comes first in the
/// body, under the text line, not below FILE where the body would have to scroll to it.
#[cfg(unix)]
#[test]
fn what_stops_the_export_is_in_view_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = without_tools(db, egui::vec2(640.0, 420.0));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    let (tool, what, ok) = (rect(&mut ui, "dialog-tool"), rect(&mut ui, "dialog-what"), rect(&mut ui, "dialog-ok"));
    assert!(tool.top() >= 0.0 && tool.bottom() < what.top(), "above WHAT: {tool:?}, {what:?}");
    assert!(tool.bottom() <= ok.top(), "above the buttons: {tool:?}, {ok:?}");
}

/// The tool block offers CHOOSE TOOL… beside LOOK AGAIN, on the same row, to its right.
#[cfg(unix)]
#[test]
fn the_tool_block_offers_choose_tool_beside_look_again() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = without_tools(db, egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    let (again, choose) = (rect(&mut ui, "dialog-look-again"), rect(&mut ui, "dialog-choose-tool"));
    assert!((again.center().y - choose.center().y).abs() < 1.0 && choose.left() > again.right(), "{again:?}, {choose:?}");
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "CHOOSE TOOL…"), "its words");
}

/// A tool the user picked (`database.setTool` with a folder of stand-in tools): the line names
/// it, with CHANGE and SEARCH AGAIN; SEARCH AGAIN forgets the pick and the dialog finds the
/// machine's tool. (`database.setTool` runs as a job: a search started before it ends finds the
/// pick still kept.)
#[cfg(unix)]
#[test]
fn a_picked_tool_offers_change_and_search_again() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected(db);
    let tools = stub_tools(&ui.home.home, "picked", Some("18.7"));
    ui.execute("database.setTool", json!({ "family": "postgres", "path": tools }));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("picked"));
    assert!(ui.tag("dialog-tool-change").is_some() && ui.tag("dialog-tool-search-again").is_some(), "CHANGE and SEARCH AGAIN");
    assert!(enabled(&mut ui, "dialog-ok"), "EXPORT on with a picked tool");
    ui.click("dialog-tool-search-again");
    let state = |ui: &mut Ui| ui.tag("dialog-tool").map(|t| t["value"]["state"].clone());
    ui.until("the pick gone from the line", |ui| state(ui) != Some(json!("picked")));
    ui.until("the search's end", |ui| state(ui) != Some(json!("asking")));
    assert_eq!(state(&mut ui), Some(json!("found")), "the machine's tool: {}", ui.value("dialog-tool"));
    assert!(ui.tag("dialog-tool-change").is_none(), "nothing picked: no CHANGE");
    assert!(ui.tag("dialog-tool-pick-refused").is_none(), "the pick was forgotten without a refusal");
}

// ---- Import a database (PostgreSQL, real files) --------------------------------

/// `database.export` of the connection's database with the real pg_dump into the home as `name`:
/// an archive for `.dump`, else plain SQL.
fn exported(ui: &mut Ui, name: &str) -> std::path::PathBuf {
    let path = ui.home.home.join(name);
    let format = if name.ends_with(".dump") { "archive" } else { "sql" };
    ui.execute("database.export", json!({ "format": format, "path": path }));
    path
}

/// A window of `size` on a new database of its own on pg14, with two tables in schema `shop`,
/// dropped at the end (the guard comes first, so the window closes before it). A whole-database
/// dump of it reads only what the test made; one of pg14's shared `dbee` fails when another test
/// drops a table of its own there meanwhile. The `String` is the database's name.
fn on_own_database(db: &dbee_testkit::TestDb, size: egui::Vec2) -> (dbee_testkit::DropAtEnd<'_>, String, Ui) {
    let server = pg14_server(db);
    let own = dbee_testkit::unique("m4_own");
    let drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{own}\" WITH (FORCE)")]);
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{own}\"")).unwrap();
    for sql in
        ["CREATE SCHEMA shop", "CREATE TABLE shop.orders (id int PRIMARY KEY, note text)", "CREATE TABLE shop.parts (id int PRIMARY KEY, name text)"]
    {
        sql_on(db, server, &own, sql);
    }
    let mut config = pg14(db);
    config.database = own.clone();
    let ui = Ui::connected_with(db, Setup { config: Some(config), size, ..Setup::default() });
    (drop, own, ui)
}

/// NAME set to `name`, as typed.
fn type_name(ui: &mut Ui, name: &str) {
    ui.focus("dialog-name");
    ui.ctrl("A");
    ui.text(name);
    ui.frame();
}

/// What a file the connection's psql runs says before IMPORT.
const RUNS_PSQL: &str = "psql runs this file like a script, with your connection's rights: import only a file you trust.";

/// A real archive read and fit to import: one plain line under its facts names the program that
/// runs it (psql, which runs the script pg_restore writes) and says it runs like a script with the
/// connection's rights; it stands before NAME and the main button, also in the small window.
#[test]
fn a_read_dump_says_whose_rights_it_runs_with_before_import() {
    let db = dbee_testkit::require_testdb!();
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(640.0, 420.0));
    let path = exported(&mut ui, "shop.dump");
    import_file(&mut ui, &path);
    assert_eq!(ui.value("dialog-trust"), json!(RUNS_PSQL));
    let (facts, trust, name) = (rect(&mut ui, "dialog-file-facts"), rect(&mut ui, "dialog-trust"), rect(&mut ui, "dialog-name"));
    assert!(facts.bottom() <= trust.top() && trust.bottom() <= name.top(), "facts {facts:?}, then the line {trust:?}, then NAME {name:?}");
    assert!(trust.top() >= 0.0 && trust.bottom() <= 420.0, "in view: {trust:?}");
}

/// A real archive of a database of its own: its fact line; its tool, the engine's (pg_restore and
/// the psql beside it, found); its tables, all ticked; NAME the engine's suggestion, the file's
/// database and day; Keep owners and grants offered, off; IMPORT on and nothing said under the
/// fields. The keyboard starts on FILE.
#[test]
fn import_database_reads_the_file_and_says_what_it_is() {
    let db = dbee_testkit::require_testdb!();
    let (_own, own, mut ui) = on_own_database(db, egui::vec2(1400.0, 900.0));
    menu(&mut ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    assert!(ui.focused("dialog-file"), "the keyboard starts on FILE");
    assert_eq!(ui.value("dialog-off"), json!("Choose a file to import."), "why IMPORT is off, on the screen");
    ui.key("Escape");
    ui.frame();
    let path = exported(&mut ui, "shop.dump");
    import_file(&mut ui, &path);
    let facts = ui.value("dialog-file-facts");
    assert!(facts.as_str().is_some_and(|f| f.starts_with(&format!("Archive of {own} from PostgreSQL 14.")) && f.ends_with(" tables.")), "{facts}");
    let tool = ui.value("dialog-tool");
    assert_eq!((tool["state"].clone(), tool["tool"].clone()), (json!("found"), json!("pg_restore and psql")), "an archive's two programs: {tool}");
    assert_eq!(ui.value("dialog-tables-all"), json!("all"), "an archive's tables, all ticked");
    let name = ui.value("dialog-name");
    assert!(name.as_str().is_some_and(|n| n.starts_with(&format!("{own}_20"))), "the file's database and day: {name}");
    assert_eq!(ui.value("dialog-keep-owners"), json!(false));
    assert!(ui.tag("dialog-owners").is_none(), "an archive's owners are a choice");
    assert_eq!(ui.value("dialog-ok"), json!("Import"));
    assert!(enabled(&mut ui, "dialog-ok"));
    assert!(ui.tag("dialog-off").is_none(), "nothing stops it");
}

/// Real plain SQL of a database of its own, gzipped: read through the gzip (a plain dump does not
/// name its database); psql is its tool; no tables are listed and Keep owners and grants is not
/// offered: one line says the file's owners and grants are applied as written.
#[test]
fn plain_sql_runs_in_psql_and_its_owners_are_applied_as_written() {
    let db = dbee_testkit::require_testdb!();
    let gzip = dbee_testkit::require_tool!(dbee_testkit::on_path("gzip"), "gzip");
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(1400.0, 900.0));
    let path = exported(&mut ui, "shop.sql");
    let out = std::process::Command::new(gzip).arg("-f").arg(&path).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let gzipped = ui.home.home.join("shop.sql.gz");
    import_file(&mut ui, &gzipped);
    let facts = ui.value("dialog-file-facts");
    assert!(facts.as_str().is_some_and(|f| f.starts_with("Plain SQL, gzip-compressed from PostgreSQL 14.")), "a .gz is read: {facts}");
    let tool = ui.value("dialog-tool");
    assert_eq!((tool["state"].clone(), tool["tool"].clone()), (json!("found"), json!("psql")), "{tool}");
    assert_eq!(ui.value("dialog-trust"), json!(RUNS_PSQL));
    assert!(ui.tag("dialog-tables-all").is_none(), "plain SQL lists no tables");
    assert!(ui.tag("dialog-keep-owners").is_none(), "nothing to keep or leave out");
    assert_eq!(ui.value("dialog-owners"), json!("Owners and grants are applied as written: the roles must exist on this server."));
    assert!(enabled(&mut ui, "dialog-ok"));
}

/// What does not fit says why under FILE, in the engine's words, and IMPORT is off with nothing
/// said under the fields: a real plain dump cut before pg_dump's last line, a MySQL dump, a
/// SQLite database file, an empty file. SQL no known tool made fits: dbee doesn't know what made
/// it, and psql runs it.
#[test]
fn an_incomplete_or_mismatched_file_says_why_under_file() {
    let db = dbee_testkit::require_testdb!();
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(1400.0, 900.0));
    let whole = std::fs::read_to_string(exported(&mut ui, "whole.sql")).unwrap();
    let cut = ui.home.home.join("cut.sql");
    std::fs::write(&cut, &whole[..whole.find("CREATE TABLE").unwrap_or(whole.len() / 2)]).unwrap();
    import_file(&mut ui, &cut);
    assert_eq!(ui.value("dialog-file-error"), json!("This file is cut short: it lacks the last line pg_dump writes."));
    assert_eq!(ui.value("dialog-file-what-to-do"), json!("Export it again, or copy the whole file."));
    assert!(!enabled(&mut ui, "dialog-ok"), "off for a cut file");
    assert!(ui.tag("dialog-off").is_none(), "said once, under FILE");
    let other = ui.home.home.join("other.sql");
    std::fs::write(
        &other,
        "-- MySQL dump 10.13  Distrib 8.0.46, for Linux (x86_64)\nCREATE TABLE t (a int);\n-- Dump completed on 2026-12-05 20:00:00\n",
    )
    .unwrap();
    let sqlite = small_sqlite(&ui.home.home.join("files"));
    let empty = ui.home.home.join("empty.sql");
    std::fs::write(&empty, " \n\n").unwrap();
    for (path, why, what) in [
        (&other, "This file is a MySQL dump; this connection is PostgreSQL.", "Import it into a MySQL connection."),
        (&sqlite, "This file is a SQLite database file; this connection is PostgreSQL.", "Import it into a SQLite connection."),
        (&empty, "The file is empty.", "Choose the file that holds the dump."),
    ] {
        ui.key("Escape");
        ui.frame();
        import_file(&mut ui, path);
        assert_eq!(ui.values(["dialog-file-error", "dialog-file-what-to-do"]), [json!(why), json!(what)], "{}", path.display());
        assert!(ui.tag("dialog-file-facts").is_none() && ui.tag("dialog-tool").is_none(), "no fact or tool line over the error");
        assert!(!enabled(&mut ui, "dialog-ok"));
    }
    ui.key("Escape");
    ui.frame();
    let hand = ui.home.home.join("hand.sql");
    std::fs::write(&hand, "CREATE TABLE parts (id integer);\n").unwrap();
    import_file(&mut ui, &hand);
    assert_eq!(ui.value("dialog-file-facts"), json!("Plain SQL. dbee doesn't know what made it: psql runs it as written."));
    assert!(enabled(&mut ui, "dialog-ok"), "it fits");
}

/// A real plain file whose statement fails in psql: the notice gives psql's words and says no
/// database was left behind, and there is none.
#[test]
fn a_failed_database_import_says_no_database_was_left_behind() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let mut ui = on_orders(db);
    let path = ui.home.home.join("owned.sql");
    let body = "CREATE TABLE public.parts (id integer);\nALTER TABLE public.parts OWNER TO m4_no_such_role;\n";
    std::fs::write(&path, format!("{PG_HEAD}{body}{PG_END}")).unwrap();
    import_file(&mut ui, &path);
    type_name(&mut ui, &name);
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the notice", ended);
    let said = ui.value("notice");
    let said = said.as_str().unwrap_or_default();
    assert!(said.contains("m4_no_such_role") && said.ends_with("No database was left behind."), "{said}");
    assert!(!said.contains("Keep owners"), "a plain file has no Keep owners and grants: {said}");
    assert!(no_database(db, &name), "no database left");
}

/// A real import that runs until cancelled (its file waits in the server): the footer shows its
/// share, its file and the new database it goes into; CANCEL stops it, says nothing, and leaves
/// no database.
#[test]
fn a_database_import_shows_its_share_and_target_then_stops() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let mut ui = on_orders(db);
    let path = ui.home.home.join("slow.sql");
    std::fs::write(&path, format!("{PG_HEAD}CREATE TABLE public.parts (id integer);\nSELECT pg_sleep(60);\n{PG_END}")).unwrap();
    import_file(&mut ui, &path);
    type_name(&mut ui, &name);
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.until("IMPORTING in the footer", |ui| ui.tag("status-transfer-share").is_some() && ui.tag("status-cancel").is_some());
    let share = ui.value("status-transfer-share");
    assert!(share.as_str().is_some_and(|s| s.ends_with('%')), "a share: {share}");
    let said = ui.value("status-transfer");
    let into = format!("Importing slow.sql into {name}: ");
    assert!(said.as_str().is_some_and(|s| s.starts_with(&into)), "the file and the new database it goes into: {said}");
    ui.click("status-cancel");
    ui.until("the transfer gone", |ui| ui.tag("status-transfer").is_none());
    ui.frame();
    assert!(ui.tag("notice").is_none(), "a cancel says nothing");
    assert!(no_database(db, &name), "the new database dropped");
}

/// Tables picked from a real archive into a new database: one table ticked of three, and the
/// done notice names what the engine left out because it needs a table that is not picked.
#[test]
fn a_pick_into_a_new_database_says_what_it_left_out() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (src, name) = (dbee_testkit::unique("m4_src"), dbee_testkit::unique("m4_win"));
    let _drop = dbee_testkit::DropAtEnd::new(server, [src.clone(), name.clone()].map(|d| format!("DATABASE IF EXISTS \"{d}\" WITH (FORCE)")));
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{src}\"")).unwrap();
    for sql in [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.tenants (id int PRIMARY KEY)",
        "CREATE TABLE sc.audit (note text)",
        "CREATE TABLE sc.docs (id int PRIMARY KEY, tenant int REFERENCES sc.tenants (id))",
        "ALTER TABLE sc.docs ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY mine ON sc.docs AS RESTRICTIVE USING (tenant IN (SELECT id FROM sc.tenants))",
        "CREATE RULE noted AS ON INSERT TO sc.docs DO ALSO INSERT INTO sc.audit VALUES ('doc')",
        "CREATE VIEW sc.docs_v AS SELECT id FROM sc.docs",
    ] {
        sql_on(db, server, &src, sql);
    }
    let mut config = pg14(db);
    config.database = src.clone();
    let mut ui = Ui::connected_with(db, Setup { config: Some(config), ..Setup::default() });
    let path = exported(&mut ui, "picked.dump");
    import_file(&mut ui, &path);
    ui.until("the archive's tables listed", |ui| drawn_tables(ui).len() == 3);
    for table in ["sc.tenants", "sc.audit"] {
        ui.click(&format!("dialog-tables-row-{table}"));
        ui.frame();
    }
    assert_eq!(ui.value("dialog-tables-row-sc.docs"), json!(true), "sc.docs alone ticked");
    type_name(&mut ui, &name);
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the notice", ended);
    let said = ui.value("notice");
    let said = said.as_str().unwrap_or_default();
    assert!(said.starts_with(&format!("Imported into the new database {name}. 4 left out: ")), "{said}");
    assert!(said.contains("(it needs the table sc.tenants, which is not picked)"), "{said}");
}

#[test]
fn a_new_postgres_database_offers_open() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(1400.0, 900.0));
    let path = exported(&mut ui, "shop.dump");
    import_file(&mut ui, &path);
    type_name(&mut ui, &name);
    // Each step says when it is the one that did not happen: IMPORT on, the click started the
    // import.
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "IMPORT started it");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the notice", ended);
    assert_eq!(ui.value("notice"), json!(format!("Imported into the new database {name}.")));
    assert_eq!(ui.value("notice-action"), json!("Open"), "OPEN switches the connection to it");
}

/// At 640 × 420 a real archive whose format no pg_restore found can read (its format byte raised
/// past every release's): the tool block stops the import, so it comes first in the body, in view;
/// its found lines say why each does not fit, no program is named to run the file, and IMPORT is
/// off.
#[test]
fn a_missing_restore_tool_comes_first_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(640.0, 420.0));
    let path = exported(&mut ui, "newer.dump");
    let mut bytes = std::fs::read(&path).unwrap();
    // `PGDMP`, then the format's major and minor.
    bytes[6] = 99;
    std::fs::write(&path, bytes).unwrap();
    import_file(&mut ui, &path);
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    let found = ui.value("dialog-tool-found");
    assert!(found.as_str().is_some_and(|f| f.starts_with("Found: pg_restore ") && f.contains("1.99")), "{found}");
    assert!(ui.tag("dialog-trust").is_none(), "no program chosen to name");
    // In view, as the body's first line; FILE scrolls below the tool block.
    let tool = ui.drawn("dialog-tool");
    assert!(tool.bottom() < 420.0, "in view");
    assert!(!enabled(&mut ui, "dialog-ok"));
}

/// A tool folder picked for the import (the folder of the psql found, through `database.setTool`):
/// the tool line says it was picked and offers SEARCH AGAIN, which forgets the pick; the dialog
/// reads the file again once `database.setTool` has forgotten it, and names the psql found.
#[test]
fn search_again_forgets_the_imports_pick_before_the_file_is_read_again() {
    let db = dbee_testkit::require_testdb!();
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(1400.0, 900.0));
    let path = exported(&mut ui, "shop.sql");
    import_file(&mut ui, &path);
    let found = ui.value("dialog-tool");
    assert_eq!(found["state"], json!("found"), "{found}");
    let folder = std::path::Path::new(found["path"].as_str().unwrap()).parent().unwrap().to_path_buf();
    ui.key("Escape");
    ui.frame();
    ui.execute("database.setTool", json!({ "family": "postgres", "path": folder }));
    import_file(&mut ui, &path);
    assert_eq!(ui.value("dialog-tool")["state"], json!("picked"), "the folder picked");
    ui.click("dialog-tool-search-again");
    let forgotten = |ui: &mut Ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] == "found");
    ui.until("the pick forgotten and the file read again", forgotten);
    assert!(ui.tag("dialog-tool-pick-refused").is_none(), "nothing refused");
    assert!(enabled(&mut ui, "dialog-ok"));
}

/// Import Database's text line names a new database on the connection; at 640 × 420 a real
/// archive read brings NAME whole into view above the buttons, and the body's top edge cuts
/// no line in half: the body shows FILE's label whole, or starts at FILE's field.
#[test]
fn the_import_dialogs_text_names_a_new_database_and_name_is_in_view() {
    let db = dbee_testkit::require_testdb!();
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(640.0, 420.0));
    let path = exported(&mut ui, "shop.dump");
    menu(&mut ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    // FILE's field below the text line while the body is not scrolled.
    let lead = ui.drawn("dialog-file").top() - ui.drawn("dialog-text").top();
    type_file(&mut ui, &path);
    ui.until("the file read", |ui| ui.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading"));
    ui.frame();
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.starts_with("Into a new database on pg14, ")), "{text}");
    let (name, ok) = (ui.drawn("dialog-name"), ui.drawn("dialog-ok"));
    assert!(name.height() >= 27.0 && name.bottom() <= ok.top() - 20.0, "NAME whole, above the buttons' gap: {name:?}, {ok:?}");
    // FILE's label and the gap under it span from the body's top to FILE's field unscrolled;
    // the body is scrolled by what FILE's field moved up.
    let (body, top, file) = (ui.drawn("dialog-body"), ui.drawn("dialog-text").top(), ui.drawn("dialog-file"));
    let (label, scrolled) = (lead - (body.top() - top), lead - (file.top() - top));
    assert!(
        scrolled.abs() < 0.5 || ((scrolled - label).abs() < 0.5 && file.height() >= 27.0),
        "the body starts at FILE's label or at FILE's field whole, not {scrolled:.1} px down ({label:.1} px to the field): {body:?}, {file:?}"
    );
}

/// `id`'s whole line shows above the dialog's buttons and their gap (tags are clipped to what
/// shows, so a line cut by the body's edge is shorter than it is).
fn above_the_buttons(ui: &mut Ui, id: &str, line: f32) {
    let (r, ok) = (rect(ui, id), rect(ui, "dialog-ok"));
    assert!(r.height() >= line - 1.0, "`{id}` whole, not {:.1} px of it: {r:?}", r.height());
    assert!(r.bottom() <= ok.top() - 20.0, "`{id}` above the buttons' gap: {r:?}, {ok:?}");
}

/// Import Database… at 640 × 420: a refused file says why above the buttons. A real archive's
/// body is taller than its view: Tab goes through its controls, Keep owners and grants among
/// them, each whole in view above the buttons when reached, to the body after its last control,
/// and Home goes back to FILE.
#[test]
fn what_import_database_must_say_is_in_view_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(640.0, 420.0));
    let other = ui.home.home.join("other.sql");
    std::fs::write(
        &other,
        "-- MySQL dump 10.13  Distrib 8.0.46, for Linux (x86_64)\nCREATE TABLE t (a int);\n-- Dump completed on 2026-12-05 20:00:00\n",
    )
    .unwrap();
    import_file(&mut ui, &other);
    above_the_buttons(&mut ui, "dialog-file-error", 16.0);
    ui.key("Escape");
    ui.frame();
    let path = exported(&mut ui, "shop.dump");
    import_file(&mut ui, &path);
    ui.focus("dialog-file");
    let mut trail = Vec::new();
    while trail.last().map(String::as_str) != Some("dialog-body") && trail.len() < 40 {
        let id = press(&mut ui, "Tab");
        if !matches!(id.as_str(), "dialog-body" | "dialog-ok" | "dialog-cancel" | "") {
            above_the_buttons(&mut ui, &id, 14.0);
        }
        trail.push(id);
    }
    assert_eq!(trail.last().map(String::as_str), Some("dialog-body"), "Tab reaches the body: {trail:?}");
    assert!(trail.iter().any(|t| t == "dialog-keep-owners"), "Keep owners and grants before the body: {trail:?}");
    press(&mut ui, "Home");
    above_the_buttons(&mut ui, "dialog-file", 16.0);
    // IMPORT is reached by Tab, on and in the window.
    let mut trail = Vec::new();
    while trail.last().map(String::as_str) != Some("dialog-ok") && trail.len() < 40 {
        trail.push(press(&mut ui, "Tab"));
    }
    let ok = rect(&mut ui, "dialog-ok");
    assert!(trail.last().is_some_and(|t| t == "dialog-ok") && enabled(&mut ui, "dialog-ok"), "IMPORT reached by Tab: {trail:?}");
    assert!(ok.top() >= 0.0 && ok.bottom() <= 420.0 && ok.height() >= 27.0, "IMPORT whole in the window: {ok:?}");
}

/// Import Database… at 640 × 420: the facts of a real archive scroll the body to NAME in the
/// frame after the one that shows them, and from then on FILE and NAME stay where they are: a
/// rect read in one frame still finds its widget in the next. Each `ui.inspect` runs one frame
/// and answers with the frame before it, so every frame from the facts' on is seen.
#[test]
fn import_database_brings_name_into_view_at_once_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(640.0, 420.0));
    let path = exported(&mut ui, "shop.dump");
    menu(&mut ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    type_file(&mut ui, &path);
    let start = std::time::Instant::now();
    let mut frames = Vec::new();
    while frames.len() < 4 {
        assert!(start.elapsed() < WAIT, "the facts of {} within {WAIT:?}", path.display());
        let i = ui.inspect();
        if !frames.is_empty() || tag_in(&i, "dialog-file-facts").is_some_and(|t| t["value"] != "reading") {
            frames.push(i);
        }
    }
    let numbers: Vec<u64> = frames.iter().map(|i| i["frame"].as_u64().unwrap()).collect();
    assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1), "one frame a read: {numbers:?}");
    let at = |id: &str| -> Vec<[f64; 4]> {
        frames
            .iter()
            .map(|i| {
                let tag = tag_in(i, id).unwrap_or_else(|| panic!("`{id}` drawn"));
                [0, 1, 2, 3].map(|k| tag["rect"][k].as_f64().unwrap())
            })
            .collect()
    };
    let same = |a: &[f64; 4], b: &[f64; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.5);
    let (file, name) = (at("dialog-file"), at("dialog-name"));
    assert!(file[1][1] < file[0][1] - 0.5, "the frame after the facts shows the body scrolled to NAME, FILE moved up: {file:?}");
    for (id, rects) in [("dialog-file", &file), ("dialog-name", &name)] {
        assert!(rects[1..].windows(2).all(|w| same(&w[0], &w[1])), "`{id}` at rest from the frame after the facts: {rects:?}");
    }
    above_the_buttons(&mut ui, "dialog-name", 28.0);
}

/// The widget that has the keyboard, by its automation id (empty when none has it).
fn focused_id(ui: &mut Ui) -> String {
    let all = ui.inspect()["automation"].as_array().cloned().unwrap_or_default();
    all.iter().find(|t| t["focused"] == true).and_then(|t| t["id"].as_str().map(str::to_owned)).unwrap_or_default()
}

/// Presses `key` and returns the id of the widget that has the keyboard then.
fn press(ui: &mut Ui, key: &str) -> String {
    ui.key(key);
    ui.frame();
    ui.frame();
    focused_id(ui)
}

/// Import Database… by keys alone, at 1280 × 800, where the body of a real archive needs no
/// scrolling: the keyboard starts on FILE, a typed path is read, Tab goes in reading order
/// (CHOOSE, NAME, the table list, the check box, CANCEL, then the main button), a name is typed,
/// Space ticks the check box, and Enter on IMPORT runs it.
#[test]
fn import_database_is_driven_by_keys_alone() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let (_own, _, mut ui) = on_own_database(db, egui::vec2(1280.0, 800.0));
    let path = exported(&mut ui, "shop.dump");
    menu(&mut ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    assert_eq!(focused_id(&mut ui), "dialog-file");
    ui.text(&path.display().to_string());
    ui.until("the file read", |ui| ui.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading"));
    assert!(ui.tag("dialog-body").is_none(), "the whole body in view");
    let trail: Vec<String> = (0..2).map(|_| press(&mut ui, "Tab")).collect();
    assert_eq!(trail, ["dialog-choose", "dialog-name"], "reading order");
    ui.ctrl("A");
    ui.text(&name);
    ui.frame();
    let mut trail = Vec::new();
    while trail.last().map(String::as_str) != Some("dialog-keep-owners") && trail.len() < 40 {
        trail.push(press(&mut ui, "Tab"));
    }
    assert!(trail.first().is_some_and(|t| t.starts_with("dialog-tables-")), "the table list after NAME: {trail:?}");
    press(&mut ui, "Space");
    assert_eq!(ui.value("dialog-keep-owners"), json!(true), "Space ticked Keep owners and grants");
    let trail: Vec<String> = (0..2).map(|_| press(&mut ui, "Tab")).collect();
    assert_eq!(trail, ["dialog-cancel", "dialog-ok"], "reading order");
    ui.key("Enter");
    ui.frame();
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "Enter on IMPORT ran it");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the notice", ended);
    assert_eq!(ui.value("notice"), json!(format!("Imported into the new database {name}.")));
}

/// Export Database… by keys alone: Tab reaches EXPORT after CANCEL, and Enter on it runs.
#[test]
fn export_database_is_driven_by_keys_alone() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    database_dialog(&mut ui);
    let path = ui.home.home.join("shop.dump");
    type_file(&mut ui, &path);
    ui.focus("dialog-file");
    let mut trail = Vec::new();
    while trail.last().map(String::as_str) != Some("dialog-ok") && trail.len() < 40 {
        trail.push(press(&mut ui, "Tab"));
    }
    assert_eq!(trail.last().map(String::as_str), Some("dialog-ok"), "EXPORT reached by Tab: {trail:?}");
    assert_eq!(trail.iter().rev().nth(1).map(String::as_str), Some("dialog-cancel"), "CANCEL, then EXPORT: {trail:?}");
    ui.key("Enter");
    ui.frame();
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "Enter on EXPORT ran it");
    ui.call("engine.execute", json!({ "command": "export.cancel", "params": {} }));
}

/// `ui.inspect` names the widget that has the keyboard (`focused: true`), so a client can follow
/// the Tab order.
#[test]
fn inspect_names_the_focused_widget() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    export_dialog(&mut ui);
    ui.frame();
    let focused: Vec<String> = ui.inspect()["automation"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["focused"] == true)
        .filter_map(|t| t["id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(focused, ["dialog-format-csv"], "one widget, the one with the keyboard");
}

// ---- Import a database, unarmed ------------------------------------------------------------

/// The head and the last lines pg_dump writes in a plain file.
const PG_HEAD: &str = "--\n-- PostgreSQL database dump\n--\n\n-- Dumped from database version 14.0\n-- Dumped by pg_dump version 14.0\n\n";
const PG_END: &str = "\n--\n-- PostgreSQL database dump complete\n--\n\n";

/// File ▸ Import Database… with FILE set to `path`, and frames until the dialog has read it, for
/// real.
fn import_file(ui: &mut Ui, path: &std::path::Path) {
    menu(ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    type_file(ui, path);
    ui.until("the file read", |ui| ui.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading") || ui.tag("dialog-file-error").is_some());
}

/// `sql` run in a new query tab on the open connection, and frames until its result shows.
fn query_on(ui: &mut Ui, sql: &str) {
    ui.execute("tab.newQuery", json!({ "text": sql }));
    ui.execute("query.run", json!({}));
    ui.until("the result", |ui| {
        ui.document()["query"]["running"].is_null() && ui.document()["query"]["results"].as_array().is_some_and(|r| !r.is_empty())
    });
    ui.frame();
}

/// The first `rows` × `columns` cells of the result the query tab shows, as the grid draws them.
fn cells(ui: &mut Ui, rows: usize, columns: usize) -> Vec<Vec<String>> {
    (0..rows)
        .map(|r| (0..columns).map(|c| ui.value(&format!("grid-cell-{r}-{c}"))["text"].as_str().unwrap_or_default().to_owned()).collect())
        .collect()
}

/// A new database `name` does not exist on pg14.
fn no_database(db: &dbee_testkit::TestDb, name: &str) -> bool {
    dbee_testkit::psql(pg14_server(db), &format!("SELECT count(*) FROM pg_database WHERE datname = '{name}'")).unwrap().trim() == "0"
}

/// Unarmed, a plain pg_dump file into a new PostgreSQL database through Import Database…: the
/// file read and its facts said, the trust line naming psql, the line on its owners and grants,
/// NAME the engine's `suggestedName` (a plain file names no database, so the file's name),
/// IMPORT, the notice, OPEN (`connection.openDatabase`), and there the table holds the file's
/// rows, a NULL and a letter past ASCII among them.
#[test]
fn a_dump_imports_into_a_new_postgres_database_and_opens_there() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let mut ui = on_orders(db);
    let path = ui.home.home.join(format!("{name}.sql"));
    let copy = "COPY public.parts (id, label) FROM stdin;\n1\tbolt\n2\tnut é\n3\t\\N\n\\.\n";
    std::fs::write(&path, format!("{PG_HEAD}CREATE TABLE public.parts (id integer, label text);\n{copy}{PG_END}")).unwrap();
    import_file(&mut ui, &path);
    assert_eq!(ui.value("dialog-file-facts"), json!("Plain SQL from PostgreSQL 14.0."));
    assert_eq!(ui.value("dialog-trust"), json!(RUNS_PSQL));
    assert_eq!(ui.value("dialog-owners"), json!("Owners and grants are applied as written: the roles must exist on this server."));
    ui.until("NAME", |ui| ui.tag("dialog-name").is_some());
    assert_eq!(ui.value("dialog-name"), json!(name), "NAME: the engine's suggested name, the file's");
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    let imported = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Imported")));
    ui.until("the import's notice", imported);
    assert_eq!(ui.value("notice"), json!(format!("Imported into the new database {name}.")));
    assert_eq!(ui.value("notice-action"), json!("Open"));
    ui.click("notice-action");
    ui.until("the new database open", |ui| ui.tag("tree-table-public.parts").is_some());
    query_on(&mut ui, "select id, label from public.parts order by id");
    assert_eq!(cells(&mut ui, 3, 2), [["1", "bolt"], ["2", "nut é"], ["3", "NULL"]], "the file's rows, there");
}

/// Unarmed, dbee's own SQL export of a table (its rows, no CREATE) offered as a new database:
/// it does not fit, and FILE says why and where it loads in the engine's words; IMPORT is off and
/// no database is made.
#[test]
fn a_file_of_rows_only_is_refused_as_a_new_database_in_its_words() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let mut ui = on_orders(db);
    let path = ui.home.home.join(format!("{name}.sql"));
    ui.execute("table.export", json!({ "schema": "shop", "table": "orders", "format": "sql", "path": path }));
    import_file(&mut ui, &path);
    assert_eq!(
        ui.values(["dialog-file-error", "dialog-file-what-to-do"]),
        [
            json!("This file holds rows dbee exported: it makes no tables, so it loads only into a database that already has its tables."),
            json!("Run it in a query tab of the database that has these tables.")
        ]
    );
    assert!(!enabled(&mut ui, "dialog-ok"), "IMPORT off");
    assert!(no_database(db, &name), "no database made");
}

/// Unarmed, SQLite: the `sqlite3` shell's dump of a small database of the test's own, imported by
/// Import Database… into a new file; OPEN opens that file (`connection.openDatabase`), and it
/// holds the same rows, its view reading them as before.
#[test]
fn a_sqlite_dump_imports_into_a_new_file_and_opens_it() {
    let _db = dbee_testkit::require_testdb!();
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let sql = "select count(*), min(email), max(email), sum(id), (select count(*) || '/' || sum(total) from big_orders) from customers";
    query_on(&mut ui, sql);
    let seed = cells(&mut ui, 1, 5);
    assert_eq!(seed[0][0], "300", "the small database's rows: {seed:?}");
    let dump = ui.home.home.join("seed.sql");
    let out = std::process::Command::new(&sqlite3).arg(&file).arg(".dump").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    std::fs::write(&dump, out.stdout).unwrap();
    import_file(&mut ui, &dump);
    assert_eq!(ui.value("dialog-file-facts"), json!("Plain SQL for SQLite."));
    ui.until("NEW FILE", |ui| ui.tag("dialog-target-file").is_some());
    let target = ui.home.home.join("files").join("copy.sqlite");
    ui.focus("dialog-target-file");
    ui.ctrl("A");
    ui.text(&target.display().to_string());
    ui.frame();
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    let imported = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Imported")));
    ui.until("the import's notice", imported);
    let said = ui.value("notice");
    assert!(said.as_str().is_some_and(|s| s.contains("copy.sqlite")), "{said}");
    assert_eq!(ui.value("notice-action"), json!("Open"), "OPEN opens the new file");
    ui.click("notice-action");
    // The query tab's text is lost by the open: the close's one question, answered.
    ui.until("OPEN's question", |ui| ui.tag("dialog-ok").is_some());
    let asked = ui.value("dialog-text");
    assert!(asked.as_str().is_some_and(|t| t.contains("query tab")), "{asked}");
    ui.click_when_on("dialog-ok");
    ui.until("the new file open", |ui| ui.document()["connection"].to_string().contains("copy.sqlite"));
    query_on(&mut ui, sql);
    assert_eq!(cells(&mut ui, 1, 5), seed, "the new file holds the same rows");
}

/// The query export dialog is bound to the run its result came from: when the tab runs again while
/// the dialog is open, EXPORT is refused (the engine's `staleResult`), the dialog closes, and a
/// notice that stays says so in plain words; no file is written.
#[test]
fn an_export_of_a_result_the_tab_has_run_past_is_refused_in_words() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select id from shop.orders order by id limit 3");
    let first = ui.document()["query"]["results"][0]["run"].clone();
    query_dialog(&mut ui);
    let path = ui.home.home.join("stale.csv");
    type_file(&mut ui, &path);
    ui.execute("query.run", json!({}));
    ui.until("the tab's next run", |ui| {
        ui.document()["query"]["running"].is_null() && ui.document()["query"]["results"][0]["run"].as_u64().is_some_and(|r| json!(r) != first)
    });
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("The tab has run again since: the result asked for is gone. Nothing was written."));
    assert!(dialog(&mut ui).is_null(), "the dialog of a result that is gone closes");
    assert!(transfers(&mut ui).is_empty() && !path.exists(), "nothing written");
}

/// A disconnect answered COMMIT whose commit fails: the engine ends the transaction before it
/// stops anything, so the export goes on, the connection stays, and the failure is said.
#[test]
fn a_commit_that_fails_on_disconnect_leaves_the_export_running() {
    let db = dbee_testkit::require_testdb!();
    let deferred = common::Scratch::new(db, "deferred", |n| {
        format!("CREATE TABLE scratch.{n} (id int PRIMARY KEY, parent int REFERENCES scratch.{n} (id) DEFERRABLE INITIALLY DEFERRED)")
    });
    let (mut ui, _path, _table, _held) = exporting(db);
    ui.execute("tab.newQuery", json!({ "text": format!("begin; insert into scratch.{} values (1, 99)", deferred.0) }));
    ui.execute("query.run", json!({}));
    ui.until("the transaction open", |ui| ui.document()["query"]["running"].is_null());
    ui.execute("query.setText", json!({ "text": "" }));
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("transactionEnd"), "the transaction is the question");
    ui.click("dialog-ok");
    ui.until("the failure said", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("The commit failed"))));
    assert_eq!(ui.document()["screen"], "workspace", "still connected");
    assert_eq!(transfers(&mut ui).len(), 1, "the export goes on");
    ui.execute("export.cancel", json!({}));
}

/// OPEN of a new database while a real export of the connection runs: the close's question in
/// OPEN's words, nothing stopped before the answer; answered, the export stops and leaves no
/// file, and the new database opens.
#[test]
fn an_open_with_an_export_running_asks_then_stops_it() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let table = own_table(db);
    let mut ui = on_orders(db);
    let _held = hold_own(db, &table);
    let dump = ui.home.home.join(format!("{name}.sql"));
    std::fs::write(&dump, format!("{PG_HEAD}CREATE TABLE public.parts (id integer);\n{PG_END}")).unwrap();
    import_file(&mut ui, &dump);
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.until("OPEN", |ui| ui.tag("notice-action").is_some_and(|a| a["value"] == "Open"));
    let path = start_held_export(&mut ui, &table);
    ui.click("notice-action");
    ui.until("the question", |ui| !dialog(ui).is_null());
    assert_eq!(dialog(&mut ui), json!("confirm"));
    let said = format!("Open {name}? An export to held.csv is still running. Opening {name} stops it, and no file is left.");
    assert_eq!(ui.value("dialog-text"), json!(said));
    assert!(!transfers(&mut ui).is_empty(), "nothing stopped before the answer");
    ui.click("dialog-ok");
    ui.until("the new database open", |ui| ui.tag("tree-table-public.parts").is_some());
    assert!(transfers(&mut ui).is_empty() && !path.exists(), "the export stopped and left no file");
}

/// Unarmed, a mysqldump file into a new database through Import Database… on MySQL and on MariaDB
/// (the newest): the file read and its facts said, NEW DATABASE with a typed NAME, IMPORT, the
/// notice, and there the table holds the file's rows, a NULL and a letter past ASCII among them;
/// every other database of the server is as it was.
#[test]
fn a_mysqldump_file_imports_into_a_new_mysql_or_mariadb_database() {
    let db = dbee_testkit::require_testdb!();
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let t = dbee_testkit::target(server);
        let made = dbee_testkit::unique("m4_win");
        let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{made}`")]);
        let before = dbee_testkit::mysql(server, "SHOW DATABASES").unwrap();
        let mut ui = connected_to_target(db, &t, None, egui::vec2(1400.0, 900.0));
        let path = ui.home.home.join("parts.sql");
        let body = "CREATE TABLE `parts` (`id` int NOT NULL, `label` varchar(20) DEFAULT NULL, PRIMARY KEY (`id`));\n\
                    INSERT INTO `parts` VALUES (1,'bolt'),(2,'nut é'),(3,NULL);\n";
        std::fs::write(
            &path,
            format!(
                "-- MySQL dump 10.13  Distrib 8.0.46, for Linux (x86_64)\n--\n-- Host: 127.0.0.1    Database: shop\n\
                 -- ------------------------------------------------------\n-- Server version\t8.0.46\n\n\
                 /*!40101 SET NAMES utf8mb4 */;\n{body}\n-- Dump completed on 2026-12-06 06:00:00\n"
            ),
        )
        .unwrap();
        import_file(&mut ui, &path);
        let facts = ui.value("dialog-file-facts");
        assert!(facts.as_str().is_some_and(|f| f.starts_with("Plain SQL of shop from MySQL 8.0.46")), "{name}: {facts}");
        ui.until("NAME", |ui| ui.tag("dialog-name").is_some());
        ui.focus("dialog-name");
        ui.ctrl("A");
        ui.text(&made);
        ui.frame();
        assert_eq!(ui.value("dialog-name"), json!(made), "{name}");
        ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
        ui.click("dialog-ok");
        let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
        ui.until("the import's notice", ended);
        assert_eq!(ui.value("notice"), json!(format!("Imported into the new database {made}.")), "{name}");
        query_on(&mut ui, &format!("select id, label from `{made}`.parts order by id"));
        assert_eq!(cells(&mut ui, 3, 2), [["1", "bolt"], ["2", "nut é"], ["3", "NULL"]], "{name}: the file's rows, there");
        drop(ui);
        let after = dbee_testkit::mysql(server, "SHOW DATABASES").unwrap();
        // Other tests of the binary make and drop databases of their own (`m4_…`) meanwhile.
        let kept = |d: &&str| !d.starts_with("m4_") || *d == made;
        let mut want: Vec<&str> = before.lines().filter(kept).chain([made.as_str()]).collect();
        want.sort_unstable();
        let mut got: Vec<&str> = after.lines().filter(kept).collect();
        got.sort_unstable();
        assert_eq!(got, want, "{name}: one database more, the new one");
    }
}
