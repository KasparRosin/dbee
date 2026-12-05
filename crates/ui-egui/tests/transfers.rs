//! M4's exports and imports in the window, against the engine's fakes (`test.fakeTransfer`,
//! `.superpowers/…/fakes-howto.md`): the same tests run unchanged once the real commands land.
//! The menus open each transfer's dialog (`dialog: true`); a programmatic call never does; the
//! footer shows the running transfer from `State::transfers` (ui-work S1); the export dialog,
//! the table bar's EXPORT and the outcome's notice (ui-work S2).
//!
//! Safety: every window keeps its files in a throwaway home and connects only to the Docker test
//! servers (`require_testdb!`); the seed is only read, and the fake exports write into the home.

mod common;

use common::*;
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

// ---- S1: the menus open the dialogs; the footer reads the transfers ------------------------------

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

// ---- S2: export a table: the dialog, the EXPORT cell, the notice ---------------------------------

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
    assert_eq!(ui.value("notice"), json!("Exported 48,210 rows to orders.csv"));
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
