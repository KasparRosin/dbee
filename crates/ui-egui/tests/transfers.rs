//! Exports and imports in the window, against the engine's fakes (`test.fakeTransfer`,
//! `.superpowers/…/fakes-howto.md`): the same tests run unchanged once the real commands land.
//! The menus open each transfer's dialog (`dialog: true`); a programmatic call never does; the
//! footer shows the running transfer from `State::transfers`; the export dialog,
//! the table bar's EXPORT and the outcome's notice.
//!
//! Safety: every window keeps its files in a throwaway home and connects only to the Docker test
//! servers (`require_testdb!`); the seed is only read, and the fake exports write into the home.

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
    ui.execute("test.fakeTransfer", json!({ "ms": 400 }));
    let job = start_export(&mut ui);
    for _ in 0..5 {
        ui.frame();
    }
    assert!(dialog(&mut ui).is_null(), "a call with full params opens nothing");
    ui.until("the export's end", |ui| !ui.harness.state().session().job_running(dbee_engine::JobId(job)));
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "nor does its end");
}

#[test]
fn a_fake_export_runs_commits_and_ends_in_the_footer() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 2000, "step": "committing", "stepMs": 2000 }));
    start_export(&mut ui);
    ui.frame();
    assert!(ui.tag("status-transfer").is_none(), "nothing in its first 300 ms");
    ui.until("EXPORTING in the footer", |ui| ui.tag("status-transfer").is_some());
    let share = ui.value("status-transfer-share");
    assert!(share.as_str().is_some_and(|s| s.ends_with('%')), "a share while it runs: {share}");
    assert!(ui.value("status-transfer").as_str().is_some_and(|s| s.starts_with("Exporting")), "the hover sentence");
    assert!(ui.tag("status-timer").is_some(), "its timer");
    let cancel = ui.tag("status-cancel").expect("CANCEL");
    assert_ne!(cancel.get("enabled"), Some(&json!(false)), "CANCEL on while it runs: {cancel}");
    ui.until("committing", |ui| ui.tag("status-transfer-step").is_some());
    assert_eq!(ui.value("status-transfer-step"), json!("committing"));
    assert_eq!(ui.tag("status-cancel").and_then(|c| c.get("enabled").cloned()), Some(json!(false)), "CANCEL off while it commits");
    // The table bar's EXPORT cell cancels nothing while it commits, and says it is off.
    ui.click("table-export");
    ui.frame();
    assert_eq!(ui.value("status-transfer-step"), json!("committing"), "a click cancels nothing");
    let cell = ui.tag("table-export").expect("the EXPORT cell");
    assert_eq!(cell.get("enabled"), Some(&json!(false)), "not a live control while it commits: {cell}");
    ui.until("the transfer's end", |ui| ui.tag("status-transfer").is_none());
    assert!(transfers(&mut ui).is_empty());
}

#[test]
fn cancel_in_the_footer_shows_stopping_then_nothing() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 1500 }));
    start_export(&mut ui);
    ui.until("CANCEL in the footer", |ui| ui.tag("status-cancel").is_some() && ui.tag("status-transfer").is_some());
    ui.click("status-cancel");
    ui.until("STOPPING", |ui| ui.tag("status-stopping").is_some());
    assert!(ui.tag("status-cancel").is_none(), "STOPPING stands in CANCEL's place");
    ui.until("the transfer gone", |ui| ui.tag("status-transfer").is_none());
    assert!(transfers(&mut ui).is_empty());
    assert!(!ui.home.home.join("orders.csv").exists(), "a cancelled export leaves no file");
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
    ui.execute("test.fakeTransfer", json!({}));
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
    ui.execute("test.fakeTransfer", json!({}));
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
    ui.execute("test.fakeTransfer", json!({ "ms": 600 }));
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
    ui.execute("test.fakeTransfer", json!({}));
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
    ui.execute("test.fakeTransfer", json!({ "ms": 600 }));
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
    ui.execute("test.fakeTransfer", json!({ "ms": 600 }));
    export_dialog(&mut ui);
    let path = ui.home.home.join("orders.csv");
    type_file(&mut ui, &path);
    ui.key("Enter");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "Enter presses EXPORT, which closes the dialog");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Exported 48,210 rows to orders.csv."));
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
    ui.execute("test.fakeTransfer", json!({ "ms": 600 }));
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
    ui.execute("test.fakeTransfer", json!({ "ms": 600 }));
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
    ui.execute("test.fakeTransfer", json!({ "ms": 400 }));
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

#[test]
fn the_export_cell_runs_and_cancels_without_a_notice() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 1500 }));
    export_dialog(&mut ui);
    let path = ui.home.home.join("cancelled.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the cell running", |ui| ui.value("table-export")["state"] == "running");
    let share = ui.value("table-export")["share"].clone();
    assert!(share.as_f64().is_some_and(|s| (0.0..=1.0).contains(&s)), "its share: {share}");
    ui.click("table-export");
    ui.until("the cell off while it stops", |ui| ui.value("table-export")["state"] == "off");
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
    ui.execute("test.fakeTransfer", json!({}));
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
    let mut ui = on_orders(db);
    let orders = ui.document()["active"].clone();
    ui.execute("test.fakeTransfer", json!({ "ms": 60000 }));
    export_dialog(&mut ui);
    let path = ui.home.home.join("shown.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.execute("tab.newQuery", json!({ "text": "select 1" }));
    ui.frame();
    assert_ne!(ui.document()["active"], orders, "another tab in front");
    ui.until("EXPORTING in the footer", |ui| ui.tag("status-transfer").is_some());
    ui.click("status-transfer");
    ui.frame();
    ui.frame();
    assert_eq!(ui.document()["active"], orders, "the export's table tab comes forward");
    ui.execute("export.cancel", json!({}));
}

#[test]
fn a_failed_export_says_so_until_closed() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 400, "fail": { "code": "file" } }));
    export_dialog(&mut ui);
    let path = ui.home.home.join("failed.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let said = ui.value("notice");
    assert!(said.as_str().is_some_and(|s| s.starts_with("The export failed: the file ") && s.ends_with(" No file was written.")), "{said}");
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
    ui.execute("test.fakeTransfer", json!({}));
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
    ui.execute("test.fakeTransfer", json!({}));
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

/// Unarmed: the real `schema.exportTables` writes the ticked tables into a new folder, which the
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

/// The folder FOLDER names is the engine's to make: a cancelled export leaves none behind, and the
/// name FOLDER opens on is the engine's `suggested`.
#[test]
fn a_cancelled_export_of_several_tables_leaves_no_folder() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 300, "dialogs": { "exportTables": { "suggested": "shop-from-the-engine" } } }));
    tables_dialog(&mut ui);
    let folder = ui.value("dialog-folder");
    assert!(folder.as_str().is_some_and(|f| f.ends_with("/shop-from-the-engine")), "the engine's name: {folder}");
    let folder = ui.home.home.join("never-made");
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    ui.until("CANCEL in the footer", |ui| ui.tag("status-cancel").is_some() && ui.tag("status-transfer").is_some());
    ui.click("status-cancel");
    ui.until("the transfer gone", |ui| ui.document()["transfers"] == json!([]));
    assert!(!folder.exists(), "no folder made by the window");
}

#[test]
fn files_already_in_the_folder_are_replaced_after_one_note() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 400 }));
    let folder = ui.home.home.join("again");
    std::fs::create_dir(&folder).unwrap();
    tables_dialog(&mut ui);
    let first = drawn_tables(&mut ui).first().cloned().unwrap_or_default();
    std::fs::write(folder.join(format!("shop.{first}.csv")), "old").unwrap();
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
    assert_ne!(std::fs::read_to_string(folder.join(format!("shop.{first}.csv"))).unwrap(), "old", "replaced");
}

#[test]
fn closing_while_several_tables_export_says_no_files_are_left() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 300 }));
    tables_dialog(&mut ui);
    let folder = ui.home.home.join("several");
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    ui.until("the export running", |ui| !transfers(ui).is_empty());
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("confirm"));
    let text = ui.value("dialog-text");
    let stays = " Disconnecting stops it: the files already written stay, and the one being written is removed.";
    assert!(text.as_str().is_some_and(|t| t.ends_with(stays)), "files, for several tables: {text}");
    ui.click("dialog-cancel");
}

#[test]
fn the_schema_row_spins_and_cancels_its_export() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 300 }));
    tables_dialog(&mut ui);
    let folder = ui.home.home.join("running");
    type_folder(&mut ui, &folder);
    ui.click("dialog-ok");
    ui.until("the schema row running", |ui| ui.tag("tree-schema-shop").is_some_and(|t| t["value"]["running"] == json!(true)));
    ui.until("12 OF 48 in the footer", |ui| ui.tag("status-transfer-share").is_some_and(|t| t["value"].as_str().is_some_and(|s| s.contains(" of "))));
    assert!(ui.tag("status-transfer-object").is_some(), "the table being written");
    ui.right_click("tree-schema-shop");
    ui.frame();
    ui.frame();
    assert_eq!(ui.value("tree-menu-cancel-transfer")["label"], json!("Cancel export"));
    assert!(ui.tag("tree-menu-export-tables").is_none(), "in Export tables…' place");
    ui.click("tree-menu-cancel-transfer");
    ui.until("the transfer gone", |ui| ui.document()["transfers"] == json!([]));
    ui.frame();
    assert!(ui.value("tree-schema-shop").get("running").is_none(), "the row is still again");
    assert!(ui.tag("notice").is_none(), "a cancel says nothing");
}

/// At 640 × 420 FOLDER comes first, in view without scrolling; TABLES shows All and three names
/// and the dialog's body scrolls under the text line to it.
#[test]
fn several_tables_fit_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.execute("test.fakeTransfer", json!({}));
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

/// Unarmed (no `test.fakeTransfer`): the real `table.export` writes a real table of the test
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

/// Unarmed: a tab's filters and sort are what its export writes (the dialog says "matching the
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

/// `shop.orders` exporting into `orders.csv` for a minute; a cancel takes `stop_ms`.
fn exporting(db: &dbee_testkit::TestDb, stop_ms: u64) -> (Ui, std::path::PathBuf) {
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": stop_ms }));
    start_export(&mut ui);
    ui.until("the export running", |ui| !transfers(ui).is_empty());
    let path = ui.home.home.join("orders.csv");
    (ui, path)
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

#[test]
fn closing_the_connection_asks_and_stop_export_stops_it() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, path) = exporting(db, 300);
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("confirm"));
    assert_eq!(ui.value("dialog-text"), json!("An export to orders.csv is still running. Disconnecting stops it, and no file is left."));
    assert_eq!(ui.value("dialog-ok"), json!("Disconnect anyway"));
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Disconnect anyway?"), "its title");
    assert!(!transfers(&mut ui).is_empty(), "nothing stopped before the answer");
    ui.click("dialog-ok");
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
    assert!(transfers(&mut ui).is_empty(), "the export stopped");
    assert!(!path.exists(), "and left no file");
}

/// A loss that comes after the question was asked joins the question before it is answered: the
/// text typed meanwhile is named beside the export, and CANCEL then keeps both.
#[test]
fn a_loss_that_comes_under_the_question_joins_it() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 300);
    menu(&mut ui, "File", "connection.close");
    assert_eq!(ui.value("dialog-text"), json!("An export to orders.csv is still running. Disconnecting stops it, and no file is left."));
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- not saved" }));
    ui.frame();
    assert_eq!(
        ui.value("dialog-text"),
        json!("An export to orders.csv is still running. Disconnecting stops it, and no file is left. The text of 1 query tab will be lost.")
    );
    ui.click("dialog-cancel");
    ui.frame();
    assert!(!transfers(&mut ui).is_empty(), "the export still runs");
    assert_eq!(ui.document()["screen"], "workspace");
    ui.execute("export.cancel", json!({}));
}

/// The tester's stale question: an export that ends while the question is up leaves it, and the
/// question says so; once nothing is lost it says that, and its button closes.
#[test]
fn an_export_that_ends_under_the_question_leaves_it() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 300);
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- not saved" }));
    ui.frame();
    menu(&mut ui, "File", "connection.close");
    assert_eq!(
        ui.value("dialog-text"),
        json!("An export to orders.csv is still running. Disconnecting stops it, and no file is left. The text of 1 query tab will be lost.")
    );
    ui.execute("export.cancel", json!({}));
    ui.until("the export ended", |ui| transfers(ui).is_empty());
    ui.frame();
    assert_eq!(ui.value("dialog-text"), json!("The text of 1 query tab will be lost."), "the export left the question");
    ui.execute("query.setText", json!({ "text": "" }));
    ui.frame();
    assert_eq!(ui.value("dialog-text"), json!("Nothing is lost now."));
    assert_eq!(ui.value("dialog-ok"), json!("Disconnect"), "nothing left to lose: DISCONNECT, not DISCONNECT ANYWAY");
    ui.click_when_on("dialog-ok");
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
}

/// A close question asked again in place takes no answer at once: a press that comes in the frame
/// it changed, or just after, was meant for the question as it was. Its answers show off, then
/// come on, and only then does a press answer it.
#[test]
fn a_close_question_that_changed_takes_no_press_at_once() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- not saved" }));
    ui.frame();
    menu(&mut ui, "File", "connection.close");
    assert_eq!(ui.value("dialog-text"), json!("The text of 1 query tab will be lost."));
    ui.execute("query.setText", json!({ "text": "" }));
    ui.click("dialog-ok");
    for _ in 0..3 {
        ui.frame();
    }
    assert_eq!(ui.document()["screen"], "workspace", "the press met the changed question and did nothing");
    assert_eq!(ui.value("dialog-text"), json!("Nothing is lost now."));
    assert_eq!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "DISCONNECT off while held");
    ui.click_when_on("dialog-ok");
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
}

/// The question counts what is lost now, not kinds of loss: a second tab of text typed while it is
/// up is counted before the answer.
#[test]
fn a_loss_of_the_same_kind_under_the_question_is_counted() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- one" }));
    ui.frame();
    menu(&mut ui, "File", "connection.close");
    assert_eq!(ui.value("dialog-text"), json!("The text of 1 query tab will be lost."));
    ui.execute("tab.newQuery", json!({ "text": "select 2 -- two" }));
    ui.frame();
    assert_eq!(ui.value("dialog-text"), json!("The text of 2 query tabs will be lost."));
    ui.click_when_on("dialog-ok");
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
}

/// An export and unsaved query text: one question names both; CANCEL leaves the export running
/// and the connection open.
#[test]
fn a_disconnect_with_an_export_and_text_cancelled_keeps_the_export() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 300);
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- not saved" }));
    ui.frame();
    menu(&mut ui, "File", "connection.close");
    assert_eq!(
        ui.value("dialog-text"),
        json!("An export to orders.csv is still running. Disconnecting stops it, and no file is left. The text of 1 query tab will be lost.")
    );
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Disconnect anyway?"), "its title");
    ui.click("dialog-cancel");
    for _ in 0..3 {
        ui.frame();
    }
    assert!(!transfers(&mut ui).is_empty(), "the export still runs");
    assert_eq!(ui.document()["screen"], "workspace");
    ui.execute("export.cancel", json!({}));
}

/// A quit while a query result exports, with the query's text unsaved: one question, and after
/// QUIT ANYWAY the window closes by itself once the export has stopped.
#[test]
fn a_quit_during_a_query_export_with_unsaved_text_asks_once_and_closes() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select id from shop.orders order by id limit 3");
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 300 }));
    query_dialog(&mut ui);
    let path = ui.home.home.join("result.csv");
    type_file(&mut ui, &path);
    ui.key("Enter");
    ui.until("the export running", |ui| !transfers(ui).is_empty());
    close_request(&mut ui);
    let text = ui.value("dialog-text");
    assert!(
        text.as_str()
            .is_some_and(|t| t.starts_with("An export to result.csv is still running. Quitting stops it")
                && t.contains("The text of 1 query tab will be lost.")),
        "one question names both: {text}"
    );
    ui.click("dialog-ok");
    ui.until("the window to close", |ui| {
        let d = ui.inspect()["dialog"].clone();
        assert!(d.is_null() || d == "confirm", "no second question: {d}");
        closed(ui)
    });
    assert!(!path.exists());
}

/// An export and an open transaction: one question, the transaction's, that names the export too;
/// nothing is stopped before it is answered; ROLLBACK stops the export, then closes.
#[test]
fn after_stop_an_open_transaction_is_still_asked_about() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, path) = exporting(db, 300);
    ui.execute("tab.newQuery", json!({ "text": "begin" }));
    ui.execute("query.run", json!({}));
    ui.until("the transaction open", |ui| ui.document()["query"]["running"].is_null());
    ui.execute("query.setText", json!({ "text": "" }));
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("transactionEnd"), "the transaction is the question");
    let text = ui.value("dialog-text");
    assert!(
        text.as_str().is_some_and(|t| t.contains(" has a transaction that isn't committed yet. An export to orders.csv is still running.")),
        "one question names both: {text}"
    );
    assert!(!transfers(&mut ui).is_empty(), "nothing stopped before the answer");
    ui.click("dialog-rollback");
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
    assert!(transfers(&mut ui).is_empty() && !path.exists(), "the export stopped and left no file");
}

/// An export that is still stopping after the wait: the disconnect the user answered does not
/// happen (it is never forced), and a notice says so.
#[test]
fn a_disconnect_whose_export_outlives_the_wait_stays_connected_and_says_so() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 30_000);
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- not saved" }));
    ui.frame();
    let name = ui.value("status-connection");
    let name = name.as_str().unwrap_or_default().to_owned();
    menu(&mut ui, "File", "connection.close");
    assert_eq!(ui.value("dialog-ok"), json!("Disconnect anyway"));
    ui.click("dialog-ok");
    // While the window waits for the export to stop: no question, still connected, and the
    // footer says STOPPING where CANCEL was.
    ui.until("STOPPING", |ui| ui.tag("status-stopping").is_some());
    assert!(ui.inspect()["dialog"].is_null(), "nothing asked while it waits");
    assert_eq!(ui.document()["screen"], "workspace", "still connected while it waits");
    assert!(ui.tag("status-cancel").is_none(), "STOPPING stands in CANCEL's place");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let said = ui.value("notice");
    let want = format!("An export to orders.csv is still stopping, so dbee stayed connected to {name}: disconnect again once it has stopped.");
    assert!(!name.is_empty() && said == json!(want), "the engine's words, the connection named: {said}");
    assert_eq!(ui.document()["screen"], "workspace", "still connected");
    assert!(ui.inspect()["dialog"].is_null(), "nothing asked meanwhile");
}

#[test]
fn cancel_keeps_the_export_and_the_connection() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 300);
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("confirm"));
    ui.click("dialog-cancel");
    for _ in 0..5 {
        ui.frame();
    }
    assert!(dialog(&mut ui).is_null());
    assert_eq!(ui.document()["screen"], "workspace", "still connected");
    assert_eq!(transfers(&mut ui).len(), 1, "the export goes on");
    ui.execute("export.cancel", json!({}));
}

/// A quit with only an export running asks (it closed without asking before), and after QUIT
/// ANYWAY the prompt stays with its buttons off while the export stops, then the window closes.
#[test]
fn quitting_with_only_an_export_asks_then_waits_for_it() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, path) = exporting(db, 1500);
    close_request(&mut ui);
    assert!(ui.sent.contains(&egui::ViewportCommand::CancelClose), "the window stays to ask");
    assert_eq!(dialog(&mut ui), json!("confirm"));
    assert_eq!(ui.value("dialog-text"), json!("An export to orders.csv is still running. Quitting stops it, and no file is left."));
    assert_eq!(ui.value("dialog-ok"), json!("Quit anyway"));
    ui.click("dialog-ok");
    ui.frame();
    assert_eq!(ui.value("dialog-waiting"), json!("Stopping the export to orders.csv…"));
    assert_eq!(ui.tag("dialog-ok").and_then(|t| t.get("enabled").cloned()), Some(json!(false)), "its buttons off");
    assert!(!closed(&ui), "not before the export has stopped");
    ui.until("the window to close", |ui| closed(ui));
    assert!(transfers(&mut ui).is_empty(), "the export had ended when the window closed");
    assert!(!path.exists());
}

/// A quit with a query running and an export, and nothing else to lose: the one question names
/// both, and CANCEL stops neither.
#[test]
fn a_quit_with_a_query_running_names_the_export_too() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 300);
    ui.execute("tab.newQuery", json!({ "text": "select pg_sleep(30)" }));
    ui.ok("engine.execute", json!({ "command": "query.run", "params": {}, "wait": false }));
    ui.until("the query running", |ui| !ui.document()["query"]["running"].is_null());
    ui.execute("query.setText", json!({ "text": "" }));
    ui.frame();
    close_request(&mut ui);
    let text = ui.value("dialog-text");
    assert!(
        text.as_str().is_some_and(|t| t.starts_with("An export to orders.csv is still running. Quitting stops it, and no file is left. ")
            && t.ends_with(" is still running. Quitting stops it.")),
        "the query and the export: {text}"
    );
    ui.click("dialog-cancel");
    for _ in 0..3 {
        ui.frame();
    }
    assert!(!transfers(&mut ui).is_empty(), "the export still runs");
    assert!(!ui.document()["query"]["running"].is_null(), "the query still runs");
    ui.execute("query.cancel", json!({}));
    ui.execute("export.cancel", json!({}));
}

/// A query running inside the open transaction is named once in the quit question: by the
/// transaction's sentence, not again as a query that quitting stops.
#[test]
fn a_query_running_in_the_transaction_is_named_once_when_quitting() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 300);
    ui.execute("tab.newQuery", json!({ "text": "begin" }));
    ui.execute("query.run", json!({}));
    ui.execute("query.setText", json!({ "text": "select pg_sleep(30)" }));
    ui.ok("engine.execute", json!({ "command": "query.run", "params": {}, "wait": false }));
    ui.until("the query running", |ui| !ui.document()["query"]["running"].is_null());
    ui.execute("query.setText", json!({ "text": "" }));
    ui.frame();
    close_request(&mut ui);
    let text = ui.value("dialog-text");
    let said = text.as_str().unwrap_or_default();
    assert_eq!(said.matches(" is still running").count(), 2, "the export and the transaction's query, each once: {said}");
    ui.click("dialog-cancel");
    ui.frame();
    ui.execute("query.cancel", json!({}));
    ui.execute("export.cancel", json!({}));
}

#[test]
fn a_quit_closes_after_ten_seconds_if_the_export_never_ends() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 120_000);
    close_request(&mut ui);
    ui.click("dialog-ok");
    ui.frame();
    let asked = std::time::Instant::now();
    assert!(ui.tag("dialog-waiting").is_some());
    ui.until("the window to close", |ui| closed(ui));
    let waited = asked.elapsed().as_secs_f64();
    assert!((9.0..30.0).contains(&waited), "about 10 s: {waited:.1}");
}

// ---- Export a database (Postgres) --------------------------------

/// File ▸ Export Database… on pg14, and frames until its tool line has been looked for.
fn database_dialog(ui: &mut Ui) {
    menu(ui, "File", "database.export");
    ui.until("the database export's dialog", |ui| ui.tag("dialog-file").is_some());
    ui.until("the tool looked for", |ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] != "asking"));
}

/// An interrupted replace the connection lists is told once, in a notice that stays, with UNDO;
/// UNDO runs the undo and closes it, and it is not told again while the undo runs.
#[test]
fn an_interrupted_replace_offers_undo() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "leftover": "app_db" }));
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("An import into app_db was interrupted while it swapped tables."));
    assert_eq!(ui.value("notice-action"), json!("Undo"));
    ui.frames_while(|_| true, 10.0, |_, _| {});
    assert_eq!(ui.value("notice"), json!("An import into app_db was interrupted while it swapped tables."), "it stays");
    assert!(ui.tag("notice-2").is_none(), "told once");
    ui.click("notice-action");
    ui.frames_while(|_| true, 3.0, |ui, _| assert!(ui.tag("notice-action").is_none(), "not told again while it undoes"));
}

/// UNDO done: a notice says the database is back as it was, and the UNDO notice does not come
/// back (the replace is no longer listed).
#[test]
fn a_finished_undo_says_the_database_is_back() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "leftover": "app_db", "ms": 300 }));
    ui.until("the UNDO notice", |ui| ui.tag("notice-action").is_some_and(|t| t["value"] == "Undo"));
    ui.click("notice-action");
    let back = |ui: &mut Ui| ui.tag("notice").is_some_and(|t| t["value"] == "app_db is back as it was before the import.");
    ui.until("the undo's notice", back);
    ui.frames_while(|_| true, 2.0, |ui, _| assert!(ui.tag("notice-action").is_none_or(|t| t["value"] != "Undo"), "not told again"));
}

/// UNDO that fails says why, and the UNDO notice follows at once: the replace is still listed,
/// so it can be undone again.
#[test]
fn a_failed_undo_says_why_and_offers_undo_again() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "leftover": "app_db", "ms": 300, "fail": { "code": "server", "afterMs": 100 } }));
    ui.until("the UNDO notice", |ui| ui.tag("notice-action").is_some_and(|t| t["value"] == "Undo"));
    ui.click("notice-action");
    ui.until("the failure", |ui| {
        ui.inspect()["automation"]
            .as_array()
            .is_some_and(|a| a.iter().any(|w| w["value"].as_str().is_some_and(|v| v.starts_with("Putting app_db back as it was failed"))))
    });
    ui.until("UNDO again", |ui| ui.inspect()["automation"].as_array().is_some_and(|a| a.iter().any(|w| w["value"] == "Undo")));
}

/// Unarmed, mysql80 saved without a database: Import Database… names no database the connection
/// has not opened: its line says a database on the connection, never the connection's name as
/// the database's.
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
    assert!(said.starts_with(&format!("Into a database on {},", t.name())), "{said}");
}

/// Unarmed, the real `mysqldump` on mysql80 through Export Database… of a small database of the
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

/// Unarmed, mysql80 saved without a database: Export Database… shows DATABASE with nothing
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

/// Unarmed, dbee's own SQLite dump through Export Database… of a small database of the test's
/// own: the file builds its tables, index and view with every row in the sqlite3 shell's form, and
/// ends with its COMMIT and the line of a complete dump.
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
    let path = ui.home.home.join("seed-real.sql");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let said = ui.value("notice");
    assert!(said.as_str().is_some_and(|s| s.starts_with("Exported ") && s.ends_with(" to seed-real.sql.")), "{said}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("CREATE TABLE customers") && text.contains("CREATE INDEX orders_customer") && text.contains("CREATE VIEW big_orders"),
        "the tables, the index, the view"
    );
    assert!(text.contains("'Customer 1'") && text.contains("'Customer 300'") && text.contains("zoë@example.com"), "every row");
    assert!(
        text.ends_with("COMMIT;\n-- dbee SQLite dump complete\n"),
        "the file ends as a complete dump does: {:?}",
        &text[text.len().saturating_sub(80)..]
    );
}

/// Unarmed, SCOPE TABLES on a SQLite database with only `customers` ticked: the file makes
/// `customers` with every row, and neither `orders`, its index nor the view, and ends as a
/// complete dump does.
#[test]
fn a_sqlite_export_of_ticked_tables_writes_only_them_for_real() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    menu(&mut ui, "File", "database.export");
    ui.until("the database export's dialog", |ui| ui.tag("dialog-file").is_some());
    ui.click("dialog-scope-tables");
    ui.frame();
    let customers = drawn_tables(&mut ui).into_iter().find(|t| t.ends_with("customers")).expect("customers listed");
    ui.click(&format!("dialog-tables-row-{customers}"));
    ui.frame();
    assert!(ui.value("dialog-tables-count").as_str().is_some_and(|c| c.starts_with("1 of ")), "one ticked");
    let path = ui.home.home.join("ticked.sql");
    type_file(&mut ui, &path);
    ui.until("EXPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("CREATE TABLE customers") && text.contains("'Customer 300'"), "customers and its rows");
    assert!(!text.contains("orders"), "nothing of orders, its index or the view:\n{}", &text[..text.len().min(600)]);
    assert!(text.ends_with("COMMIT;\n-- dbee SQLite dump complete\n"), "{:?}", &text[text.len().saturating_sub(80)..]);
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
    ui.execute("test.fakeTransfer", json!({}));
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
    // The newest pg_dump runs (18), whose archive an older pg_restore can't read.
    assert_eq!(ui.value("dialog-needs-tool17"), json!("The file will need pg_restore 17 or newer to read it."));
    assert!(enabled(&mut ui, "dialog-ok"), "EXPORT on");
}

#[test]
fn sql_and_what_name_the_file_and_show_keep_owners() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({}));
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
    ui.execute("test.fakeTransfer", json!({}));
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

#[test]
fn a_tool_of_17_or_newer_says_what_the_file_needs() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "dialogs": { "exportDatabase": { "needsTool17": true } } }));
    database_dialog(&mut ui);
    // The fakes' tool is pg_dump 18.1: its state names the tool each format's file needs.
    ui.until("the tool found", |ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] == "found"));
    assert_eq!(ui.value("dialog-needs-tool17"), json!("The file will need pg_restore 17 or newer to read it."));
    ui.click("dialog-format-sql");
    ui.frame();
    assert_eq!(ui.value("dialog-needs-tool17"), json!("The file will need psql 17 or newer to read it."));
}

#[test]
fn a_missing_or_refused_tool_turns_export_off() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "tools": "missing" }));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off without a tool");
    ui.key("Escape");
    ui.frame();
    ui.execute("test.fakeTransfer", json!({ "tools": "refused" }));
    database_dialog(&mut ui);
    let refused = ui.value("dialog-refused");
    assert!(refused["why"].as_str().is_some_and(|w| !w.is_empty()) && refused["whatToDo"].as_str().is_some(), "{refused}");
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off with the refusal");
}

#[test]
fn a_database_export_runs_in_the_footer_and_says_its_outcome() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 1500 }));
    database_dialog(&mut ui);
    let path = ui.home.home.join("shop.dump");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "EXPORT started it");
    ui.until("12 OF 48 in the footer", |ui| ui.tag("status-transfer-share").is_some_and(|t| t["value"].as_str().is_some_and(|s| s.contains(" of "))));
    assert!(ui.tag("status-transfer-object").is_some(), "the table being written");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Exported dbee to shop.dump."));
    assert_eq!(ui.value("notice-action"), json!("Open folder"));
    assert!(path.exists());
}

#[test]
fn a_failed_database_export_says_so_until_closed() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 400, "fail": { "code": "toolFailed", "known": null, "object": null } }));
    database_dialog(&mut ui);
    let path = ui.home.home.join("failed.dump");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("The export of dbee failed: pg_restore: error: the server refused a statement. No file was written."));
    assert_eq!(ui.value("notice-action"), json!("Details"), "the tool's output a click away");
    ui.frames_while(|_| true, 10.0, |_, _| {});
    assert!(ui.tag("notice").is_some(), "a failure stays until closed");
    assert!(!path.exists());
}

/// Unarmed, the real `pg_dump` on pg14: the one table ticked is dropped before EXPORT, so
/// `pg_dump` finds no table to dump and fails. The notice gives its first line, and DETAILS
/// opens its command and output, which COPY ALL copies.
#[test]
fn a_failed_database_export_says_why_and_details_shows_the_tools_output() {
    let db = dbee_testkit::require_testdb!();
    let table = Scratch::new(db, "t_gone", |t| format!("CREATE TABLE scratch.{t} (id int)"));
    let mut ui = Ui::connected(db);
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("found"), "the real pg_dump");
    ui.click("dialog-scope-tables");
    ui.frame();
    let row = format!("dialog-tables-row-scratch.{}", table.0);
    ui.focus("dialog-tables-all");
    // The keyboard walks the list down to the table and ticks it.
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

/// The footer's hover names the database and the tool it runs.
#[test]
fn a_database_exports_hover_names_its_tool() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 3000 }));
    database_dialog(&mut ui);
    let tool = ui.value("dialog-tool");
    let path = ui.home.home.join("hover.dump");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("EXPORTING in the footer", |ui| ui.tag("status-transfer").is_some());
    let said = ui.value("status-transfer");
    let with = format!("Exporting dbee to hover.dump with pg_dump {}: ", tool["version"].as_str().unwrap_or_default());
    assert!(said.as_str().is_some_and(|s| s.starts_with(&with)), "{said}, wanted {with}…");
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

/// The result bar's EXPORT opens the query export dialog.
fn query_dialog(ui: &mut Ui) {
    ui.click("query-export");
    ui.until("the query export dialog", |ui| ui.tag("dialog-file").is_some());
}

#[test]
fn a_query_result_exports_from_the_result_bar() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select id, status from shop.orders order by id limit 3");
    ui.execute("test.fakeTransfer", json!({ "ms": 400 }));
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
    assert_eq!(ui.value("notice"), json!("Exported 48,210 rows to result.sql."));
}

/// While the query runs (its second statement here, the first one's result showing), the result
/// bar's EXPORT and Query ▸ Export Result… are off, with one reason.
#[test]
fn export_waits_for_the_query_to_finish() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select 1 as n");
    ui.execute("test.fakeTransfer", json!({}));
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
/// cut result's two-line text, and the `differs` list (folded to one line there, the whole on
/// hover), never push it under the body's edge.
#[test]
fn a_cut_results_dialog_shows_file_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.execute("tab.newQuery", json!({ "text": "select id from shop.orders order by id limit 3" }));
    ui.execute("query.run", json!({}));
    ui.until("the result", |ui| {
        ui.document()["query"]["running"].is_null() && ui.document()["query"]["results"].as_array().is_some_and(|r| !r.is_empty())
    });
    let item = |code: &str, message: &str| json!({ "code": code, "message": message });
    let differs = json!([
        item("openTransaction", "the changes not yet committed in this tab"),
        json!({ "code": "temporaryTable", "message": "the temporary table `tmp_totals`", "object": "tmp_totals" }),
        item("sessionSettingsUnknown", "some of this tab's settings (dbee couldn't read them all)"),
    ]);
    let mut cases = vec![("rerun with 3 differs".to_owned(), json!({ "complete": false, "rerun": true, "differs": differs }))];
    for code in ["changesData", "locksRows", "databaseUnknown", "settingsUnreadable", "userVariableUnreadable"] {
        let why = json!({ "code": code, "object": "@since",
            "message": "dbee can't copy `@since` from this tab, so the query won't run again: only the 3 rows shown are saved." });
        cases.push((code.to_owned(), json!({ "complete": false, "rerun": false, "why": why })));
    }
    for (case, data) in cases {
        ui.execute("test.fakeTransfer", json!({ "dialogs": { "queryExport": data } }));
        ui.execute("query.export", json!({ "dialog": true }));
        ui.until("the query export dialog", |ui| ui.tag("dialog-file").is_some());
        ui.frame();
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
    ui.execute("test.fakeTransfer", json!({}));
    query_dialog(&mut ui);
    let mut tops = Vec::new();
    for f in ["csv", "json", "jsonl", "sql"] {
        ui.click(&format!("dialog-format-{f}"));
        ui.frame();
        tops.push((f, rect(&mut ui, "dialog-file").top(), rect(&mut ui, "dialog-ok").top()));
    }
    assert!(tops.windows(2).all(|w| w[0].1 == w[1].1 && w[0].2 == w[1].2), "FILE and the buttons never move: {tops:?}");
}

#[test]
fn a_cut_result_that_runs_again_lists_what_differs() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select 1 as n");
    let item = |code: &str, message: &str| json!({ "code": code, "message": message });
    let three = json!([
        item("openTransaction", "the changes not yet committed in this tab"),
        json!({ "code": "temporaryTable", "message": "the temporary table `tmp_totals`", "object": "tmp_totals" }),
        item("sessionSettingsUnknown", "some of this tab's settings (dbee couldn't read them all)"),
    ]);
    for (differs, n) in [(json!([]), 0), (json!([three[0].clone()]), 1), (three.clone(), 3)] {
        ui.execute("test.fakeTransfer", json!({ "dialogs": { "queryExport": { "complete": false, "rerun": true, "differs": differs } } }));
        query_dialog(&mut ui);
        let text = ui.value("dialog-text");
        assert!(text.as_str().is_some_and(|t| t.starts_with("All ") && t.ends_with(". The query runs again to write them.")), "{text}");
        match n {
            0 => assert!(ui.tag("dialog-differs").is_none(), "no list without items"),
            _ => assert_eq!(ui.value("dialog-differs"), json!(differs), "{n} items, each its message"),
        }
        ui.key("Escape");
        ui.frame();
    }
}

#[test]
fn a_cut_result_that_cannot_run_again_saves_the_rows_shown() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select id from shop.orders order by id limit 3");
    let cases = [
        ("changesData", "This statement may change data, so it won't run again: only the 3 rows shown are saved."),
        ("locksRows", "This statement locks rows, so it won't run again: only the 3 rows shown are saved."),
        ("databaseUnknown", "dbee can't tell which database this ran in, so it won't run again: only the 3 rows shown are saved."),
        ("settingsUnreadable", "dbee can't read this tab's settings now, so the query won't run again: only the 3 rows shown are saved."),
        ("userVariableUnreadable", "dbee can't copy @since from this tab, so the query won't run again: only the 3 rows shown are saved."),
    ];
    for (code, said) in cases {
        // The engine's shape: a whole sentence, and `object` for a user variable.
        let why = match code {
            "userVariableUnreadable" => json!({ "code": code, "object": "@since",
                "message": "dbee can't copy `@since` from this tab, so the query won't run again: only the 3 rows shown are saved." }),
            _ => json!({ "code": code, "message": "The engine's own whole sentence: only the 3 rows shown are saved." }),
        };
        ui.execute("test.fakeTransfer", json!({ "ms": 300, "dialogs": { "queryExport": { "complete": false, "rerun": false, "why": why } } }));
        query_dialog(&mut ui);
        assert_eq!(ui.value("dialog-text"), json!(said), "{code}");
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

/// Unarmed: a cut result of a temporary table of the tab's session: the re-run is refused, the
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

/// EXPORT ROWS SHOWN is bound to the result the export started from: when the tab runs again
/// while the export runs and the export then fails, its notice offers nothing, since the rows the
/// tab shows now are not the ones the export was asked for.
#[test]
fn the_rows_shown_offer_is_bound_when_the_export_starts() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = ran(db, "select id from shop.orders order by id limit 3");
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "fail": { "code": "server", "afterMs": 3000 } }));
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
    ui.until("the failure's notice", |ui| transfers(ui).is_empty() && ui.tag("notice").is_some());
    ui.frame();
    assert!(ui.tag("notice-action").is_none(), "no offer of rows the export was not asked for: {:?}", ui.tag("notice-action"));
}

/// An export refused at once for a reason that is not FILE's (another export started meanwhile)
/// closes its dialog and says why in a notice that stays until closed: the dialog the user was
/// reading is gone, so its words must not go by themselves.
#[test]
fn a_refusal_that_closes_the_dialog_says_why_until_closed() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 100 }));
    export_dialog(&mut ui);
    let path = ui.home.home.join("second.csv");
    type_file(&mut ui, &path);
    start_export(&mut ui);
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
    let mut ui = ran(db, "set search_path to shop");
    let hover = |ui: &mut Ui| ui.tag("query-export").and_then(|t| t.get("enabled").cloned());
    assert_eq!(ui.value("query-export")["state"], "off", "a statement without rows");
    assert_eq!(hover(&mut ui), Some(json!(false)));
    let export = ui.drawn("query-export").center();
    ui.rest(export);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "This statement returned no rows."), "its reason on hover");
    ui.hover_away();
    // A result, then its export running from the bar; a click cancels it.
    ui.execute("tab.newQuery", json!({ "text": "select 1 as n" }));
    ui.execute("query.run", json!({}));
    ui.until("the result", |ui| ui.tag("query-export").is_some_and(|t| t["value"]["state"] == "ready"));
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 600 }));
    query_dialog(&mut ui);
    let path = ui.home.home.join("q.csv");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the cell running", |ui| ui.value("query-export")["state"] == "running");
    ui.click("query-export");
    ui.until("ready again", |ui| ui.value("query-export")["state"] == "ready" && ui.document()["transfers"] == json!([]));
    // Another export on the connection: off, in plain words.
    ui.execute("test.fakeTransfer", json!({ "ms": 60000 }));
    start_export(&mut ui);
    ui.until("off while another export runs", |ui| ui.value("query-export")["state"] == "off");
    let export = ui.drawn("query-export").center();
    ui.rest(export);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "An export is already running."), "its reason on hover");
    ui.execute("export.cancel", json!({}));
}

// ---- The tool block, the sandbox line, the refusal line, LOOK AGAIN ----------------------------

/// No fitting `pg_dump`: the block says what is needed for which server, what was found and why it
/// does not fit, and how to install the right one; COPY copies the line; LOOK AGAIN searches again
/// and finds the tool installed meanwhile.
#[test]
fn a_missing_tool_shows_the_block_and_look_again_finds_it() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "tools": "missing" }));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    // The block draws the engine's tool state as given: read it back, not the fake's words.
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
    assert_eq!(ui.value("dialog-install"), state["install"]["line"], "the install line as the engine gives it");
    if let Some(repo) = state["install"]["repository"]["name"].as_str().filter(|_| state["install"]["repository"]["needed"] == true) {
        let note = ui.value("dialog-install-note");
        assert!(note.as_str().is_some_and(|n| n.ends_with(&format!("From the {repo}:"))), "{note}");
    }
    assert!(!enabled(&mut ui, "dialog-ok"), "EXPORT off without a tool");
    let ok = ui.drawn("dialog-ok").center();
    ui.rest(ok);
    let why = format!("dbee needs {tool} {at_least} or newer.");
    assert!(ui.texts().iter().any(|(_, g)| g.text() == why), "its reason on hover: {why}");
    ui.hover_away();
    ui.click("dialog-copy-install");
    ui.frame();
    assert_eq!(ui.value("notice"), json!("Copied"));
    // A tool installed meanwhile: LOOK AGAIN finds it.
    ui.execute("test.fakeTransfer", json!({ "tools": "found" }));
    ui.click("dialog-look-again");
    ui.until("the tool found again", |ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] == "found"));
    assert!(ui.tag("dialog-tool-found").is_none() && ui.tag("dialog-look-again").is_none(), "no block once found");
    assert!(enabled(&mut ui, "dialog-ok"), "EXPORT on");
}

/// The Flatpak build: one line, no block and no buttons; a refusal: its two lines, no block.
#[test]
fn the_sandbox_and_a_refusal_each_show_their_own_lines() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "tools": "sandboxed" }));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-sandboxed"), json!("Exporting and importing a PostgreSQL database needs the .deb, .rpm or AppImage build of dbee."));
    assert!(ui.tag("dialog-look-again").is_none() && ui.tag("dialog-refused").is_none(), "the sandbox line alone");
    assert!(!enabled(&mut ui, "dialog-ok"));
    ui.key("Escape");
    ui.frame();
    ui.execute("test.fakeTransfer", json!({ "tools": "refused" }));
    database_dialog(&mut ui);
    let refused = ui.value("dialog-refused");
    assert_eq!(refused["code"], json!("verifyFullWithoutCa"), "{refused}");
    let (why, what) = (refused["why"].as_str().unwrap_or_default().to_owned(), refused["whatToDo"].as_str().unwrap_or_default().to_owned());
    assert!(ui.texts().iter().any(|(_, g)| g.text() == why) && ui.texts().iter().any(|(_, g)| g.text() == what), "both messages drawn");
    assert!(ui.tag("dialog-look-again").is_none(), "no block");
    let own = |t: &str| t != why && t != what;
    assert!(!ui.texts().iter().any(|(_, g)| own(g.text()) && g.text().contains("TLS")), "no TLS wording of the window's own");
}

/// `toolMissing` answered at once by EXPORT (a tool gone since the dialog looked): the dialog stays
/// and shows the block.
#[test]
fn a_tool_missing_at_once_keeps_the_dialog_with_the_block() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({}));
    database_dialog(&mut ui);
    ui.execute("test.fakeTransfer", json!({ "fail": { "code": "toolMissing" } }));
    let path = ui.home.home.join("now.dump");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.frame();
    assert_eq!(dialog(&mut ui), json!("exportDatabase"), "the dialog stays");
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    assert!(ui.tag("dialog-look-again").is_some(), "the block");
    assert!(ui.tag("notice").is_none(), "no notice");
}

/// A `toolMissing` that comes late, as the job's error after the dialog
/// closed, reopens the dialog as it was, with the block, and no bare failure notice.
#[test]
fn a_tool_missing_that_comes_late_reopens_the_dialog_with_the_block() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 2000, "fail": { "code": "toolMissing", "afterMs": 300 } }));
    database_dialog(&mut ui);
    ui.click("dialog-format-sql");
    ui.frame();
    let path = ui.home.home.join("late.sql");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "EXPORT started it");
    ui.until("the dialog back", |ui| ui.inspect()["dialog"] == json!("exportDatabase"));
    ui.frame();
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    assert!(ui.tag("dialog-look-again").is_some(), "the block");
    assert_eq!(ui.value("dialog-file"), json!(path.display().to_string()), "FILE as it was");
    assert_eq!(ui.value("dialog-format"), json!("sql"), "FORMAT as it was");
    assert!(ui.tag("notice").is_none(), "no bare failure notice");
    assert!(!path.exists());
}

/// At 640 × 420 what stops the export is in view when the dialog opens: it comes first in the
/// body, under the text line, not below FILE where the body would have to scroll to it.
#[test]
fn what_stops_the_export_is_in_view_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    for tools in ["missing", "refused", "sandboxed"] {
        ui.execute("test.fakeTransfer", json!({ "tools": tools }));
        database_dialog(&mut ui);
        let (tool, what, ok) = (rect(&mut ui, "dialog-tool"), rect(&mut ui, "dialog-what"), rect(&mut ui, "dialog-ok"));
        assert!(tool.top() >= 0.0 && tool.bottom() < what.top(), "{tools}: above WHAT: {tool:?}, {what:?}");
        assert!(tool.bottom() <= ok.top(), "{tools}: above the buttons: {tool:?}, {ok:?}");
        ui.key("Escape");
        ui.frame();
    }
}

/// The tool block offers CHOOSE TOOL… beside LOOK AGAIN, on the same row, to its right.
#[test]
fn the_tool_block_offers_choose_tool_beside_look_again() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "tools": "missing" }));
    database_dialog(&mut ui);
    let (again, choose) = (rect(&mut ui, "dialog-look-again"), rect(&mut ui, "dialog-choose-tool"));
    assert!((again.center().y - choose.center().y).abs() < 1.0 && choose.left() > again.right(), "{again:?}, {choose:?}");
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "CHOOSE TOOL…"), "its words");
}

/// A tool the user picked: the line names it, with CHANGE and SEARCH AGAIN; SEARCH AGAIN forgets
/// the pick (`database.setTool` with no path) and the dialog looks for the tool again.
#[test]
fn a_picked_tool_offers_change_and_search_again() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "tools": "picked" }));
    database_dialog(&mut ui);
    assert_eq!(ui.value("dialog-tool")["state"], json!("picked"));
    assert!(ui.tag("dialog-tool-change").is_some() && ui.tag("dialog-tool-search-again").is_some(), "CHANGE and SEARCH AGAIN");
    assert!(enabled(&mut ui, "dialog-ok"), "EXPORT on with a picked tool");
    ui.execute("test.fakeTransfer", json!({ "tools": "found" }));
    ui.click("dialog-tool-search-again");
    ui.until("the search's tool", |ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] == "found"));
    assert!(ui.tag("dialog-tool-change").is_none(), "nothing picked: no CHANGE");
    assert!(ui.tag("dialog-tool-pick-refused").is_none(), "the fake took the removal");
}

// ---- Import a database (Postgres, the fakes) --------------------------------

/// File ▸ Import Database… on pg14, with FILE set to a file `name` made in the home, and frames
/// until the dialog has read it.
fn import_dialog(ui: &mut Ui, name: &str) -> std::path::PathBuf {
    menu(ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    let path = ui.home.home.join(name);
    std::fs::write(&path, b"-- a dump\n").unwrap();
    type_file(ui, &path);
    ui.until("the file read", |ui| ui.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading") || ui.tag("dialog-file-error").is_some());
    path
}

/// A file read and fit to import: one plain line under its facts says its statements run with
/// the rights of the account dbee signs in as, and that it is trusted as a program is; it stands
/// before INTO and the main button, also in the small window.
#[test]
fn a_read_dump_says_whose_rights_it_runs_with_before_import() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.execute("test.fakeTransfer", json!({}));
    import_dialog(&mut ui, "shop.dump");
    assert_eq!(
        ui.value("dialog-trust"),
        json!(
            "Its statements run on pg14 with every right of the account dbee signs in as. Import only a file you trust, as you would run a program."
        )
    );
    let (facts, trust, into) = (rect(&mut ui, "dialog-file-facts"), rect(&mut ui, "dialog-trust"), rect(&mut ui, "dialog-into"));
    assert!(facts.bottom() <= trust.top() && trust.bottom() <= into.top(), "facts {facts:?}, then the line {trust:?}, then INTO {into:?}");
    assert!(trust.top() >= 0.0 && trust.bottom() <= 420.0, "in view: {trust:?}");
}

#[test]
fn import_database_reads_the_file_and_says_what_it_is() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({}));
    menu(&mut ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    assert!(ui.focused("dialog-file"), "the keyboard starts on FILE");
    ui.key("Escape");
    ui.frame();
    import_dialog(&mut ui, "shop.dump");
    let facts = ui.value("dialog-file-facts");
    assert!(facts.as_str().is_some_and(|f| f.starts_with("Archive of dbee from PostgreSQL ") && f.ends_with(": 4 tables.")), "{facts}");
    let tool = ui.value("dialog-tool");
    assert_eq!((tool["state"].clone(), tool["tool"].clone()), (json!("found"), json!("pg_restore")), "an archive needs pg_restore: {tool}");
    assert_eq!(ui.value("dialog-into"), json!(null), "nothing chosen");
    assert!(!enabled(&mut ui, "dialog-ok"), "IMPORT off until INTO is chosen");
    assert_eq!(ui.value("dialog-tables-all"), json!("all"), "an archive's tables, all ticked");
    ui.click("dialog-into-new");
    ui.frame();
    assert_eq!(ui.value("dialog-name"), json!("dbee_2026_12_01"), "the file's database and day");
    assert_eq!(ui.value("dialog-ok"), json!({ "label": "Import", "style": "primary" }));
    assert!(enabled(&mut ui, "dialog-ok"));
}

#[test]
fn plain_sql_has_no_tool_line_and_replace_turns_the_button_danger() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({}));
    import_dialog(&mut ui, "shop.sql.gz");
    assert!(ui.value("dialog-file-facts").as_str().is_some_and(|f| f.starts_with("Plain SQL, gzip-compressed, of dbee")), "a .gz is read");
    assert!(ui.tag("dialog-tool").is_none(), "plain SQL needs no tool");
    assert!(ui.tag("dialog-tables-all").is_none(), "plain SQL lists no tables");
    ui.click("dialog-into-replace");
    ui.frame();
    let sentence = ui.value("dialog-replace-sentence");
    assert!(sentence.as_str().is_some_and(|s| s.starts_with("Drops the tables, views and functions this file makes in dbee")), "{sentence}");
    let again = ui.value("dialog-replace-again");
    assert!(again.as_str().is_some_and(|a| a.starts_with("Dropped and made again from the file, with their rows: public.customers")), "{again}");
    assert_eq!(ui.value("dialog-replace-new"), json!("Made new: public.invoices."));
    assert_eq!(
        ui.value("dialog-replace-lost"),
        json!(
            "Made again as you, so these lose their owner and grants here: public.orders (owner app_owner; grants reporting SELECT, reporting UPDATE (status)) and public.order_total(integer) (owner app_owner)."
        )
    );
    assert_eq!(ui.value("dialog-replace-on-now"), json!("On these tables now. After the replace only what the file makes is there:"));
    assert_eq!(ui.value("dialog-replace-triggers"), json!("Triggers: orders_stamp on public.orders."));
    assert!(ui.tag("dialog-replace-kept").is_none(), "nothing is said to be kept that the engine did not say");
    assert_eq!(ui.value("dialog-ok"), json!({ "label": "Replace", "style": "danger" }));
    ui.focus("dialog-file");
    ui.key("Enter");
    ui.frame();
    ui.frame();
    assert_eq!(dialog(&mut ui), json!("importDatabase"), "Enter does not press REPLACE");
    ui.focus("dialog-ok");
    ui.key("Enter");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "REPLACE with the keyboard on it runs");
}

/// Import Database… ▸ REPLACE with a whole plain dump on PostgreSQL, at 1280 × 800 and 640 × 420:
/// what goes with the replaced tables and the file does not make again (the fake's comment and
/// policy) is said in the engine's words, a line for each kind, and REPLACE comes on, by Page
/// Down, only once each line has been in the body's view.
#[test]
fn a_whole_replace_says_what_goes_with_its_tables_and_the_file_does_not_make_again() {
    let db = dbee_testkit::require_testdb!();
    let comment = json!("The comment on public.orders goes with the table, and the file does not make it again.");
    let policy = json!("The policy orders_by_owner on public.orders goes with the table, and the file does not make it again.");
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let mut ui = Ui::connected_in(db, size);
        ui.execute("test.fakeTransfer", json!({}));
        import_dialog(&mut ui, "shop.sql");
        ui.click("dialog-into-replace");
        ui.until("REPLACE's sentence", |ui| ui.tag("dialog-replace-sentence").is_some());
        ui.frame();
        assert_eq!(ui.value("dialog-replace-gone-comments"), comment, "{size:?}");
        assert_eq!(ui.value("dialog-replace-gone-policies"), policy, "{size:?}");
        let mut shown = [false, false];
        let mut on = false;
        for _ in 0..30 {
            let i = ui.inspect();
            let view = body_view(&mut ui);
            let at = |id: &str| -> Option<egui::Rect> {
                let r = tag_in(&i, id).filter(|t| t.get("visible") != Some(&json!(false)))?.get("rect").cloned()?;
                let n = |k: usize| r[k].as_f64().unwrap_or_default() as f32;
                Some(egui::Rect::from_min_size(egui::pos2(n(0), n(1)), egui::vec2(n(2), n(3))))
            };
            for (s, id) in shown.iter_mut().zip(["dialog-replace-gone-comments", "dialog-replace-gone-policies"]) {
                *s |= at(id).is_some_and(|r| view.expand(1.0).contains_rect(r));
            }
            on = tag_in(&i, "dialog-ok").is_some_and(|t| t.get("enabled") != Some(&json!(false)));
            if on {
                break;
            }
            press(&mut ui, "PageDown");
        }
        assert!(on, "{size:?}: REPLACE on once Page Down has brought everything into view");
        assert_eq!(shown, [true, true], "{size:?}: REPLACE on before what goes was in view");
    }
}

#[test]
fn an_incomplete_or_mismatched_file_says_why_under_file() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "facts": "incomplete" }));
    import_dialog(&mut ui, "cut.sql");
    assert_eq!(ui.value("dialog-file-error"), json!("This file is cut short: it lacks the last line pg_dump writes."));
    assert_eq!(ui.value("dialog-file-what-to-do"), json!("Export it again, or copy the whole file."));
    ui.click("dialog-into-new");
    ui.frame();
    assert!(!enabled(&mut ui, "dialog-ok"), "off for a cut file");
    ui.key("Escape");
    ui.frame();
    ui.execute("test.fakeTransfer", json!({ "facts": "mismatch" }));
    import_dialog(&mut ui, "other.sql");
    let error = ui.value("dialog-file-error");
    assert!(error.as_str().is_some_and(|e| e.contains("MySQL")), "the engine's why: {error}");
    assert!(ui.tag("dialog-file-facts").is_none(), "no fact line over the error");
}

#[test]
fn a_database_import_runs_and_says_what_it_replaced() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 800 }));
    import_dialog(&mut ui, "shop.sql");
    ui.click("dialog-into-replace");
    ui.frame();
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "REPLACE started it");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(
        ui.value("notice"),
        json!("Replaced dbee from shop.sql: 3 objects dropped and made again, 1 made new."),
        "the fake names 4 objects the file makes, 3 of which the database had"
    );
}

#[test]
fn a_failed_database_import_says_nothing_was_changed() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 400, "fail": { "code": "server" } }));
    import_dialog(&mut ui, "shop.sql");
    ui.click("dialog-into-replace");
    ui.frame();
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Role app_owner doesn't exist here: turn off Keep owners and grants. Nothing was changed."));
}

#[test]
fn a_database_import_shows_its_share_and_target_then_stops() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 1500 }));
    import_dialog(&mut ui, "shop.sql");
    ui.click("dialog-into-replace");
    ui.frame();
    ui.click("dialog-ok");
    ui.until("IMPORTING in the footer", |ui| ui.tag("status-transfer").is_some() && ui.tag("status-cancel").is_some());
    let share = ui.value("status-transfer-share");
    assert!(share.as_str().is_some_and(|s| s.ends_with('%')), "a share from the start: {share}");
    let said = ui.value("status-transfer");
    assert!(said.as_str().is_some_and(|s| s.starts_with("Importing shop.sql into dbee: ")), "the file and the database it goes into: {said}");
    ui.click("status-cancel");
    ui.until("STOPPING", |ui| ui.tag("status-stopping").is_some());
    ui.until("the transfer gone", |ui| ui.tag("status-transfer").is_none());
    ui.frame();
    assert!(ui.tag("notice").is_none(), "a cancel says nothing");
}

/// Tables picked from an archive into a new database (the fake engine): the done notice names
/// what the engine left out because it needs a table that is not picked.
#[test]
fn a_pick_into_a_new_database_says_what_it_left_out() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 300 }));
    import_dialog(&mut ui, "shop.dump");
    ui.click("dialog-into-new");
    ui.frame();
    let first = drawn_tables(&mut ui).into_iter().next().expect("the archive's tables listed");
    ui.click(&format!("dialog-tables-row-{first}"));
    ui.frame();
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(
        ui.value("notice"),
        json!(
            "Imported into the new database dbee_2026_12_01. 1 left out: policy public.orders by_customer (it needs the table public.customers, which is not picked)."
        )
    );
}

#[test]
fn a_new_postgres_database_offers_open() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 300 }));
    import_dialog(&mut ui, "shop.dump");
    ui.click("dialog-into-new");
    ui.frame();
    // Each step says when it is the one that did not happen: INTO chosen, IMPORT on, the click
    // started the import.
    assert_eq!(ui.value("dialog-into"), json!("new"), "NEW DATABASE chosen");
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "IMPORT started it");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Imported into the new database dbee_2026_12_01."));
    assert_eq!(ui.value("notice-action"), json!("Open"), "OPEN switches the connection to it");
}

/// At 640 × 420 a missing `pg_restore` stops the import, so it comes first in the body, in view.
#[test]
fn a_missing_restore_tool_comes_first_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.execute("test.fakeTransfer", json!({ "tools": "missing" }));
    import_dialog(&mut ui, "shop.dump");
    assert_eq!(ui.value("dialog-tool")["state"], json!("missing"));
    // In view, as the body's first line; FILE scrolls below the tool block.
    let tool = ui.drawn("dialog-tool");
    assert!(tool.bottom() < 420.0, "in view");
    assert!(!enabled(&mut ui, "dialog-ok"));
}

/// Import Database's text line follows INTO: a new database on the connection, or the database
/// REPLACE goes into; at 640 × 420 NEW DATABASE brings NAME into view above the buttons.
#[test]
fn the_import_dialogs_text_follows_into_and_name_is_in_view() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.execute("test.fakeTransfer", json!({}));
    import_dialog(&mut ui, "shop.dump");
    ui.click("dialog-into-new");
    ui.frame();
    ui.frame();
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.starts_with("Into a new database on pg14, ")), "{text}");
    let (name, ok) = (ui.drawn("dialog-name"), ui.drawn("dialog-ok"));
    assert!(name.height() >= 27.0 && name.bottom() <= ok.top() - 20.0, "NAME whole, above the buttons' gap: {name:?}, {ok:?}");
    ui.click("dialog-into-replace");
    ui.frame();
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.starts_with("Into dbee on pg14, ")), "{text}");
}

/// `id`'s whole line shows above the dialog's buttons and their gap (tags are clipped to what
/// shows, so a line cut by the body's edge is shorter than it is).
fn above_the_buttons(ui: &mut Ui, id: &str, line: f32) {
    let (r, ok) = (rect(ui, id), rect(ui, "dialog-ok"));
    assert!(r.height() >= line - 1.0, "`{id}` whole, not {:.1} px of it: {r:?}", r.height());
    assert!(r.bottom() <= ok.top() - 20.0, "`{id}` above the buttons' gap: {r:?}, {ok:?}");
}

/// Import Database… at 640 × 420: a refused file says why above the buttons. REPLACE chosen
/// brings its sentence into view; the confirmation is taller than the body's view, so REPLACE
/// stays off, and the line under the buttons says why, until every part of it has been in view:
/// Page Down pages through it; Tab reaches the body after its last control, and Home goes back to FILE.
#[test]
fn what_import_database_must_say_is_in_view_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.execute("test.fakeTransfer", json!({ "facts": "mismatch" }));
    import_dialog(&mut ui, "other.sql");
    above_the_buttons(&mut ui, "dialog-file-error", 16.0);
    ui.key("Escape");
    ui.frame();
    ui.execute("test.fakeTransfer", json!({}));
    import_dialog(&mut ui, "shop.sql");
    ui.click("dialog-into-replace");
    let above = |ui: &mut Ui| {
        ui.tag("dialog-replace-sentence").is_some() && rect(ui, "dialog-replace-sentence").bottom() <= rect(ui, "dialog-ok").top() - 20.0
    };
    ui.until("REPLACE's sentence in view", above);
    above_the_buttons(&mut ui, "dialog-replace-sentence", 32.0);
    assert!(!enabled(&mut ui, "dialog-ok"), "REPLACE off while parts of what it replaces have not been in view");
    assert_eq!(
        ui.tag("dialog-note").map(|n| n["value"].clone()),
        Some(json!("Scroll through what is replaced first.")),
        "the line under the buttons says why"
    );
    let mut pages = 0;
    while !enabled(&mut ui, "dialog-ok") && pages < 20 {
        press(&mut ui, "PageDown");
        pages += 1;
    }
    assert!(pages > 0 && enabled(&mut ui, "dialog-ok"), "REPLACE on once Page Down has brought every part into view ({pages} pages)");
    assert_eq!(ui.tag("dialog-note"), None, "nothing under the buttons once REPLACE is on");
    let mut trail = Vec::new();
    while trail.last().map(String::as_str) != Some("dialog-body") && trail.len() < 40 {
        trail.push(press(&mut ui, "Tab"));
    }
    assert_eq!(trail.last().map(String::as_str), Some("dialog-body"), "Tab reaches the body: {trail:?}");
    assert_eq!(trail.iter().rev().nth(1).map(String::as_str), Some("dialog-into-replace"), "the body after its last control: {trail:?}");
    assert!(ui.tag("dialog-keep-owners").is_none(), "a replace makes what it replaces as you: no owners to keep");
    press(&mut ui, "Home");
    above_the_buttons(&mut ui, "dialog-file", 16.0);
    assert!(enabled(&mut ui, "dialog-ok"), "what has been in view for this answer stays counted");
}

/// Import Database… with a file of rows whose replace two other tables' foreign keys refuse:
/// REPLACE stays off. At 1280 × 800 the keys' line is in view and nothing under the buttons says
/// it again; at 640 × 420 the line under the buttons points to it while it is out of view, and
/// Page Down brings it whole into view, wrapped inside the body. The line that says how to read
/// the file again is there.
#[test]
fn a_rows_replace_refused_for_outside_keys_is_paged_to_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let mut ui = Ui::connected_in(db, size);
        ui.execute("test.fakeTransfer", json!({ "facts": "rowsRefused" }));
        import_dialog(&mut ui, "rows.sql");
        ui.click("dialog-into-replace");
        ui.until("the keys' line", |ui| ui.tag("dialog-replace-keys").is_some());
        assert_eq!(
            ui.value("dialog-replace-keys"),
            json!(
                "The foreign keys public.invoices.invoices_order_id_fkey (on public.orders) and public.returns.returns_order_id_fkey (on public.orders) reference tables whose rows the file replaces: a file of rows replaces only tables no other table references."
            ),
            "{size:?}"
        );
        assert!(ui.tag("dialog-replace-reread").is_some(), "{size:?}: how to read the file again");
        // The keys' line above is the first read's: choosing REPLACE while it refuses reads the
        // file again, and until that answer (the fake's takes 150 ms) REPLACE is off for the read.
        if size.y > 420.0 {
            let start = std::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_secs(1) {
                ui.frame();
                assert_eq!(ui.tag("dialog-note"), None, "{size:?}: the keys' line in view, nothing under the buttons");
                assert!(!enabled(&mut ui, "dialog-ok"), "{size:?}: REPLACE off for the keys");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            continue;
        }
        ui.until("the answer of the read REPLACE started, under the buttons", |ui| {
            wheel(ui, 40.0);
            ui.tag("dialog-note").is_some()
        });
        let keys = reason_pointed_to(&mut ui, "dialog-replace-keys", "Other tables' foreign keys keep Replace off: scroll down.");
        assert!(keys.height() > 20.0, "the keys' line wraps inside the body: {keys:?}");
    }
}

/// Unarmed on pg14 at 640 × 420: a rows replace that a rule refuses points to the rule's line
/// under the buttons while it is out of view, until Page Down brings it whole into view.
#[test]
fn a_rule_out_of_view_is_pointed_to_under_the_buttons() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = rows_database(db, server);
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(640.0, 420.0));
    let path = ui.home.home.join("rows.sql");
    std::fs::write(&path, ROWS_FILE).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    ui.until("SCHEMA", |ui| ui.tag("dialog-schema").is_some());
    choose_schema(&mut ui, "sc2");
    ui.until("the rule", |ui| ui.tag("dialog-replace-rule").is_some());
    reason_pointed_to(&mut ui, "dialog-replace-rule", "A rule keeps Replace off: scroll down.");
}

/// With the body wheeled to its top, `tag`'s line (what REPLACE is off for) is below the view and
/// the line under the buttons says `words`; Page Down brings `tag`'s line whole into the body's
/// view, inside its width, and the line under the buttons goes. REPLACE stays off throughout.
/// The line's rect.
fn reason_pointed_to(ui: &mut Ui, tag: &str, words: &str) -> egui::Rect {
    for _ in 0..15 {
        wheel(ui, 40.0);
    }
    for _ in 0..3 {
        ui.frame();
    }
    // Whole: strictly inside the body's view (a line cut by the view is listed cut to its edge).
    let whole = |ui: &mut Ui| {
        let i = ui.inspect();
        let at = |id: &str| {
            tag_in(&i, id).filter(|t| t.get("visible") != Some(&json!(false))).and_then(|t| t.get("rect").cloned()).map(|r| {
                let n = |k: usize| r[k].as_f64().unwrap_or_default() as f32;
                egui::Rect::from_min_size(egui::pos2(n(0), n(1)), egui::vec2(n(2), n(3)))
            })
        };
        match (at(tag), at("dialog-body")) {
            (Some(r), Some(view)) if r.height() > 0.0 && r.top() > view.top() + 0.01 && r.bottom() < view.bottom() - 0.01 => {
                Some(r).filter(|r| r.left() >= view.left() && r.right() <= view.right())
            }
            _ => None,
        }
    };
    assert_eq!(whole(ui), None, "`{tag}` below the view at the body's top");
    assert_eq!(ui.tag("dialog-note").map(|n| n["value"].clone()), Some(json!(words)), "the line under the buttons points to `{tag}`");
    assert!(!enabled(ui, "dialog-ok"), "REPLACE off for `{tag}`");
    let mut pages = 0;
    while whole(ui).is_none() && pages < 20 {
        press(ui, "PageDown");
        assert!(!enabled(ui, "dialog-ok"), "REPLACE off for `{tag}`");
        pages += 1;
    }
    let line = whole(ui).unwrap_or_else(|| panic!("`{tag}` whole in the body's view after {pages} Page Downs"));
    ui.frame();
    ui.frame();
    assert_eq!(ui.tag("dialog-note"), None, "`{tag}` in view: nothing under the buttons says it again");
    assert!(!enabled(ui, "dialog-ok"), "REPLACE off for `{tag}`");
    line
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

/// Import Database… by keys alone: the keyboard starts on FILE, a typed path is read, Tab goes
/// in reading order (CHOOSE, INTO's segments, NAME, the check box, CANCEL, then the main
/// button), Space chooses, and Enter on IMPORT runs it.
#[test]
fn import_database_is_driven_by_keys_alone() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 300 }));
    menu(&mut ui, "File", "database.import");
    ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
    assert_eq!(focused_id(&mut ui), "dialog-file");
    let path = ui.home.home.join("shop.sql");
    std::fs::write(&path, b"-- a dump\n").unwrap();
    ui.text(&path.display().to_string());
    ui.until("the file read", |ui| ui.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading"));
    assert_eq!(press(&mut ui, "Tab"), "dialog-choose");
    assert_eq!(press(&mut ui, "Tab"), "dialog-into-new");
    press(&mut ui, "Space");
    assert_eq!(ui.value("dialog-into"), json!("new"), "Space chose NEW DATABASE");
    let trail: Vec<String> = (0..5).map(|_| press(&mut ui, "Tab")).collect();
    assert_eq!(trail, ["dialog-into-replace", "dialog-name", "dialog-keep-owners", "dialog-cancel", "dialog-ok"], "reading order");
    ui.key("Enter");
    ui.frame();
    ui.frame();
    assert!(dialog(&mut ui).is_null(), "Enter on IMPORT ran it");
}

/// Export Database… by keys alone: Tab reaches EXPORT after CANCEL, and Enter on it runs.
#[test]
fn export_database_is_driven_by_keys_alone() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "ms": 300 }));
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
}

/// `ui.inspect` names the widget that has the keyboard (`focused: true`), so a client can follow
/// the Tab order.
#[test]
fn inspect_names_the_focused_widget() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({}));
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
/// file read and its facts said, the trust line, NAME the engine's `suggestedName` (a plain file
/// names no database, so the file's name), IMPORT, the notice, OPEN (`connection.openDatabase`),
/// and there the table holds the file's rows, a NULL and a letter past ASCII among them.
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
    assert_eq!(
        ui.value("dialog-trust"),
        json!(
            "Its statements run on pg14 with every right of the account dbee signs in as. Import only a file you trust, as you would run a program."
        )
    );
    ui.click("dialog-into-new");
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

/// Unarmed, a file of rows only (no CREATE: as `pg_dump --data-only` writes) offered as a new
/// database: the facts say `Data only.`, and IMPORT is refused in the engine's words, a sentence
/// of its own, with no database made.
#[test]
fn a_file_of_rows_only_is_refused_as_a_new_database_in_its_words() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let mut ui = on_orders(db);
    let path = ui.home.home.join(format!("{name}.sql"));
    std::fs::write(&path, format!("{PG_HEAD}COPY public.parts (id, label) FROM stdin;\n1\tbolt\n\\.\n{PG_END}")).unwrap();
    import_file(&mut ui, &path);
    let facts = ui.value("dialog-file-facts");
    assert!(facts.as_str().is_some_and(|f| f.ends_with(" Data only.")), "{facts}");
    ui.click("dialog-into-new");
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    let refused = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.contains("rows only")));
    ui.until("the refusal", refused);
    assert_eq!(
        ui.value("notice"),
        json!(
            "This file holds rows only: it makes no tables, so it loads only into a database that already has its tables. No database was made. Import it into the database that has these tables, or export the whole database with Export Database… to make a new one."
        )
    );
    assert!(no_database(db, &name), "no database made");
}

/// Unarmed, SQLite: a small database of the test's own exported by Export Database…, then
/// imported by Import Database… into a new file; OPEN opens that file
/// (`connection.openDatabase`), and it holds the same rows, its view reading them as before.
#[test]
fn a_sqlite_dump_imports_into_a_new_file_and_opens_it() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let sql = "select count(*), min(email), max(email), sum(id), (select count(*) || '/' || sum(total) from big_orders) from customers";
    query_on(&mut ui, sql);
    let seed = cells(&mut ui, 1, 5);
    assert_eq!(seed[0][0], "300", "the small database's rows: {seed:?}");
    menu(&mut ui, "File", "database.export");
    ui.until("the database export's dialog", |ui| ui.tag("dialog-file").is_some());
    let dump = ui.home.home.join("seed.sql");
    type_file(&mut ui, &dump);
    ui.click("dialog-ok");
    let exported = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Exported")));
    ui.until("the export's notice", exported);
    import_file(&mut ui, &dump);
    assert_eq!(ui.value("dialog-file-facts"), json!("Plain SQL for SQLite."));
    ui.click("dialog-into-new");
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

/// The window stops nothing itself: when a loss came after the question was answered, the close
/// asks again, and CANCEL on that second question leaves the export running and the connection
/// open.
#[test]
fn a_cancelled_second_question_leaves_the_export_running() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 300);
    menu(&mut ui, "File", "connection.close");
    assert_eq!(ui.value("dialog-text"), json!("An export to orders.csv is still running. Disconnecting stops it, and no file is left."));
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- not saved" }));
    ui.click("dialog-ok");
    ui.until("the question again", |ui| {
        ui.tag("dialog-text").is_some_and(|t| t["value"].as_str().is_some_and(|s| s.ends_with("The text of 1 query tab will be lost.")))
    });
    ui.click_when_on("dialog-cancel");
    for _ in 0..5 {
        ui.frame();
    }
    assert_eq!(transfers(&mut ui).len(), 1, "the export goes on");
    assert_eq!(ui.document()["screen"], "workspace", "still connected");
    ui.execute("export.cancel", json!({}));
}

/// A disconnect answered COMMIT whose commit fails: the engine ends the transaction before it
/// stops anything, so the export goes on, the connection stays, and the failure is said.
#[test]
fn a_commit_that_fails_on_disconnect_leaves_the_export_running() {
    let db = dbee_testkit::require_testdb!();
    let table = common::Scratch::new(db, "deferred", |n| {
        format!("CREATE TABLE scratch.{n} (id int PRIMARY KEY, parent int REFERENCES scratch.{n} (id) DEFERRABLE INITIALLY DEFERRED)")
    });
    let (mut ui, _) = exporting(db, 300);
    ui.execute("tab.newQuery", json!({ "text": format!("begin; insert into scratch.{} values (1, 99)", table.0) }));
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

/// A press with the pointer at `at`: down in one frame, up in the next, wherever it lands.
fn press_at(ui: &mut Ui, at: egui::Pos2) {
    ui.hover(at);
    let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    ui.frame_with(vec![button(true)]);
    ui.frame_with(vec![button(false)]);
}

/// A close question whose losses change under it because a job ended (the export it named
/// stopped) is asked again in place and holds its answers: a press on DISCONNECT within the hold
/// does nothing, and the same press once the hold is over answers it.
#[test]
fn a_question_changed_by_an_ended_job_takes_a_press_only_after_its_hold() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _) = exporting(db, 100);
    ui.execute("tab.newQuery", json!({ "text": "select 1 -- not saved" }));
    ui.frame();
    menu(&mut ui, "File", "connection.close");
    let before = ui.value("dialog-text");
    ui.execute("export.cancel", json!({}));
    ui.until("the question asked again in place", |ui| ui.tag("dialog-text").is_some_and(|t| t["value"] != before));
    let at = ui.drawn("dialog-ok").center();
    press_at(&mut ui, at);
    for _ in 0..3 {
        ui.frame();
    }
    assert_eq!(ui.document()["screen"], "workspace", "a press within the hold does nothing");
    assert_eq!(dialog(&mut ui), json!("confirm"), "the question still up");
    std::thread::sleep(std::time::Duration::from_millis(700));
    ui.frame();
    ui.frame();
    let at = ui.drawn("dialog-ok").center();
    press_at(&mut ui, at);
    ui.until("the connection closed", |ui| ui.document()["screen"] == "connections");
}

/// The export of `exporting` with `stop_ms`, and a transaction open on the query session holding
/// a row inserted into a scratch table of pg14 (dropped at the end): the window, the table's name
/// and the connection's name.
fn exporting_in_a_transaction(db: &dbee_testkit::TestDb, stop_ms: u64) -> (Ui, common::Scratch, String) {
    let table = common::Scratch::new(db, "ended", |n| format!("CREATE TABLE scratch.{n} (id int)"));
    let (mut ui, _) = exporting(db, stop_ms);
    ui.execute("tab.newQuery", json!({ "text": format!("begin; insert into scratch.{} values (1)", table.0) }));
    ui.execute("query.run", json!({}));
    ui.until("the transaction open", |ui| ui.document()["query"]["running"].is_null());
    ui.execute("query.setText", json!({ "text": "" }));
    ui.frame();
    let name = ui.value("status-connection").as_str().unwrap_or_default().to_owned();
    assert!(!name.is_empty(), "the connection's name");
    (ui, table, name)
}

/// The rows of scratch table `table` on pg14, as the server has them committed.
fn committed_rows(db: &dbee_testkit::TestDb, table: &common::Scratch) -> String {
    dbee_testkit::psql(pg14_server(db), &format!("SELECT count(*) FROM scratch.{}", table.0)).unwrap().trim().to_owned()
}

/// A disconnect answered COMMIT whose export outlives the engine's wait: the engine committed
/// before it stopped the export, so the one notice says it was committed, then the engine's words
/// for the connection that stayed.
#[test]
fn a_committed_disconnect_whose_export_outlives_the_wait_says_it_committed() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, table, name) = exporting_in_a_transaction(db, 30_000);
    menu(&mut ui, "File", "connection.close");
    assert_eq!(dialog(&mut ui), json!("transactionEnd"), "the transaction is the question");
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.contains("still stopping"))));
    assert_eq!(
        ui.value("notice"),
        json!(format!(
            "Committed on {name}. An export to orders.csv is still stopping, so dbee stayed connected to {name}: disconnect again once it has stopped."
        ))
    );
    assert_eq!(committed_rows(db, &table), "1", "committed");
    assert_eq!(ui.document()["screen"], "workspace", "still connected");
    ui.execute("export.cancel", json!({}));
}

/// A quit answered ROLLBACK whose export outlives the engine's wait: the transaction was rolled
/// back, and the quit goes on as the user said, so the window closes.
#[test]
fn a_quit_answered_rollback_whose_export_outlives_the_wait_still_quits() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, table, _) = exporting_in_a_transaction(db, 120_000);
    close_request(&mut ui);
    assert_eq!(dialog(&mut ui), json!("transactionEnd"), "the transaction is the question");
    ui.click("dialog-rollback");
    ui.until("the window to close", |ui| closed(ui));
    assert_eq!(committed_rows(db, &table), "0", "rolled back");
}

/// OPEN of a new database while an export of the connection runs and outlives the engine's wait:
/// the one question, then the engine's words that dbee did not open it and stayed connected, and
/// the window is still on the old database.
#[test]
fn an_open_whose_export_outlives_the_wait_stays_on_the_old_database() {
    let db = dbee_testkit::require_testdb!();
    let name = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(pg14_server(db), [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    let mut ui = on_orders(db);
    let connection = ui.value("status-connection").as_str().unwrap_or_default().to_owned();
    let path = ui.home.home.join(format!("{name}.sql"));
    std::fs::write(&path, format!("{PG_HEAD}CREATE TABLE public.parts (id integer);\n{PG_END}")).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-new");
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    ui.until("OPEN", |ui| ui.tag("notice-action").is_some_and(|a| a["value"] == "Open"));
    ui.execute("test.fakeTransfer", json!({ "ms": 60000, "stopMs": 30_000 }));
    start_export(&mut ui);
    ui.until("the export running", |ui| !transfers(ui).is_empty());
    ui.click("notice-action");
    ui.until("the question", |ui| !dialog(ui).is_null());
    ui.click("dialog-ok");
    ui.until("the notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.contains("still stopping"))));
    assert_eq!(
        ui.value("notice"),
        json!(format!(
            "An export to orders.csv is still stopping, so dbee did not open {name} and stayed connected to {connection}: open it again once it has stopped."
        ))
    );
    let tabs = ui.document()["tabs"].clone();
    let orders =
        tabs.as_array().is_some_and(|t| t.iter().any(|t| t["kind"] == "table" && t["title"].as_str().is_some_and(|s| s.ends_with("orders"))));
    assert!(orders, "still on the old database, its table tab open: {tabs}");
    assert_eq!(ui.value("status-connection"), json!(connection));
    ui.execute("export.cancel", json!({}));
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
        ui.click("dialog-into-new");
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

/// Unarmed, MariaDB (the newest): a small database of the test's own whose table takes its key
/// from a sequence, exported by Export Database… with the real `mariadb-dump`, then imported by
/// Import Database… into a new database, on a connection that names no database: the notice says
/// so and keeps the engine's warning that the column's default now reads the new database's
/// sequence; the tree shows the new database;
/// and there the default reads the new database's sequence, not the source's.
#[test]
fn a_mariadb_dump_with_a_sequence_default_imports_and_says_the_default_reads_the_new_sequence() {
    let db = dbee_testkit::require_testdb!();
    let server = db.server("mariadbnew").unwrap();
    let source = dbee_testkit::unique("m4_seq");
    let made = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{source}`"), format!("DATABASE IF EXISTS `{made}`")]);
    dbee_testkit::mysql(
        server,
        &format!(
            "CREATE DATABASE `{source}`; CREATE SEQUENCE `{source}`.seq START WITH 100; \
             CREATE TABLE `{source}`.numbered (id INT NOT NULL DEFAULT nextval(`{source}`.seq) PRIMARY KEY, v VARCHAR(8)); \
             INSERT INTO `{source}`.numbered (v) VALUES ('a'), ('b');"
        ),
    )
    .unwrap();
    let t = dbee_testkit::target(server);
    let mut ui = connected_to_target(db, &t, None, egui::vec2(1400.0, 900.0));
    database_dialog(&mut ui);
    ui.click("dialog-database");
    ui.until("DATABASE's list", |ui| ui.tag("dialog-database-0").is_some());
    let mine = (0..512).find(|i| ui.tag(&format!("dialog-database-{i}")).is_some_and(|t| t["value"] == json!(source))).expect("the source listed");
    ui.click(&format!("dialog-database-{mine}"));
    ui.until("the tool found", |ui| ui.tag("dialog-tool").is_some_and(|t| t["value"]["state"] == "found"));
    let path = ui.home.home.join("numbered.sql");
    type_file(&mut ui, &path);
    ui.click("dialog-ok");
    ui.until("the export's notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!(format!("Exported {source} to numbered.sql.")));
    ui.click("notice-close");
    ui.frame();
    import_file(&mut ui, &path);
    ui.click("dialog-into-new");
    ui.until("NAME", |ui| ui.tag("dialog-name").is_some());
    ui.focus("dialog-name");
    ui.ctrl("A");
    ui.text(&made);
    ui.frame();
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the import's notice", ended);
    assert_eq!(ui.value("notice"), json!(format!("Imported into the new database {made}.")));
    assert_eq!(ui.value("notice-warnings"), json!(["defaultsRepointed"]), "the engine's warning is on the notice");
    let line = format!("1 column default read a sequence of {source}; in {made} they read its sequence of the same name.");
    assert!(ui.texts().iter().any(|(_, g)| g.text() == line), "its words on the screen: {line}");
    ui.until("the new database in the tree", |ui| ui.tag(&format!("tree-schema-{made}")).is_some());
    drop(ui);
    let default = dbee_testkit::mysql(
        server,
        &format!(
            "SELECT column_default FROM information_schema.columns WHERE table_schema = '{made}' AND table_name = 'numbered' AND column_name = 'id'"
        ),
    )
    .unwrap();
    assert!(default.contains(made.as_str()) && !default.contains(source.as_str()), "the new database's sequence: {default}");
}

/// Unarmed, MySQL 8.0: a mysqldump file that names a second database is refused at that line in
/// the engine's words, with what to do, and no database is left behind.
#[test]
fn a_mysqldump_file_of_two_databases_is_refused_in_the_engines_words() {
    let db = dbee_testkit::require_testdb!();
    let server = db.server("mysql80").unwrap();
    let t = dbee_testkit::target(server);
    let made = dbee_testkit::unique("m4_win");
    let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS `{made}`")]);
    let mut ui = connected_to_target(db, &t, None, egui::vec2(1400.0, 900.0));
    let path = ui.home.home.join("two.sql");
    std::fs::write(
        &path,
        "-- MySQL dump 10.13  Distrib 8.0.46, for Linux (x86_64)\n--\n-- Host: 127.0.0.1    Database: shop\n\
         -- ------------------------------------------------------\n-- Server version\t8.0.46\n\n\
         /*!40101 SET NAMES utf8mb4 */;\nCREATE TABLE `parts` (`id` int NOT NULL, PRIMARY KEY (`id`));\n\
         USE `prod`;\nCREATE TABLE `more` (`id` int NOT NULL, PRIMARY KEY (`id`));\n\n-- Dump completed on 2026-12-06 06:00:00\n",
    )
    .unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-new");
    ui.until("NAME", |ui| ui.tag("dialog-name").is_some());
    ui.focus("dialog-name");
    ui.ctrl("A");
    ui.text(&made);
    ui.frame();
    ui.until("IMPORT on", |ui| enabled(ui, "dialog-ok"));
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the import's notice", ended);
    assert_eq!(
        ui.value("notice"),
        json!(
            "Line 9 of two.sql: a switch to the database prod after the file's first objects, which a dump never writes. No database was left behind. Remove that statement from the file and import it again."
        )
    );
    assert_eq!(ui.value("notice-action"), json!("Details"), "the statement is one press away");
    drop(ui);
    let left = dbee_testkit::mysql(server, &format!("SHOW DATABASES LIKE '{made}'")).unwrap();
    assert!(left.trim().is_empty(), "no database left: {left}");
}

// ---- Replace the rows of tables from a file of rows, unarmed --------------------------------

/// A file of rows as dbee writes it: three rows of `orders` (partitioned: one in each partition)
/// and `notes`, for the schema the import names.
const ROWS_FILE: &str = "-- dbee rows export (PostgreSQL)\n\
INSERT INTO \"orders\" (\"id\", \"at\", \"note\") VALUES\n  (CAST('10' AS integer), CAST('2025' AS integer), CAST('new' AS text)),\n  (CAST('11' AS integer), CAST('2026' AS integer), CAST('new' AS text));\n\
INSERT INTO \"notes\" (\"id\", \"b\") VALUES\n  (CAST('20' AS integer), CAST('new' AS text));\n\
-- dbee rows export complete\n";

/// A new database on `server` (dropped at the end) for [`ROWS_FILE`]: in `sc` the partitioned
/// `orders` with two partitions, `notes` with a user's trigger and a policy, and `kept`, which the
/// file does not name; in `sc2` the same tables, `notes` with a rule; in `sc3` the same tables,
/// `notes` referenced by `refs`.
fn rows_database(db: &'static dbee_testkit::TestDb, server: &'static dbee_testkit::Server) -> (String, dbee_testkit::DropAtEnd<'static>) {
    let name = dbee_testkit::unique("m4_rows");
    let guard = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\"")).unwrap();
    for sql in [
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.orders (id int, at int, note text) PARTITION BY RANGE (at)",
        "CREATE TABLE sc.orders_2025 PARTITION OF sc.orders FOR VALUES FROM (2025) TO (2026)",
        "CREATE TABLE sc.orders_2026 PARTITION OF sc.orders FOR VALUES FROM (2026) TO (2027)",
        "CREATE TABLE sc.notes (id int PRIMARY KEY, b text)",
        "CREATE TABLE sc.kept (id int, b text)",
        "CREATE FUNCTION sc.noop() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NULL; END$$",
        "CREATE TRIGGER audit_notes AFTER INSERT OR DELETE ON sc.notes FOR EACH ROW EXECUTE FUNCTION sc.noop()",
        "ALTER TABLE sc.notes ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own_rows ON sc.notes USING (id > 0)",
        "INSERT INTO sc.orders VALUES (1, 2025, 'old'), (2, 2026, 'old')",
        "INSERT INTO sc.notes VALUES (1, 'old')",
        "INSERT INTO sc.kept VALUES (1, 'kept')",
        "CREATE SCHEMA sc2",
        "CREATE TABLE sc2.orders (id int, at int, note text)",
        "CREATE TABLE sc2.notes (id int PRIMARY KEY, b text)",
        "CREATE RULE keep_old AS ON DELETE TO sc2.notes DO INSTEAD NOTHING",
        "INSERT INTO sc2.notes VALUES (5, 'sc2')",
        "CREATE SCHEMA sc3",
        "CREATE TABLE sc3.orders (id int, at int, note text)",
        "CREATE TABLE sc3.notes (id int PRIMARY KEY, b text)",
        "CREATE TABLE sc3.refs (id int REFERENCES sc3.notes (id))",
        "INSERT INTO sc3.notes VALUES (7, 'sc3')",
        "INSERT INTO sc3.refs VALUES (7)",
    ] {
        sql_on(db, server, &name, sql);
    }
    (name, guard)
}

/// The rows of every table of [`rows_database`], one line each, read on the server.
fn every_table(db: &dbee_testkit::TestDb, server: &dbee_testkit::Server, name: &str) -> Vec<String> {
    let tables = ["sc.orders_2025", "sc.orders_2026", "sc.notes", "sc.kept", "sc2.orders", "sc2.notes", "sc3.orders", "sc3.notes", "sc3.refs"];
    tables
        .iter()
        .map(|t| format!("{t}: {}", sql_on(db, server, name, &format!("SELECT coalesce(string_agg(x::text, ' ' ORDER BY x::text), '') FROM {t} x"))))
        .collect()
}

/// SCHEMA's list opened and `schema` picked from it.
fn choose_schema(ui: &mut Ui, schema: &str) {
    ui.click("dialog-schema");
    ui.frame();
    let item = (0..50).map(|i| format!("dialog-schema-{i}")).find(|id| ui.tag(id).is_some_and(|t| t["value"] == schema));
    ui.click(&item.unwrap_or_else(|| panic!("`{schema}` in SCHEMA's list")));
    ui.frame();
}

/// Unarmed on pg14 and the newest PostgreSQL: a file of rows into the open database. REPLACE
/// shows SCHEMA on the connection's schema; picked, `sc` is asked of the engine, and every
/// relation whose rows go (the partitions too), the user's trigger and the policy are on the
/// screen before REPLACE is on. REPLACE: the notice counts them, the tables hold the file's rows,
/// and every other table is as it was.
#[test]
fn a_rows_replace_lists_what_it_deletes_then_replaces_only_that() {
    let db = dbee_testkit::require_testdb!();
    for server in ["pg14", "pgnew"] {
        let server = db.server(server).unwrap();
        let (name, _drop) = rows_database(db, server);
        let before = every_table(db, server, &name);
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(1400.0, 900.0));
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        let facts = ui.value("dialog-file-facts");
        assert!(facts.as_str().is_some_and(|f| f.ends_with("Data only.")), "{}: {facts}", server.name);
        ui.click("dialog-into-replace");
        ui.until("SCHEMA", |ui| ui.tag("dialog-schema").is_some());
        assert_eq!(ui.value("dialog-schema"), json!("public"), "{}: the connection's schema first", server.name);
        choose_schema(&mut ui, "sc");
        let all = json!(["sc.notes", "sc.orders", "sc.orders_2025", "sc.orders_2026"]);
        ui.until("the relations of sc", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == all));
        assert_eq!(
            ui.value("dialog-replace-sentence"),
            json!("Deletes every row of these 4 tables in sc and fills them from the file. Their structure stays.")
        );
        assert_eq!(ui.value("dialog-replace-triggers"), json!("These run for every row deleted and added: audit_notes on sc.notes."));
        assert_eq!(
            ui.value("dialog-replace-policies"),
            json!("Row security is off for the import, so these policies don't apply: own_rows on sc.notes.")
        );
        replace_comes_on(&mut ui);
        ui.click("dialog-ok");
        let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
        ui.until("the replace's notice", ended);
        assert_eq!(ui.value("notice"), json!("Replaced the rows of 4 tables in sc from rows.sql: 3 rows."), "{}", server.name);
        drop(ui);
        let mut want = before.clone();
        want[0] = "sc.orders_2025: (10,2025,new)".into();
        want[1] = "sc.orders_2026: (11,2026,new)".into();
        want[2] = "sc.notes: (20,new)".into();
        assert_eq!(every_table(db, server, &name), want, "{}: the file's rows, and every other table as it was", server.name);
    }
}

/// Unarmed on pg14 and the newest PostgreSQL: SCHEMA changed asks the engine again; a rule on a
/// table whose rows go turns REPLACE off with the rule's sentence; a key from a table outside the
/// file turns it off with the key's sentence in the import's words and what to do, and no table
/// changed.
#[test]
fn a_rule_or_an_outside_key_stops_a_rows_replace_in_the_dialog() {
    let db = dbee_testkit::require_testdb!();
    for server in ["pg14", "pgnew"] {
        let server = db.server(server).unwrap();
        let (name, _drop) = rows_database(db, server);
        let before = every_table(db, server, &name);
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(1400.0, 900.0));
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        ui.until("SCHEMA", |ui| ui.tag("dialog-schema").is_some());
        choose_schema(&mut ui, "sc2");
        ui.until("the rule", |ui| ui.tag("dialog-replace-rule").is_some());
        assert_eq!(
            ui.value("dialog-replace-rule"),
            json!("A rule on sc2.notes (keep_old) changes what a delete does, so dbee won't replace it."),
            "{}",
            server.name
        );
        assert_eq!(ui.value("dialog-rows-of"), json!(["sc2.notes", "sc2.orders"]));
        ui.frame();
        assert!(!enabled(&mut ui, "dialog-ok"), "{}: REPLACE off for a rule", server.name);
        choose_schema(&mut ui, "sc3");
        ui.until("the relations of sc3", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == json!(["sc3.notes", "sc3.orders"])));
        assert!(ui.tag("dialog-replace-rule").is_none(), "{}: no rule in sc3", server.name);
        ui.until("the outside key", |ui| ui.tag("dialog-replace-keys").is_some());
        assert_eq!(
            ui.value("dialog-replace-keys"),
            json!(
                "The foreign key sc3.refs.refs_id_fkey references sc3.notes, whose rows the file replaces: a file of rows replaces only tables no other table references."
            ),
            "{}",
            server.name
        );
        assert!(ui.tag("dialog-replace-kept").is_none(), "{}: no word of keys kept beside it", server.name);
        ui.frame();
        assert!(!enabled(&mut ui, "dialog-ok"), "{}: REPLACE off for an outside key", server.name);
        assert_eq!(ui.value("dialog-schema"), json!("sc3"), "{}: as it was", server.name);
        drop(ui);
        assert_eq!(every_table(db, server, &name), before, "{}: no table changed", server.name);
    }
}

/// Unarmed on pg14, at both sizes: REPLACE on for `public`'s 42 relations; a partition is added to
/// `public.orders`; SCHEMA `other` is picked and `public` again before `other`'s answer. In no
/// frame is REPLACE on unless SCHEMA shows `public` and the list is `public`'s new one (43); SCHEMA
/// never moves by itself; pressed in the first frame it is on, the replace goes to `public`, and
/// `other`, whose tables the file also fills, keeps its rows.
#[test]
fn a_schema_picked_back_waits_for_its_own_new_answer() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    for size in SIZES {
        let at = format!("{size:?}");
        let (name, _drop) = wide_database(db, server);
        sql_on(db, server, &name, "INSERT INTO other.notes VALUES (1, 'kept')");
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        replace_on_only_for(&mut ui, size, &wide_rows_of(), &at);
        sql_on(db, server, &name, "CREATE TABLE public.orders_2040 PARTITION OF public.orders FOR VALUES FROM (2040) TO (2041)");
        let mut now = wide_rows_of();
        if let Some(all) = now.as_array_mut() {
            all.push(json!("public.orders_2040"));
        }
        choose_schema(&mut ui, "other");
        choose_schema(&mut ui, "public");
        let mut pressed = false;
        for f in 0..600 {
            assert_eq!(ui.value("dialog-schema"), json!("public"), "{at} frame {f}: SCHEMA is the user's pick");
            if enabled(&mut ui, "dialog-ok") {
                assert_eq!(ui.value("dialog-rows-of"), now, "{at} frame {f}: REPLACE on only for public's new list");
                ui.click("dialog-ok");
                pressed = true;
                break;
            }
            // Every part, and every row of the new list of 43 (longer than its frame at both
            // sizes), must have been in view: page down to them, in the tall window once the line
            // under the buttons says to.
            if f % 5 == 4 && (size.y <= 500.0 || ui.tag("dialog-note").is_some()) {
                ui.key("PageDown");
            }
            ui.frame();
        }
        assert!(pressed, "{at}: REPLACE on once public's new list was seen");
        ui.until("the replace's notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Replaced"))));
        assert_eq!(ui.value("notice"), json!("Replaced the rows of 43 tables in public from rows.sql: 3 rows."), "{at}");
        drop(ui);
        assert_eq!(sql_on(db, server, &name, "SELECT string_agg(id || ' ' || b, ',') FROM other.notes").trim(), "1 kept", "{at}: other as it was");
    }
}

/// Unarmed on pg14: a replace refused before anything changed (the file sets a sequence `sc3` does
/// not have, which only the import checks) brings the dialog back with the refusal, and the
/// database may have changed since the list was read: the dialog reads the file again, REPLACE is
/// off from the frame the dialog is back until that new answer's list has been brought into view
/// and seen, at 1400 × 900 and at 640 × 420, and the refusal stays.
#[test]
fn a_refused_replace_reads_again_before_replace_is_on() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    for size in SIZES {
        let at = format!("{size:?}");
        let (name, _drop) = rows_database(db, server);
        // No key onto sc3.notes: the inspection refuses nothing.
        sql_on(db, server, &name, "DROP TABLE sc3.refs");
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        let sets = "SELECT pg_catalog.setval('sc3.gone_seq', 1, true);\n-- dbee rows export complete";
        std::fs::write(&path, ROWS_FILE.replace("-- dbee rows export complete", sets)).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        ui.until("SCHEMA", |ui| ui.tag("dialog-schema").is_some());
        choose_schema(&mut ui, "sc3");
        ui.until("the relations of sc3", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == json!(["sc3.notes", "sc3.orders"])));
        replace_comes_on(&mut ui);
        ui.click("dialog-ok");
        ui.until("the refusal in the dialog", |ui| ui.tag("dialog-refusal").is_some());
        let refusal = ui.value("dialog-refusal");
        assert!(refusal.as_str().is_some_and(|r| r.contains("sc3.gone_seq")), "{at}: the engine's words: {refusal}");
        assert!(!enabled(&mut ui, "dialog-ok"), "{at}: REPLACE off in the frame the dialog is back");
        // On again only once the list read again has been whole in view, without a scroll by hand.
        replace_on_only_for(&mut ui, size, &json!(["sc3.notes", "sc3.orders"]), &at);
        assert_eq!(ui.value("dialog-schema"), json!("sc3"), "{at}");
        assert!(ui.tag("dialog-refusal").is_some(), "{at}: the refusal stays");
    }
}

/// Unarmed on pg14: the replace carries the token of the list the user saw. A partition added to
/// `public.orders` after REPLACE turned on: the press is refused before anything changed, the
/// dialog comes back saying the database changed and what is new, reads the file again, brings
/// the new list (43) into view, at 1400 × 900 and at 640 × 420, and REPLACE waits for it; pressed
/// then, the replace goes through.
#[test]
fn a_replace_of_a_database_changed_since_its_list_was_seen_comes_back_to_the_dialog() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    for size in SIZES {
        let at = format!("{size:?}");
        let (name, _drop) = wide_database(db, server);
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        replace_on_only_for(&mut ui, size, &wide_rows_of(), &format!("{at}, before"));
        sql_on(db, server, &name, "CREATE TABLE public.orders_2040 PARTITION OF public.orders FOR VALUES FROM (2040) TO (2041)");
        ui.click("dialog-ok");
        ui.until("the refusal in the dialog", |ui| ui.tag("dialog-refusal").is_some());
        let what = ui.value("dialog-refusal-what-to-do");
        assert!(
            what.as_str().is_some_and(|w| w.starts_with("New since it was read: table public.orders_2040.")
                && w.ends_with("REPLACE waits until you have seen what it now replaces.")),
            "{at}: {what}"
        );
        assert!(!enabled(&mut ui, "dialog-ok"), "{at}: REPLACE off in the frame the dialog is back");
        let mut now = wide_rows_of();
        if let Some(all) = now.as_array_mut() {
            all.push(json!("public.orders_2040"));
        }
        replace_on_only_for(&mut ui, size, &now, &format!("{at}, after"));
        ui.click("dialog-ok");
        ui.until("the replace's notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Replaced"))));
        assert_eq!(ui.value("notice"), json!("Replaced the rows of 43 tables in public from rows.sql: 3 rows."), "{at}");
    }
}

/// Unarmed on pg14: a whole dump made with `--clean` replacing the open database of the test's
/// own. REPLACE shows the whole replace's confirmation (no ROWS DELETED list, no SCHEMA): the
/// sentence and what is dropped and made again, from the engine's answer; pressed, the
/// replace runs and the table holds the file's rows.
#[test]
fn a_whole_clean_dump_replaces_the_open_database_through_its_own_confirmation() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let name = dbee_testkit::unique("m4_whole");
    let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\"")).unwrap();
    sql_on(db, server, &name, "CREATE TABLE public.parts (id integer, label text)");
    sql_on(db, server, &name, "INSERT INTO public.parts VALUES (9, 'old')");
    let size = egui::vec2(1400.0, 900.0);
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
    let path = ui.home.home.join("whole.sql");
    let body = "DROP TABLE public.parts;\nCREATE TABLE public.parts (id integer, label text);\nCOPY public.parts (id, label) FROM stdin;\n1\tbolt\n2\tnut\n\\.\n";
    std::fs::write(&path, format!("{PG_HEAD}{body}{PG_END}")).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    ui.until("the engine's answer", |ui| ui.tag("dialog-replace-again").is_some() || ui.tag("dialog-rows-of").is_some());
    assert!(ui.tag("dialog-rows-of").is_none() && ui.tag("dialog-schema").is_none(), "not a replace of rows");
    assert_eq!(ui.value("dialog-replace-again"), json!("Dropped and made again from the file, with their rows: public.parts."));
    replace_comes_on(&mut ui);
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the replace's notice", ended);
    let said = ui.value("notice");
    let head = format!("Replaced {name} from whole.sql: ");
    assert!(said.as_str().is_some_and(|s| s.starts_with(&head) && s.contains("dropped and made again")), "{said}");
    drop(ui);
    assert_eq!(sql_on(db, server, &name, "SELECT string_agg(id || ' ' || label, ',' ORDER BY id) FROM public.parts").trim(), "1 bolt,2 nut");
}

/// Unarmed on pg14: a trigger, a rule and a policy made on a table after its dump was taken are
/// named in the whole replace's confirmation, with the sentence that only what the file makes is
/// there after the replace; REPLACE waits until they have been in view, and pressed, it runs.
#[test]
fn a_whole_replace_names_the_triggers_rules_and_policies_on_its_tables() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let name = dbee_testkit::unique("m4_whole");
    let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\"")).unwrap();
    sql_on(db, server, &name, "CREATE TABLE public.parts (id integer, label text)");
    sql_on(db, server, &name, "CREATE FUNCTION public.stamp() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$");
    sql_on(db, server, &name, "CREATE TRIGGER parts_stamp BEFORE INSERT ON public.parts FOR EACH ROW EXECUTE FUNCTION public.stamp()");
    sql_on(db, server, &name, "CREATE RULE parts_keep AS ON DELETE TO public.parts DO INSTEAD NOTHING");
    sql_on(db, server, &name, "CREATE POLICY parts_seen ON public.parts USING (true)");
    let size = egui::vec2(1400.0, 900.0);
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
    let path = ui.home.home.join("whole.sql");
    let body = "DROP TABLE public.parts;\nCREATE TABLE public.parts (id integer, label text);\n";
    std::fs::write(&path, format!("{PG_HEAD}{body}{PG_END}")).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    ui.until("the engine's answer", |ui| ui.tag("dialog-replace-again").is_some());
    assert_eq!(ui.value("dialog-replace-on-now"), json!("On these tables now. After the replace only what the file makes is there:"));
    assert_eq!(ui.value("dialog-replace-triggers"), json!("Triggers: parts_stamp on public.parts."));
    assert_eq!(ui.value("dialog-replace-rules"), json!("Rules: parts_keep on public.parts."));
    assert_eq!(ui.value("dialog-replace-policies"), json!("Policies: parts_seen on public.parts."));
    replace_comes_on(&mut ui);
    let policies = rect(&mut ui, "dialog-replace-policies");
    assert!(policies.top() >= 0.0 && policies.bottom() <= size.y, "the last line in view: {policies:?}");
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the replace's notice", ended);
    let said = ui.value("notice");
    let head = format!("Replaced {name} from whole.sql: ");
    assert!(said.as_str().is_some_and(|s| s.starts_with(&head) && s.contains("dropped and made again")), "{said}");
}

/// Unarmed, at 640 × 420: once the engine has answered for the schema picked, the sentence and
/// the list of what goes come into view, so REPLACE turns on without a scroll by hand; the box
/// for owners, which a replace of rows does not use, is not drawn.
#[test]
fn a_rows_replace_brings_its_list_into_view_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = rows_database(db, server);
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(640.0, 420.0));
    let path = ui.home.home.join("rows.sql");
    std::fs::write(&path, ROWS_FILE).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    ui.until("SCHEMA", |ui| ui.tag("dialog-schema").is_some());
    choose_schema(&mut ui, "sc");
    ui.until("the relations of sc", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"].as_array().is_some_and(|a| a.len() == 4)));
    for _ in 0..5 {
        ui.frame();
    }
    let list = rect(&mut ui, "dialog-rows-of");
    assert!(list.top() >= 0.0 && list.bottom() <= 420.0, "the list in view: {list:?}");
    // Every line under the list counts, as the list does: REPLACE is off until each has been in view.
    let (kept, ok) = (rect(&mut ui, "dialog-replace-kept"), rect(&mut ui, "dialog-ok"));
    let kept_seen = kept.height() >= 15.0 && kept.bottom() <= ok.top() - 20.0;
    assert!(kept_seen || !enabled(&mut ui, "dialog-ok"), "REPLACE off while the line under the list has not been in view: {kept:?}");
    let mut pages = 0;
    while !enabled(&mut ui, "dialog-ok") && pages < 10 {
        press(&mut ui, "PageDown");
        pages += 1;
    }
    assert!(enabled(&mut ui, "dialog-ok"), "REPLACE on once every part has been in view ({pages} pages)");
    assert!(ui.tag("dialog-keep-owners").is_none(), "no owners for rows");
}

/// A new database on pg14 (dropped at the end) for [`ROWS_FILE`]: in `public`, the connection's
/// schema, `orders` with 40 partitions and `notes` (42 relations whose rows go); in `other`,
/// `orders` and `notes` unpartitioned (2).
fn wide_database(db: &'static dbee_testkit::TestDb, server: &'static dbee_testkit::Server) -> (String, dbee_testkit::DropAtEnd<'static>) {
    let name = dbee_testkit::unique("m4_rows");
    let guard = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\"")).unwrap();
    sql_on(db, server, &name, "CREATE TABLE public.orders (id int, at int, note text) PARTITION BY RANGE (at)");
    for year in 2000..2040 {
        sql_on(
            db,
            server,
            &name,
            &format!("CREATE TABLE public.orders_{year} PARTITION OF public.orders FOR VALUES FROM ({year}) TO ({})", year + 1),
        );
    }
    for sql in [
        "CREATE TABLE public.notes (id int PRIMARY KEY, b text)",
        "CREATE SCHEMA other",
        "CREATE TABLE other.orders (id int, at int, note text)",
        "CREATE TABLE other.notes (id int PRIMARY KEY, b text)",
    ] {
        sql_on(db, server, &name, sql);
    }
    (name, guard)
}

/// The 42 relations of [`wide_database`]'s `public` whose rows [`ROWS_FILE`] replaces.
fn wide_rows_of() -> Json {
    let mut all = vec!["public.notes".to_owned(), "public.orders".to_owned()];
    all.extend((2000..2040).map(|y| format!("public.orders_{y}")));
    json!(all)
}

/// Frames until REPLACE is on, paging down while the line under the buttons says to; in every
/// frame it is on, ROWS DELETED lists exactly `want` and lies whole inside the window.
fn replace_on_only_for(ui: &mut Ui, size: egui::Vec2, want: &Json, at: &str) {
    // Pages down to the body's end, then up, as a user who reads the line does: a refusal that
    // came back with the dialog may have left the sentence above the view.
    let mut key = "PageDown";
    let mut was: Option<(Json, Option<Json>)> = None;
    // The last row of ROWS DELETED that has been whole in its view, for the list on the screen.
    let mut furthest: Option<(Json, u64)> = None;
    ui.until(&format!("REPLACE on ({at})"), |ui| {
        let on = enabled(ui, "dialog-ok");
        if let (Some(list), Some((_, last))) = (ui.tag("dialog-rows-of"), rows_in_view(ui)) {
            let before = furthest.take().filter(|(l, _)| *l == list["value"]).map_or(0, |(_, n)| n);
            furthest = Some((list["value"].clone(), before.max(last)));
        }
        if on {
            let list = ui.tag("dialog-rows-of").unwrap_or_else(|| panic!("{at}: REPLACE on without ROWS DELETED"));
            assert_eq!(&list["value"], want, "{at}: REPLACE on for another list");
            if size.y > 500.0 {
                let r = rect(ui, "dialog-rows-of");
                assert!(r.top() >= 0.0 && r.bottom() <= size.y, "{at}: REPLACE on with the list out of view: {r:?}");
            }
            if let Some((_, last)) = &furthest {
                let n = want.as_array().map_or(0, Vec::len) as u64;
                assert_eq!(last + 1, n.max(1), "{at}: REPLACE on before the list's last row was in its view");
            }
        } else if ui.tag("dialog-note").is_some() {
            // The line under the buttons says to scroll through what is replaced. Page Down
            // steps through ROWS DELETED too, which leaves the sentence where it is.
            let now = ui.tag("dialog-replace-sentence").map(|t| (t["rect"].clone(), ui.tag("dialog-rows-of-view").map(|v| v["value"].clone())));
            if was.is_some() && now == was {
                key = if key == "PageDown" { "PageUp" } else { "PageDown" };
            }
            was = now;
            ui.key(key);
        }
        on
    });
}

/// The first and the last row of ROWS DELETED whole in its view in the last frame, as the window
/// tags them; `None` while the list is not drawn.
fn rows_in_view(ui: &mut Ui) -> Option<(u64, u64)> {
    let v = ui.tag("dialog-rows-of-view")?["value"].clone();
    Some((v["first"].as_u64()?, v["last"].as_u64()?))
}

const SIZES: [egui::Vec2; 2] = [egui::vec2(1400.0, 900.0), egui::vec2(640.0, 420.0)];

/// Unarmed on pg14, at 1280 × 800 and at 640 × 420: ROWS DELETED with 42 relations, longer than
/// its frame, counts as read only once every row has been whole in its view for this answer. The
/// sentence, the frame and the kept line each whole in view, the body wheeled down and up off the
/// list, leave REPLACE off with the line that says to scroll; the list wheeled to its last row
/// turns it on.
#[test]
fn a_rows_replace_list_longer_than_its_frame_is_read_only_to_its_last_row() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    let all = wide_rows_of();
    let n = all.as_array().map_or(0, Vec::len) as u64;
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        ui.until("the relations of public", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == all));
        for id in ["dialog-replace-sentence", "dialog-rows-of", "dialog-replace-kept"] {
            whole_in_view(&mut ui, id);
        }
        for dy in std::iter::repeat_n(-40.0, 15).chain(std::iter::repeat_n(40.0, 15)) {
            wheel(&mut ui, dy);
        }
        whole_in_view(&mut ui, "dialog-rows-of");
        for _ in 0..3 {
            ui.frame();
        }
        assert!(!enabled(&mut ui, "dialog-ok"), "{size:?}: REPLACE on while most of ROWS DELETED was never in view");
        assert!(ui.tag("dialog-note").is_some(), "{size:?}: REPLACE off without the line that says to scroll");
        // The wheel over the list, a row at a time, to its end.
        let mut furthest = 0;
        let mut on = false;
        for _ in 0..200 {
            wheel_list(&mut ui);
            // Both read from one drawn frame: egui spreads a wheel turn over the frames after
            // it, so the list may move on between two reads.
            let i = ui.inspect();
            if let Some(last) = tag_in(&i, "dialog-rows-of-view").and_then(|t| t["value"]["last"].as_u64()) {
                furthest = furthest.max(last);
            }
            on = tag_in(&i, "dialog-ok").is_some_and(|t| t.get("enabled") != Some(&json!(false)));
            if on {
                break;
            }
        }
        assert!(on, "{size:?}: REPLACE still off with ROWS DELETED wheeled to its end");
        assert_eq!(furthest + 1, n, "{size:?}: REPLACE on before the last row of ROWS DELETED was in its view");
    }
}

/// Unarmed on pg14 at 1280 × 800: ROWS DELETED wheeled to its end beside SCHEMA's list, open over
/// the body, counts no row as seen, as rows pass under the open list: REPLACE stays off, also
/// once the list is closed, and the line under the buttons says to scroll; the rows wheeled
/// through again with nothing open turn it on.
#[test]
fn rows_wheeled_past_while_a_list_is_open_over_the_body_are_not_seen() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    let all = wide_rows_of();
    let n = all.as_array().map_or(0, Vec::len) as u64;
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(1280.0, 800.0));
    let path = ui.home.home.join("rows.sql");
    std::fs::write(&path, ROWS_FILE).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    ui.until("the relations of public", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == all));
    for id in ["dialog-replace-sentence", "dialog-rows-of", "dialog-replace-kept"] {
        whole_in_view(&mut ui, id);
    }
    ui.click("dialog-schema");
    ui.frame();
    let mut open = egui::Rect::NOTHING;
    let mut shown = None;
    for i in 0..50 {
        let id = format!("dialog-schema-{i}");
        if let Some(t) = ui.tag(&id) {
            if t["value"] == json!("public") {
                shown = Some(id.clone());
            }
            open = open.union(rect(&mut ui, &id));
        }
    }
    let shown = shown.unwrap_or_else(|| panic!("`public` in SCHEMA's open list"));
    // A point of ROWS DELETED beside the open list, its frame's margin left out.
    let list = rect(&mut ui, "dialog-rows-of");
    let over = open.expand(12.0);
    let corners =
        [list.right_bottom() + egui::vec2(-12.0, -4.0), list.left_bottom() + egui::vec2(12.0, -4.0), list.right_top() + egui::vec2(-12.0, 4.0)];
    let beside = corners.into_iter().find(|p| !over.contains(*p)).unwrap_or_else(|| panic!("ROWS DELETED {list:?} all under the open list {over:?}"));
    let turn = |ui: &mut Ui, dy: f32| {
        ui.hover(beside);
        ui.frame_with(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }]);
    };
    let row = dbee_ui_egui::theme::size::CHECK_LIST_ROW_H;
    let mut furthest = 0;
    for _ in 0..200 {
        turn(&mut ui, -row);
        // Read from one drawn frame: egui spreads a wheel turn over the frames after it.
        let i = ui.inspect();
        if let Some(last) = tag_in(&i, "dialog-rows-of-view").and_then(|t| t["value"]["last"].as_u64()) {
            furthest = furthest.max(last);
        }
        if furthest + 1 == n {
            break;
        }
    }
    assert_eq!(furthest + 1, n, "ROWS DELETED wheeled to its last row beside SCHEMA's open list");
    assert!(ui.tag(&shown).is_some(), "SCHEMA's list still open");
    assert!(!enabled(&mut ui, "dialog-ok"), "REPLACE on for rows that passed while a list was open over the body");
    ui.click(&shown);
    for _ in 0..3 {
        ui.frame();
    }
    assert!(ui.tag(&shown).is_none(), "SCHEMA's list closed");
    assert!(!enabled(&mut ui, "dialog-ok"), "REPLACE on, the list closed, for rows that passed only under it");
    assert_eq!(ui.tag("dialog-note").map(|n| n["value"].clone()), Some(json!("Scroll through what is replaced first.")), "the line says why");
    let mut on = false;
    for _ in 0..200 {
        turn(&mut ui, row);
        let i = ui.inspect();
        on = tag_in(&i, "dialog-ok").is_some_and(|t| t.get("enabled") != Some(&json!(false)));
        if on {
            break;
        }
    }
    assert!(on, "REPLACE still off with ROWS DELETED wheeled through with nothing open");
}

/// Unarmed on pg14: a list of what goes that is longer than its frame (42 relations) shows half
/// of the row after its last whole one, at 1400 × 900 (6 rows) and at 640 × 420 (3 rows); Page
/// Down alone steps into the list and through it, and REPLACE turns on only once its last row has
/// been whole in its view.
#[test]
fn a_long_rows_replace_list_shows_that_it_goes_on() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    let row = dbee_ui_egui::theme::size::ROW_H;
    for (size, rows) in SIZES.into_iter().zip([6.5, 3.5]) {
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        ui.until("the relations of public", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == wide_rows_of()));
        // Measured once the list's frame is whole in the body's view: a list cut by the view's
        // edge would measure short.
        let list = whole_in_view(&mut ui, "dialog-rows-of");
        assert_eq!(list.height(), rows * row + 2.0, "{size:?}: {rows} rows show: {list:?}");
        replace_on_only_for(&mut ui, size, &wide_rows_of(), &format!("{size:?}"));
    }
}

/// The view of the dialog's body: its scrolling rect when it scrolls, else the window.
fn body_view(ui: &mut Ui) -> egui::Rect {
    let n = |r: &Json, i: usize| r[i].as_f64().unwrap_or_default() as f32;
    match ui.tag("dialog-body").and_then(|t| t.get("rect").cloned()) {
        Some(r) => egui::Rect::from_min_size(egui::pos2(n(&r, 0), n(&r, 1)), egui::vec2(n(&r, 2), n(&r, 3))),
        None => egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10_000.0, 10_000.0)),
    }
}

/// One wheel turn of `dy` points over the dialog's body (down is negative), off the ROWS DELETED
/// list, which scrolls by itself.
fn wheel(ui: &mut Ui, dy: f32) {
    let view = body_view(ui);
    let mut at = view.center();
    if let Some(list) = ui.tag("dialog-rows-of").filter(|t| t.get("visible") != Some(&json!(false))).map(|_| rect(ui, "dialog-rows-of"))
        && list.contains(at)
    {
        at.y = if list.top() - view.top() > view.bottom() - list.bottom() { view.top() + 3.0 } else { view.bottom() - 3.0 };
    }
    ui.hover(at);
    ui.frame_with(vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, dy),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    }]);
}

/// One wheel turn of a row down over the ROWS DELETED list.
fn wheel_list(ui: &mut Ui) {
    let at = rect(ui, "dialog-rows-of").center();
    ui.hover(at);
    ui.frame_with(vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -dbee_ui_egui::theme::size::CHECK_LIST_ROW_H),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    }]);
}

/// The rect of `id` once it lies whole in the body's view, the body wheeled towards it a little at a time.
fn whole_in_view(ui: &mut Ui, id: &str) -> egui::Rect {
    for _ in 0..80 {
        // Read from one drawn frame.
        let i = ui.inspect();
        let at = |id: &str| {
            tag_in(&i, id).and_then(|t| t.get("rect").cloned()).map(|r| {
                let n = |k: usize| r[k].as_f64().unwrap_or_default() as f32;
                egui::Rect::from_min_size(egui::pos2(n(0), n(1)), egui::vec2(n(2), n(3)))
            })
        };
        // A row of a list below the view may not be listed at all.
        let Some(r) = at(id) else {
            wheel(ui, -40.0);
            continue;
        };
        let view = at("dialog-body").unwrap_or(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10_000.0, 10_000.0)));
        let visible = tag_in(&i, id).is_some_and(|t| t.get("visible") != Some(&json!(false)));
        // A part in view is listed cut to the view, ending on its edge: whole only when it ends
        // short of both edges, by any amount (the last line of the body may end 0.4 short of
        // it, all the body can scroll).
        if visible && r.height() > 0.0 && r.top() > view.top() + 0.01 && r.bottom() < view.bottom() - 0.01 {
            return r;
        }
        let down = r.center().y > view.center().y;
        wheel(ui, if down { -12.0 } else { 12.0 });
    }
    let i = ui.inspect();
    let said = |id: &str| tag_in(&i, id).map(|t| (t.get("rect").cloned(), t.get("visible").cloned()));
    panic!("{id} never whole in the body's view: {:?} in the body {:?}; ROWS DELETED {:?}", said(id), said("dialog-body"), said("dialog-rows-of"))
}

/// The top of `id` as drawn: where it is when out of view, the part in view else.
fn top_of(ui: &mut Ui, id: &str) -> f32 {
    rect(ui, id).top()
}

/// Unarmed on pg14, at 640 × 420: the confirmation of a rows replace is taller than the body's
/// view, so the view is put at its sentence once; a user who wheels away at once, from the frame
/// REPLACE is chosen on, is never pulled back, and REPLACE comes on once every part, and every
/// row of ROWS DELETED, has been whole in view, in the order the user scrolled through them.
#[test]
fn a_rows_replace_scrolled_away_at_once_stays_where_the_user_put_it() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    let size = egui::vec2(640.0, 420.0);
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
    let path = ui.home.home.join("rows.sql");
    std::fs::write(&path, ROWS_FILE).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    // A wheel turn down in every frame from the choice on, until some frames after the answer.
    let mut after = None;
    let mut last: Option<f32> = None;
    for f in 0..400 {
        wheel(&mut ui, -20.0);
        if ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == wide_rows_of()) {
            let at = after.get_or_insert(f);
            if f >= *at + 8 {
                break;
            }
        }
        if let Some(top) = ui.tag("dialog-replace-sentence").map(|_| top_of(&mut ui, "dialog-replace-sentence")) {
            if let Some(was) = last {
                assert!(top <= was + 0.5, "frame {f}: the view moved back up by itself: the sentence from {was} to {top}");
            }
            last = Some(top);
        }
    }
    assert!(after.is_some(), "the answer for public");
    let kept_at = top_of(&mut ui, "dialog-replace-kept");
    for f in 0..20 {
        ui.frame();
        assert_eq!(top_of(&mut ui, "dialog-replace-kept"), kept_at, "still frame {f}: the view stays where the user put it");
    }
    // Back up to the sentence, then down a notch at a time, and ROWS DELETED a row at a time
    // while its frame is whole in view: on once each part and each row has been whole in view.
    for _ in 0..20 {
        wheel(&mut ui, 120.0);
    }
    let mut on = false;
    for _ in 0..300 {
        if enabled(&mut ui, "dialog-ok") {
            on = true;
            break;
        }
        let view = body_view(&mut ui);
        let list = rect(&mut ui, "dialog-rows-of");
        if view.contains_rect(list) && rows_in_view(&mut ui).is_some_and(|(_, last)| last + 1 < wide_rows_of().as_array().map_or(0, Vec::len) as u64)
        {
            wheel_list(&mut ui);
        } else {
            wheel(&mut ui, -15.0);
        }
    }
    assert!(on, "REPLACE on once every part has been whole in view");
}

/// Unarmed on pg14, at 640 × 420: with the keyboard in FILE, Page Down pages through a rows
/// replace's confirmation a part at a time, as it does from the body: FILE keeps the keyboard and
/// its path, the file is not read again, and REPLACE comes on by Page Down alone.
#[test]
fn page_down_in_file_pages_the_confirmation_and_leaves_file_as_it_was() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(640.0, 420.0));
    let path = ui.home.home.join("rows.sql");
    std::fs::write(&path, ROWS_FILE).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    ui.until("the relations of public", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == wide_rows_of()));
    for _ in 0..12 {
        ui.frame();
    }
    // Back up to FILE at the top of the body, and the keyboard into it.
    for _ in 0..20 {
        wheel(&mut ui, 120.0);
    }
    ui.focus("dialog-file");
    let (file, facts) = (ui.value("dialog-file"), ui.value("dialog-file-facts"));
    let mut pages = 0;
    // ROWS DELETED shows 3 of its 42 rows at a time, and is paged through too.
    while !enabled(&mut ui, "dialog-ok") && pages < 40 {
        assert_eq!(press(&mut ui, "PageDown"), "dialog-file", "page {pages}: FILE keeps the keyboard");
        assert_eq!(ui.value("dialog-file"), file, "page {pages}: FILE's path as it was");
        pages += 1;
    }
    assert!(enabled(&mut ui, "dialog-ok"), "REPLACE on by Page Down alone from FILE ({pages} pages)");
    assert_eq!(ui.value("dialog-file-facts"), facts, "the file not read again");
}

/// Unarmed on pg14, at 1400 × 900 and 640 × 420: once a rows replace's answer is on the screen
/// and nobody acts, the view settles within the frames it may take to put the sentence in view
/// and then stays still, and the line under the buttons changes at most once (it never flickers).
#[test]
fn a_rows_replace_left_alone_settles_without_jitter() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    for size in SIZES {
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        let (mut tops, mut notes, mut after) = (Vec::new(), Vec::new(), None);
        for f in 0..400 {
            ui.frame();
            if after.is_none() && ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == wide_rows_of()) {
                after = Some(f);
            }
            if let Some(at) = after {
                tops.push(top_of(&mut ui, "dialog-replace-sentence"));
                notes.push(ui.tag("dialog-note").is_some());
                if f >= at + 40 {
                    break;
                }
            }
        }
        assert!(after.is_some(), "{size:?}: the answer for public");
        assert!(tops[14..].iter().all(|t| *t == tops[14]), "{size:?}: the view still after it settled: {tops:?}");
        let changes = notes.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(changes <= 1, "{size:?}: the line under the buttons flickers: {notes:?}");
    }
}

/// The command line of `pg_dump` for `server`: the server's own major on pg14, else the newest
/// installed, as the import reads it.
fn pg_dump(db: &dbee_testkit::TestDb, server: &dbee_testkit::Server, name: &str, path: &std::path::Path, extra: &[&str]) {
    let major = if server.name == "pg14" {
        "14".to_owned()
    } else {
        let mut v: Vec<u32> = std::fs::read_dir("/usr/lib/postgresql").unwrap().filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect();
        v.sort();
        v.last().unwrap().to_string()
    };
    let out = std::process::Command::new(format!("/usr/lib/postgresql/{major}/bin/pg_dump"))
        .env("PGPASSWORD", &db.password)
        .args(["--no-password", "-h", "127.0.0.1", "-p", &server.port.to_string(), "-U", "postgres", "-f"])
        .arg(path)
        .args(extra)
        .arg(name)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// Unarmed on pg14: a data-only archive and a gzipped archive, of which the engine cannot say
/// what a replace would change (no `replaces`): under REPLACE the dialog says so, no sentence of
/// what is replaced, and REPLACE stays off.
#[test]
fn an_archive_whose_replace_the_engine_cannot_read_keeps_replace_off() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    for kind in ["data-only", "gzipped"] {
        let name = dbee_testkit::unique("m4_b1");
        let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
        dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\"")).unwrap();
        sql_on(db, server, &name, "CREATE TABLE public.solo (x int)");
        sql_on(db, server, &name, "INSERT INTO public.solo VALUES (1)");
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(1400.0, 900.0));
        let raw = ui.home.home.join("r.dump");
        let path = if kind == "data-only" {
            pg_dump(db, server, &name, &raw, &["-Fc", "--data-only"]);
            raw
        } else {
            pg_dump(db, server, &name, &raw, &["-Fc"]);
            let gz = ui.home.home.join("r.dump.gz");
            let st = std::process::Command::new("sh").arg("-c").arg(format!("gzip -c '{}' > '{}'", raw.display(), gz.display())).status().unwrap();
            assert!(st.success());
            gz
        };
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        ui.until("what REPLACE says", |ui| ui.tag("dialog-replace-unread").is_some() || enabled(ui, "dialog-ok"));
        for f in 0..30 {
            assert!(!enabled(&mut ui, "dialog-ok"), "{kind} frame {f}: REPLACE off without the engine's list");
            ui.frame();
        }
        let why = ui.value("dialog-replace-unread");
        assert!(why.as_str().is_some_and(|w| w.starts_with("dbee could not read what this file would replace in")), "{kind}: {why}");
        assert!(ui.tag("dialog-replace-sentence").is_none(), "{kind}: nothing said of what it replaces");
    }
}

/// The ticks the TABLES list shows, by its rows' tags, each row brought into view to be read.
fn ticks(ui: &mut Ui, tables: &[&str]) -> Vec<Json> {
    tables
        .iter()
        .map(|t| {
            let row = format!("dialog-tables-row-{t}");
            whole_in_view(ui, &row);
            ui.tag(&row).map(|r| r["value"].clone()).unwrap_or(Json::Null)
        })
        .collect()
}

/// Unarmed on pg14, at both sizes: an archive with a table unticked under a new database; INTO
/// switched to REPLACE shows every table ticked, and the list does not change by a click and the
/// keyboard never reaches it; back to a new database the user's ticks are there again; REPLACE replaces the whole
/// archive, as its lines say, the unticked table too.
#[test]
fn an_archive_replace_takes_every_table_whatever_was_ticked() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let tables = ["pick.a", "pick.b", "pick.c"];
    for size in SIZES {
        let at = format!("{size:?}");
        let name = dbee_testkit::unique("m4_b2");
        let _drop = dbee_testkit::DropAtEnd::new(server, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
        dbee_testkit::psql(server, &format!("CREATE DATABASE \"{name}\"")).unwrap();
        sql_on(db, server, &name, "CREATE SCHEMA pick");
        for t in tables {
            sql_on(db, server, &name, &format!("CREATE TABLE {t} (x int)"));
            sql_on(db, server, &name, &format!("INSERT INTO {t} VALUES (1)"));
        }
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("pick.dump");
        pg_dump(db, server, &name, &path, &["-Fc", "-n", "pick"]);
        for t in tables {
            sql_on(db, server, &name, &format!("INSERT INTO {t} VALUES (2)"));
        }
        import_file(&mut ui, &path);
        whole_in_view(&mut ui, "dialog-into-new");
        ui.click("dialog-into-new");
        ui.frame();
        whole_in_view(&mut ui, "dialog-tables-row-pick.b");
        ui.click("dialog-tables-row-pick.b");
        ui.frame();
        assert_eq!(ticks(&mut ui, &tables), [json!(true), json!(false), json!(true)], "{at}: b unticked");
        whole_in_view(&mut ui, "dialog-into-replace");
        ui.click("dialog-into-replace");
        ui.until("the engine's answer", |ui| ui.tag("dialog-replace-again").is_some());
        assert_eq!(ticks(&mut ui, &tables), vec![json!(true); 3], "{at}: under REPLACE every table shows ticked");
        assert!(ui.value("dialog-replace-again").as_str().is_some_and(|l| l.contains("pick.b")), "{at}: the lines name the unticked table");
        whole_in_view(&mut ui, "dialog-tables-row-pick.b");
        ui.click("dialog-tables-row-pick.b");
        ui.frame();
        assert_eq!(ticks(&mut ui, &tables), vec![json!(true); 3], "{at}: a click does not change the list");
        for _ in 0..25 {
            ui.key("Tab");
            ui.frame();
            let all = ui.inspect()["automation"].as_array().cloned().unwrap_or_default();
            let focused = all.iter().find(|t| t["focused"] == true).and_then(|t| t["id"].as_str().map(str::to_owned)).unwrap_or_default();
            assert!(
                !focused.starts_with("dialog-tables-row-") && !focused.starts_with("dialog-tables"),
                "{at}: the keyboard reaches no row of the list: {focused}"
            );
            if focused == "dialog-ok" || focused == "dialog-cancel" {
                break;
            }
        }
        whole_in_view(&mut ui, "dialog-into-new");
        ui.click("dialog-into-new");
        ui.frame();
        assert_eq!(ticks(&mut ui, &tables), [json!(true), json!(false), json!(true)], "{at}: back to a new database, the user's ticks");
        whole_in_view(&mut ui, "dialog-into-replace");
        ui.click("dialog-into-replace");
        ui.frame();
        replace_comes_on(&mut ui);
        ui.click("dialog-ok");
        let ended = |ui: &mut Ui| {
            ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing"))) || ui.tag("dialog-refusal").is_some()
        };
        ui.until("the replace's end", ended);
        assert!(ui.tag("dialog-refusal").is_none(), "{at}: no refusal: {:?}", ui.tag("dialog-refusal"));
        drop(ui);
        for t in tables {
            assert_eq!(
                sql_on(db, server, &name, &format!("SELECT string_agg(x::text, ',' ORDER BY x) FROM {t}")).trim(),
                "1",
                "{at}: {t} as in the archive"
            );
        }
    }
}

/// Unarmed on pg14: REPLACE chosen before the engine has read the file says the file is being
/// read (nothing of what a whole dump would do), and REPLACE turns on only once the list the
/// answer brings has been whole in view: having seen the screen before the answer counts for
/// nothing.
#[test]
fn replace_chosen_before_the_file_is_read_waits_for_the_list_it_brings() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    for size in SIZES {
        let at = format!("{size:?}");
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        menu(&mut ui, "File", "database.import");
        ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
        type_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        if ui.tag("dialog-file-facts").is_some_and(|t| t["value"] == "reading") {
            assert!(ui.tag("dialog-replace-sentence").is_none(), "{at}: no sentence before the answer: {:?}", ui.tag("dialog-replace-sentence"));
            assert!(ui.tag("dialog-replace-reading").is_some(), "{at}: the file is being read");
        }
        replace_on_only_for(&mut ui, size, &wide_rows_of(), &at);
    }
}

/// Unarmed on pg14: once REPLACE is on for one list, picking another schema turns it off until
/// that schema's list has been whole in view; another file typed into the same dialog does the
/// same for its own list.
#[test]
fn another_schema_or_file_turns_replace_off_until_its_list_was_seen() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = wide_database(db, server);
    for size in SIZES {
        let at = format!("{size:?}");
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        replace_on_only_for(&mut ui, size, &wide_rows_of(), &at);
        choose_schema(&mut ui, "other");
        assert!(!enabled(&mut ui, "dialog-ok"), "{at}: REPLACE off once SCHEMA changed");
        replace_on_only_for(&mut ui, size, &json!(["other.notes", "other.orders"]), &format!("{at}, other"));
        let notes = ui.home.home.join("notes.sql");
        let one = "-- dbee rows export (PostgreSQL)\nINSERT INTO \"notes\" (\"id\", \"b\") VALUES\n  (CAST('20' AS integer), CAST('new' AS text));\n-- dbee rows export complete\n";
        std::fs::write(&notes, one).unwrap();
        type_file(&mut ui, &notes);
        assert!(!enabled(&mut ui, "dialog-ok"), "{at}: REPLACE off once another file is typed");
        ui.until("notes.sql read", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"].as_array().is_some_and(|a| a.len() == 1)));
        let list = ui.value("dialog-rows-of");
        replace_on_only_for(&mut ui, size, &list, &format!("{at}, notes.sql"));
    }
}

/// Unarmed on pg14, at 1400 × 900 and at 640 × 420: a replace of rows by keys alone. FILE typed
/// and read, Tab reaches REPLACE (INTO), Space chooses it; from there Tab goes through what the
/// confirmation holds to REPLACE (the main button), each control in view when it has the keyboard;
/// Enter on REPLACE runs it, and the table holds the file's rows.
#[test]
fn a_rows_replace_is_driven_by_keys_alone() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    for size in SIZES {
        let at = format!("{size:?}");
        let (name, _drop) = wide_database(db, server);
        let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), size);
        let path = ui.home.home.join("rows.sql");
        std::fs::write(&path, ROWS_FILE).unwrap();
        menu(&mut ui, "File", "database.import");
        ui.until("the import dialog", |ui| ui.tag("dialog-file").is_some());
        assert_eq!(focused_id(&mut ui), "dialog-file", "{at}");
        ui.text(&path.display().to_string());
        ui.until("the file read", |ui| ui.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading"));
        let mut trail = Vec::new();
        while trail.last().map(String::as_str) != Some("dialog-into-replace") && trail.len() < 10 {
            trail.push(press(&mut ui, "Tab"));
        }
        assert_eq!(trail.last().map(String::as_str), Some("dialog-into-replace"), "{at}: REPLACE (INTO) reached: {trail:?}");
        press(&mut ui, "Space");
        assert_eq!(ui.value("dialog-into"), json!("replace"), "{at}: Space chose REPLACE");
        ui.until("the relations of public", |ui| ui.tag("dialog-rows-of").is_some_and(|t| t["value"] == wide_rows_of()));
        // Page Down through what is replaced: every part must have been in view.
        replace_comes_on(&mut ui);
        let mut trail: Vec<(String, egui::Rect)> = Vec::new();
        while trail.last().is_none_or(|(id, _)| id != "dialog-ok") && trail.len() < 20 {
            let id = press(&mut ui, "Tab");
            let r = rect(&mut ui, &id);
            trail.push((id, r));
        }
        assert_eq!(trail.last().map(|(id, _)| id.as_str()), Some("dialog-ok"), "{at}: REPLACE reached by Tab: {trail:?}");
        let hidden: Vec<&(String, egui::Rect)> = trail.iter().filter(|(_, r)| r.top() < 0.0 || r.bottom() > size.y || r.height() < 1.0).collect();
        assert!(hidden.is_empty(), "{at}: out of view when focused: {hidden:?}");
        replace_on_only_for(&mut ui, size, &wide_rows_of(), &at);
        assert_eq!(focused_id(&mut ui), "dialog-ok", "{at}: the keyboard still on REPLACE");
        ui.key("Enter");
        ui.until("the replace's notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Replaced"))));
        drop(ui);
        let rows = sql_on(db, server, &name, "SELECT string_agg(id::text, ',' ORDER BY id) FROM public.orders");
        assert_eq!(rows.trim(), "10,11", "{at}: the file's rows");
    }
}

/// Unarmed on pg14: an open table tab of a table whose rows a replace deleted and filled again
/// shows the file's rows once the replace has ended, without a refresh by hand.
#[test]
#[ignore = "waits for the engine: an open table tab of a replaced table is not reloaded yet"]
fn an_open_tab_of_a_replaced_table_shows_the_files_rows() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let (name, _drop) = rows_database(db, server);
    let mut ui = connected_to_target(db, &dbee_testkit::target(server), Some(&name), egui::vec2(1400.0, 900.0));
    ui.open("sc", "notes");
    ui.until("the page", |ui| ui.table()["loading"].is_null() && ui.table()["rows"] == 1);
    assert_eq!(cells(&mut ui, 1, 2), [["1", "old"]]);
    let path = ui.home.home.join("rows.sql");
    std::fs::write(&path, ROWS_FILE).unwrap();
    import_file(&mut ui, &path);
    ui.click("dialog-into-replace");
    ui.until("SCHEMA", |ui| ui.tag("dialog-schema").is_some());
    choose_schema(&mut ui, "sc");
    replace_comes_on(&mut ui);
    ui.click("dialog-ok");
    ui.until("the replace's notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| s.starts_with("Replaced"))));
    ui.until("the tab's new page", |ui| ui.table()["loading"].is_null() && cells(ui, 1, 2) == [["20", "new"]]);
}

/// A file in the `sqlite3` shell's `.dump` form that makes `customers` again with 300 rows (its
/// ids and names as `small_sqlite` has them) and makes `notes`, new.
fn sqlite_shell_dump(path: &std::path::Path) {
    let mut text = String::from(
        "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT);\n",
    );
    for i in 1..=300 {
        text.push_str(&format!("INSERT INTO customers VALUES({i},'Customer {i}','again{i}@example.com');\n"));
    }
    text.push_str("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);\nINSERT INTO notes VALUES(1,'from the file');\nCOMMIT;\n");
    std::fs::write(path, text).unwrap();
}

/// Every value the dialog shows, as one text, to look for words that do not belong.
fn dialog_words(ui: &mut Ui) -> String {
    let all = ui.inspect()["automation"].as_array().cloned().unwrap_or_default();
    all.iter()
        .filter(|t| t["id"].as_str().is_some_and(|id| id.starts_with("dialog")))
        .filter_map(|t| t["value"].as_str().map(str::to_owned))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Unarmed, SQLite: a file in the `sqlite3` shell's form replacing the open database of the
/// test's own. REPLACE chosen lists what the engine said it drops and makes again and what it
/// makes new, with no word of owners, grants or schemas; REPLACE replaces with the token of that
/// answer, and the database then holds the file's rows and its new table, its other tables kept.
#[test]
fn a_sqlite_replace_lists_what_it_makes_again_and_new_and_replaces() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let dump = ui.home.home.join("shell.sql");
    sqlite_shell_dump(&dump);
    import_file(&mut ui, &dump);
    assert_eq!(ui.value("dialog-file-facts"), json!("Plain SQL for SQLite."));
    ui.click("dialog-into-replace");
    // REPLACE waits for the lists: in no frame is it on without them.
    ui.until("REPLACE on", |ui| {
        let on = enabled(ui, "dialog-ok");
        let lists = ui.tag("dialog-replace-again").is_some() && ui.tag("dialog-replace-new").is_some();
        assert!(!on || lists, "REPLACE on without the lists");
        if !on {
            ui.key("PageDown");
        }
        on
    });
    let again = ui.value("dialog-replace-again");
    assert!(again.as_str().is_some_and(|s| s.contains("main.customers") && !s.contains("notes")), "{again}");
    let new = ui.value("dialog-replace-new");
    assert!(new.as_str().is_some_and(|s| s.contains("main.notes")), "{new}");
    assert!(ui.tag("dialog-replace-refused").is_none() && ui.tag("dialog-keep-owners").is_none());
    let words = dialog_words(&mut ui).to_lowercase();
    for postgres in ["owner", "grant", "schema", "function"] {
        assert!(!words.contains(postgres), "no `{postgres}` on SQLite: {words}");
    }
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the replace's notice", ended);
    let said = ui.value("notice");
    let counted =
        |s: &str| s.starts_with("Replaced ") && s.contains(" from shell.sql: ") && s.contains("dropped and made again") && s.contains("made new");
    assert!(said.as_str().is_some_and(counted), "what was made again and made new: {said}");
    let c = rusqlite::Connection::open(&file).unwrap();
    let read = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(
        read("select (select count(*) from customers) || ' ' || email from customers where id = 7"),
        "300 again7@example.com",
        "the file's rows"
    );
    assert_eq!(read("select body from notes"), "from the file", "the new table");
    assert_eq!(read("select cast(count(*) as text) from orders"), "600", "a table the file does not make, kept");
}

/// Unarmed, SQLite: dbee's own export of a file with a trigger and an index, given back to
/// REPLACE on the open file: nothing is refused and the answer has a token, so REPLACE comes on
/// once its confirmation has been seen; while it is off, a line on the screen says why.
#[test]
fn a_sqlite_replace_from_dbees_own_export_with_a_trigger_comes_on() {
    let _db = dbee_testkit::require_testdb!();
    let size = egui::vec2(1400.0, 900.0);
    let mut ui = Ui::fresh(size);
    let dir = ui.home.home.join("files");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("small.sqlite");
    let c = rusqlite::Connection::open(&file).unwrap();
    c.execute_batch(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1, 'old'); CREATE TABLE b (x INTEGER); INSERT INTO b VALUES (7); \
         CREATE INDEX a_v ON a (v); CREATE TRIGGER a_t AFTER INSERT ON a BEGIN SELECT 1; END; PRAGMA user_version = 3;",
    )
    .unwrap();
    drop(c);
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let dump = dir.join("d.sql");
    let r = ui.call("engine.execute", json!({ "command": "database.export", "params": { "path": dump } }));
    assert_eq!(r["ok"], true, "{r}");
    // Rows change after the export, as they do in use.
    let c = rusqlite::Connection::open(&file).unwrap();
    c.execute_batch("INSERT INTO a VALUES (5, 'after export'); DELETE FROM b; INSERT INTO b VALUES (8);").unwrap();
    drop(c);
    import_file(&mut ui, &dump);
    ui.click("dialog-into-replace");
    let mut on = false;
    for _ in 0..200 {
        if enabled(&mut ui, "dialog-ok") {
            on = true;
            break;
        }
        ui.frame();
    }
    let i = ui.inspect();
    let shown: Vec<String> = i["automation"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|t| t["id"].as_str().is_some_and(|id| id.starts_with("dialog-")))
        .map(|t| format!("{} {} {}", t["id"], t["rect"], t["value"]))
        .collect();
    assert!(on, "REPLACE on for an answer with nothing refused and a token: {shown:#?}");
}

/// Unarmed, SQLite: the database changes after REPLACE showed what it does (a table added by
/// another program). REPLACE sends the token of the answer on the screen, so the engine refuses;
/// the dialog comes back saying so, nothing changed, and REPLACE is on again only for the new
/// answer.
#[test]
fn a_sqlite_replace_of_a_database_changed_since_it_was_shown_comes_back_to_the_dialog() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let dump = ui.home.home.join("shell.sql");
    sqlite_shell_dump(&dump);
    import_file(&mut ui, &dump);
    ui.click("dialog-into-replace");
    replace_comes_on(&mut ui);
    let c = rusqlite::Connection::open(&file).unwrap();
    c.execute_batch("CREATE TABLE late (x INTEGER); INSERT INTO late VALUES (1);").unwrap();
    ui.click("dialog-ok");
    ui.until("the refusal in the dialog", |ui| ui.tag("dialog-refusal").is_some());
    let said = format!("{} {}", ui.value("dialog-refusal"), ui.tag("dialog-refusal-what-to-do").map(|t| t["value"].clone()).unwrap_or_default());
    assert!(said.contains("changed since"), "{said}");
    let read = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(
        read("select (select count(*) from customers) || ' ' || email from customers where id = 7"),
        "300 zoë@example.com",
        "nothing replaced"
    );
    assert_eq!(read("select cast(count(*) as text) from sqlite_master where name = 'notes'"), "0", "nothing made");
    replace_comes_on(&mut ui);
    // On for the new answer: its token is the database's now, so the press replaces.
    ui.click("dialog-ok");
    let ended = |ui: &mut Ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|s| !s.starts_with("Importing")));
    ui.until("the replace's notice", ended);
    assert!(ui.tag("dialog-refusal").is_none(), "not refused again");
    assert_eq!(read("select email from customers where id = 7"), "again7@example.com", "the file's rows");
}

/// Unarmed, SQLite: a trigger of the database on a table the file makes again, which the file
/// does not make: the engine refuses it in advance; the dialog names it in its danger line and
/// REPLACE stays off.
#[test]
fn a_sqlite_replace_the_engine_refuses_names_why_and_stays_off() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    let c = rusqlite::Connection::open(&file).unwrap();
    c.execute_batch("CREATE TABLE log (at TEXT); CREATE TRIGGER customers_log AFTER INSERT ON customers BEGIN INSERT INTO log VALUES ('x'); END;")
        .unwrap();
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let dump = ui.home.home.join("shell.sql");
    sqlite_shell_dump(&dump);
    import_file(&mut ui, &dump);
    ui.click("dialog-into-replace");
    ui.until("the refusal", |ui| ui.tag("dialog-replace-refused").is_some());
    let refused = ui.value("dialog-replace-refused");
    assert!(refused.as_str().is_some_and(|s| s.contains("customers_log")), "{refused}");
    stays_off(&mut ui, "REPLACE off while the engine refuses it");
}

/// Unarmed, SQLite: a refusal in the confirmation is read again when asked, and a line under it
/// says how. With the trigger dropped meanwhile, Enter in FILE reads the file again and the
/// refusal goes. With the trigger made again, the dialog opened afresh refuses again; with the
/// trigger dropped again, INTO chosen again reads the file again and the refusal goes.
#[test]
fn a_refusal_in_the_confirmation_is_read_again_on_enter_in_file_and_on_into() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    let c = rusqlite::Connection::open(&file).unwrap();
    let trigger = "CREATE TRIGGER customers_log AFTER INSERT ON customers BEGIN INSERT INTO log VALUES ('x'); END;";
    c.execute_batch(&format!("CREATE TABLE log (at TEXT); {trigger}")).unwrap();
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let dump = ui.home.home.join("shell.sql");
    sqlite_shell_dump(&dump);
    import_file(&mut ui, &dump);
    ui.click("dialog-into-replace");
    ui.until("the refusal", |ui| ui.tag("dialog-replace-refused").is_some());
    assert!(ui.tag("dialog-replace-reread").is_some(), "a line says how to read the file again");
    c.execute_batch("DROP TRIGGER customers_log;").unwrap();
    ui.focus("dialog-file");
    ui.key("Enter");
    ui.until("the refusal gone after Enter in FILE", |ui| ui.tag("dialog-replace-again").is_some() && ui.tag("dialog-replace-refused").is_none());
    c.execute_batch(trigger).unwrap();
    ui.key("Escape");
    ui.until("the dialog closed", |ui| dialog(ui).is_null());
    import_file(&mut ui, &dump);
    ui.click("dialog-into-replace");
    ui.until("the refusal in the dialog opened afresh", |ui| ui.tag("dialog-replace-refused").is_some());
    c.execute_batch("DROP TRIGGER customers_log;").unwrap();
    ui.click("dialog-into-new");
    ui.frame();
    ui.click("dialog-into-replace");
    ui.until("the refusal gone after INTO chosen again", |ui| ui.tag("dialog-replace-again").is_some() && ui.tag("dialog-replace-refused").is_none());
}

/// REPLACE stays off while the body is paged through to its end and back, and for 2 s more on
/// egui's clock: every part of the confirmation has then been in view.
fn stays_off(ui: &mut Ui, at: &str) {
    for key in ["PageDown"; 12].into_iter().chain(["PageUp"; 12]) {
        ui.key(key);
        ui.frame();
        assert!(!enabled(ui, "dialog-ok"), "{at} ({key})");
    }
    ui.frames_while(|_| true, 2.0, |ui, _| assert!(!enabled(ui, "dialog-ok"), "{at}"));
}

/// Unarmed, MySQL and MariaDB: REPLACE is not offered yet. Chosen, it says so in one plain
/// sentence and stays off; nothing is said of what it would drop.
#[test]
fn replace_is_off_on_mysql_and_mariadb_with_one_sentence() {
    let db = dbee_testkit::require_testdb!();
    for (name, product) in [("mysql80", "MySQL"), ("mariadbnew", "MariaDB")] {
        let server = db.server(name).unwrap();
        let t = dbee_testkit::target(server);
        let mut ui = connected_to_target(db, &t, None, egui::vec2(1400.0, 900.0));
        let path = ui.home.home.join("parts.sql");
        std::fs::write(
            &path,
            "-- MySQL dump 10.13  Distrib 8.0.46, for Linux (x86_64)\n--\n-- Host: 127.0.0.1    Database: shop\n\
             -- ------------------------------------------------------\n-- Server version\t8.0.46\n\n\
             CREATE TABLE `parts` (`id` int NOT NULL, PRIMARY KEY (`id`));\nINSERT INTO `parts` VALUES (1);\n\
             -- Dump completed on 2026-12-06 06:00:00\n",
        )
        .unwrap();
        import_file(&mut ui, &path);
        ui.click("dialog-into-replace");
        ui.until("the sentence", |ui| ui.tag("dialog-replace-unavailable").is_some());
        stays_off(&mut ui, &format!("{name}: REPLACE off"));
        assert_eq!(
            ui.value("dialog-replace-unavailable"),
            json!(format!("Replacing a database is not available on {product} yet. Import into a new database instead.")),
            "{name}"
        );
        assert!(ui.tag("dialog-replace-sentence").is_none() && ui.tag("dialog-replace-kept").is_none(), "{name}: nothing said of what it drops");
    }
}

/// Unarmed, SQLite: a file of rows only (no table it makes) under REPLACE. The engine says nothing
/// of what such a replace would change, so REPLACE stays off and the dialog says why; the window's
/// own sentence is not a confirmation.
#[test]
fn a_replace_the_engine_could_not_read_stays_off_and_says_why() {
    let _db = dbee_testkit::require_testdb!();
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let file = small_sqlite(&ui.home.home.join("files"));
    ui.execute("connection.openFile", json!({ "path": file }));
    ui.until("the workspace", |ui| ui.inspect()["screen"] == "workspace");
    let dump = ui.home.home.join("rows.sql");
    std::fs::write(&dump, "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nINSERT INTO customers VALUES(1001,'More','more@example.com');\nCOMMIT;\n")
        .unwrap();
    import_file(&mut ui, &dump);
    ui.click("dialog-into-replace");
    for _ in 0..30 {
        ui.frame();
        assert!(!enabled(&mut ui, "dialog-ok"), "REPLACE off without the engine's list");
    }
    let why = ui.value("dialog-replace-unread");
    assert!(why.as_str().is_some_and(|w| w.starts_with("dbee could not read what this file would replace")), "{why}");
    assert!(ui.tag("dialog-replace-sentence").is_none(), "no sentence of the window's own");
}

/// Frames until REPLACE is on, paging the dialog's body down while it is off: in a small window
/// every part of what is replaced must have been in view first.
fn replace_comes_on(ui: &mut Ui) {
    ui.until("REPLACE on", |ui| {
        let on = enabled(ui, "dialog-ok");
        if !on {
            ui.key("PageDown");
        }
        on
    });
}
