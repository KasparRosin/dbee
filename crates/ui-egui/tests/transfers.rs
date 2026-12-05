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
