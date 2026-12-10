//! The schema tree driven through the control channel, one frame at a time in a kittest harness
//! over [`DbeeApp::ui`]: copying a table's name (`clipboard.copyName`) and the right-click menu
//! on a table row (`tree-menu-*`). Assertions read
//! `ui.inspect`, `document.inspect` and the text the frames put on the clipboard.
//!
//! Safety: every session keeps its connections file in a throwaway home, its secrets in a
//! `MemoryStore`, and reads SSH files from `<temp home>/.ssh` with no agent. The tests connect
//! only to the Docker test servers (`require_testdb!`). The seed is only read.

mod common;

use common::*;
use serde_json::json;

#[test]
fn copy_name_copies_the_bare_name() {
    let db = dbee_testkit::require_testdb!();
    for (schema, table) in [("shop", "orders"), ("odd", "Other Ödd")] {
        // A window each: a second notice waits behind the first.
        let mut ui = Ui::connected(db);
        let done = ui.execute("clipboard.copyName", json!({ "schema": schema, "table": table }));
        assert_eq!(done, json!({ "text": table, "bytes": table.len() }), "{schema}.{table}");
        ui.frame();
        assert_eq!(ui.copied().as_deref(), Some(table), "the name as written, without its schema");
        assert_eq!(ui.value("notice"), json!(format!("Copied {table}")));
    }
}

#[test]
fn copy_name_needs_a_table_the_catalog_has() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected(db);
    let call = |ui: &mut Ui, params| ui.call("engine.execute", json!({ "command": "clipboard.copyName", "params": params }));
    let r = call(&mut ui, json!({}));
    assert_eq!(r["code"], "badParams", "{r}");
    let r = call(&mut ui, json!({ "schema": "shop", "table": "nope" }));
    assert_eq!(r["code"], "badParams", "{r}");
    assert!(r.to_string().contains("shop.nope"), "the error names the table: {r}");
    ui.frame();
    assert!(ui.inspect()["dialog"].is_null(), "no dialog opened");
    assert_eq!(ui.copied(), None, "nothing copied");
}

#[test]
fn copy_name_without_a_connection_is_disabled() {
    let mut ui = Ui::fresh(egui::vec2(1400.0, 900.0));
    let r = ui.call("engine.execute", json!({ "command": "clipboard.copyName", "params": { "schema": "shop", "table": "orders" } }));
    assert_eq!(r["code"], "disabled", "{r}");
    assert_eq!(r["data"]["why"], "not connected", "{r}");
    let commands = ui.ok("engine.commands", json!({}));
    let c = commands.as_array().unwrap().iter().find(|c| c["id"] == "clipboard.copyName").cloned().unwrap_or_default();
    assert_eq!((c["menu"].clone(), c["enabled"].clone()), (json!([]), json!(false)), "{c}");
}

/// A table row's menu: today's items, then Export… and Import… after a line.
const MENU_IDS: [&str; 5] = ["tree-menu-open", "tree-menu-new-query", "tree-menu-copy-name", "tree-menu-export", "tree-menu-import"];

/// The `tree-menu-*` items the last frame drew.
fn menu_items(ui: &mut Ui) -> Vec<String> {
    ids(&ui.inspect()).into_iter().filter(|id| id.starts_with("tree-menu-")).collect()
}

/// A right-click on `row`, and a frame for its menu.
fn menu_on(ui: &mut Ui, row: &str) {
    ui.right_click(row);
    ui.frame();
    ui.until("the menu", |ui| menu_items(ui) == MENU_IDS);
}

/// A 1100 × 720 pg14 window with `shop` open in the tree.
fn shop_open(db: &dbee_testkit::TestDb, setup: Setup) -> Ui {
    let mut ui = Ui::connected_with(db, Setup { size: egui::vec2(1100.0, 720.0), ..setup });
    if ui.tag("tree-table-shop.orders").is_none() {
        ui.click("tree-schema-shop");
        ui.frame();
    }
    ui
}

#[test]
fn the_menu_opens_and_copies_from_the_tree() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    menu_on(&mut ui, "tree-table-shop.order_items");
    ui.click("tree-menu-copy-name");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("order_items"));
    assert_eq!(ui.value("notice"), json!("Copied order_items"));
    assert!(menu_items(&mut ui).is_empty(), "the menu closed");
    menu_on(&mut ui, "tree-table-shop.order_items");
    ui.click("tree-menu-new-query");
    ui.until("a query tab", |ui| ui.document()["query"].is_object());
    menu_on(&mut ui, "tree-table-shop.order_items");
    ui.click("tree-menu-open");
    ui.until("the table tab", |ui| ui.table()["name"] == "order_items");
}

#[test]
fn a_right_click_leaves_the_selection_alone() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    let t = dbee_ui_egui::theme::LIGHT;
    ui.click("tree-table-shop.customers");
    ui.frame();
    menu_on(&mut ui, "tree-table-shop.orders");
    let left = |ui: &Ui, id: &str| {
        let r = ui.drawn(id);
        egui::pos2(r.left() + 4.0, r.center().y)
    };
    assert_eq!(colour_at(&ui, left(&ui, "tree-table-shop.customers")), Some(t.selection), "customers stays selected");
    assert_eq!(colour_at(&ui, left(&ui, "tree-table-shop.orders")), Some(t.hover), "the menu's row shows hover");
    // With the pointer in the menu, too.
    let item = ui.centre("tree-menu-new-query");
    ui.hover(item);
    ui.frame();
    assert_eq!(colour_at(&ui, left(&ui, "tree-table-shop.orders")), Some(t.hover), "the menu's row keeps hover");
    ui.key("Escape");
    ui.frame();
    assert!(menu_items(&mut ui).is_empty(), "Escape closes it");
    ui.hover_away();
    assert_ne!(colour_at(&ui, left(&ui, "tree-table-shop.orders")), Some(t.hover), "hover goes with the menu");
    assert_eq!(colour_at(&ui, left(&ui, "tree-table-shop.customers")), Some(t.selection), "customers still selected");
    assert_eq!(ui.document()["tabs"], json!([]), "nothing opened");
    ui.ctrl("T");
    ui.frame();
    assert!(ui.document()["query"].is_object(), "Ctrl+T opens a query tab on the selection");
}

#[test]
fn a_lost_connection_turns_open_off_with_the_reason() {
    let db = dbee_testkit::require_testdb!();
    let before = dbee_sessions(db.server("pg14").unwrap());
    let mut ui = shop_open(db, Setup { exclusive: true, ..Setup::default() });
    ui.open("shop", "customers");
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    end_own_sessions(db.server("pg14").unwrap(), &before);
    ui.click("table-refresh");
    ui.until("the lost mark", |ui| ui.document()["connection"]["lost"] == true);
    ui.frame();
    let tabs = ui.document()["tabs"].as_array().map(Vec::len);
    menu_on(&mut ui, "tree-table-shop.orders");
    let open = ui.tag("tree-menu-open").unwrap();
    assert_eq!(open["enabled"], json!(false), "{open}");
    assert_eq!(open["value"]["why"], json!(dbee_engine::cmd::LOST), "{open}");
    let copy = ui.tag("tree-menu-copy-name").unwrap();
    assert!(copy.get("enabled").is_none(), "Copy name stays on: {copy}");
    // Its reason on hover.
    let at = ui.centre("tree-menu-open");
    ui.rest(at);
    let hint = format!("Open: not now, {}", dbee_engine::cmd::LOST);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == hint), "hovering Open says `{hint}`");
    ui.click("tree-menu-open");
    for _ in 0..3 {
        ui.frame();
    }
    assert_eq!(ui.document()["tabs"].as_array().map(Vec::len), tabs, "no tab opened");
    if menu_items(&mut ui).is_empty() {
        menu_on(&mut ui, "tree-table-shop.orders");
    }
    ui.click("tree-menu-copy-name");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("orders"), "Copy name still copies");
}

#[test]
fn the_menu_acts_on_its_own_row() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    menu_on(&mut ui, "tree-table-shop.orders");
    // A refresh while it is open: the same table stays under it, or it closes.
    let job = ui.execute("schema.refresh", json!({}));
    ui.until("the refresh", |ui| {
        let jobs = ui.document()["jobs"].clone();
        !jobs.as_array().is_some_and(|j| j.iter().any(|j| j["label"] == "schema.refresh"))
    });
    let _ = job;
    ui.frame();
    if menu_items(&mut ui) == MENU_IDS {
        ui.click("tree-menu-copy-name");
        ui.frame();
        assert_eq!(ui.copied().as_deref(), Some("orders"), "the same table");
    }
    // A filter typed while it is open: focusing the field closes it.
    menu_on(&mut ui, "tree-table-shop.orders");
    ui.click("tree-filter");
    ui.frame();
    assert!(menu_items(&mut ui).is_empty(), "a click outside closes it");
    ui.text("order");
    ui.frame();
    ui.until("the filtered tree", |ui| ui.tag("tree-table-shop.customers").is_none());
    menu_on(&mut ui, "tree-table-shop.orders");
    ui.click("tree-menu-open");
    ui.until("the table tab", |ui| ui.table()["name"].is_string());
    assert_eq!((ui.table()["schema"].clone(), ui.table()["name"].clone()), (json!("shop"), json!("orders")), "never the row that took its place");
}

/// The number of tabs open.
fn tab_count(ui: &mut Ui) -> usize {
    ui.document()["tabs"].as_array().map_or(0, Vec::len)
}

#[test]
fn enter_opens_a_focused_table_once() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    let t = dbee_ui_egui::theme::LIGHT;
    let left = |ui: &mut Ui, id: &str| {
        let r = ui.drawn(id);
        egui::pos2(r.left() + 4.0, r.center().y)
    };
    // Space stays a click: it selects, and opens nothing.
    ui.focus("tree-table-shop.orders");
    ui.key("Space");
    ui.frame();
    ui.hover_away();
    let at = left(&mut ui, "tree-table-shop.orders");
    assert_eq!(colour_at(&ui, at), Some(t.selection), "Space selects the row");
    assert_eq!(tab_count(&mut ui), 0, "Space opens nothing");
    // Enter opens it, once.
    ui.key("Enter");
    ui.until("the table tab", |ui| ui.table()["name"] == "orders");
    for _ in 0..3 {
        ui.frame();
    }
    assert_eq!(tab_count(&mut ui), 1, "one Enter, one tab");
    assert_eq!(ui.table()["schema"], json!("shop"));
    // On a schema row Enter opens or closes it, as before.
    ui.focus("tree-schema-shop");
    ui.key("Enter");
    ui.frame();
    assert_eq!(ui.value("tree-schema-shop")["open"], json!(false), "Enter closes the schema");
    assert_eq!(tab_count(&mut ui), 1, "and opens nothing");
}

#[test]
fn ctrl_c_copies_what_has_the_keyboard() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    ui.open("shop", "customers");
    ui.until("the page", |ui| ui.table()["loading"].is_null() && ui.tag("grid-cell-0-1").is_some());
    ui.click("grid-cell-0-1");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("Customer 1"), "with the grid's cell clicked, the grid's copy");
    // A click on a table row gives it the keyboard: Ctrl+C copies its name.
    ui.click("tree-table-shop.orders");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("orders"), "the focused row's name");
    // Ctrl+Shift+C stays the grid's copy with its header.
    ui.ctrl_shift("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("name\nCustomer 1"), "the grid's copy with its header");
    // Back on the grid, Ctrl+C is the grid's again.
    ui.click("grid-cell-1-1");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("Customer 2"), "a row that lost the keyboard copies nothing");
    // A schema row with the keyboard is not a table: the grid's copy.
    ui.focus("tree-schema-shop");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("Customer 2"), "a schema row leaves Ctrl+C to the grid");
    // The filter field keeps its own.
    ui.click("tree-filter");
    ui.text("ord");
    ui.ctrl("A");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("ord"), "the field's own copy");
}

/// The tree row tagged `id`'s focus box, 2 px `ink` along the row's own edges, is drawn.
fn outlined(ui: &Ui, id: &str) -> bool {
    let row = ui.drawn(id);
    outlines_in(ui, row.expand(0.5), dbee_ui_egui::theme::LIGHT.ink) == [(row, 2.0)]
}

/// The `tree-table-*` row that has the keyboard, if one has.
fn focused_table(ui: &mut Ui) -> Option<String> {
    let rows: Vec<String> = ids(&ui.inspect()).into_iter().filter(|id| id.starts_with("tree-table-")).collect();
    rows.into_iter().find(|id| ui.focused(id))
}

#[test]
fn a_click_on_a_tree_row_gives_it_the_focus_and_its_outline() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    ui.open("shop", "customers");
    ui.until("the page", |ui| ui.table()["loading"].is_null() && ui.tag("grid-cell-0-1").is_some());
    // A click on a table row: it has the keyboard and shows it, as Tab would; Ctrl+C copies it.
    ui.click("tree-table-shop.orders");
    ui.frame();
    assert!(ui.focused("tree-table-shop.orders"), "the clicked row has the keyboard");
    assert!(outlined(&ui, "tree-table-shop.orders"), "and its focus box");
    assert_eq!(ui.value("tree-table-shop.orders"), json!("table"), "the row is still a table row");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("orders"), "Ctrl+C copies the outlined row's name");
    assert!(outlined(&ui, "tree-table-shop.orders"), "the box stays after the copy");
    // Tab moves on from that row: its chevron, then the next table row, which shows the box.
    ui.key("Tab");
    ui.frame();
    assert!(ui.focused("tree-expand-shop.orders"), "Tab goes on to the row's chevron");
    assert!(!outlined(&ui, "tree-table-shop.orders"), "the row's box goes with the keyboard");
    ui.key("Tab");
    ui.frame();
    let next = focused_table(&mut ui).unwrap_or_default();
    assert!(!next.is_empty() && next != "tree-table-shop.orders", "Tab reached the next table row, not {next:?}");
    assert!(outlined(&ui, &next), "the next row shows the box");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), next.strip_prefix("tree-table-shop."), "Ctrl+C copies the row Tab reached");
    // A click on the grid takes the keyboard and the box away.
    ui.click("tree-table-shop.orders");
    ui.frame();
    ui.click("grid-cell-0-1");
    ui.frame();
    assert!(!ui.focused("tree-table-shop.orders"), "the grid took the keyboard");
    assert!(!outlined(&ui, "tree-table-shop.orders"), "and the row's box went");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("Customer 1"), "Ctrl+C is the grid's again");
    // A click on a schema row gives it the keyboard and the box too, and still closes it.
    ui.click("tree-schema-shop");
    ui.frame();
    assert!(ui.focused("tree-schema-shop"), "the clicked schema row has the keyboard");
    assert!(outlined(&ui, "tree-schema-shop"), "and its focus box");
    assert_eq!(ui.value("tree-schema-shop")["open"], json!(false), "the click closed the schema, as before");
}

#[test]
fn ctrl_c_in_the_open_menu_copies_its_row() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    ui.click("tree-table-shop.customers");
    ui.frame();
    menu_on(&mut ui, "tree-table-shop.orders");
    ui.ctrl("C");
    ui.frame();
    assert_eq!(ui.copied().as_deref(), Some("orders"), "the menu's row, not the focused one");
    ui.frame();
    assert!(menu_items(&mut ui).is_empty(), "the menu closed");
}

#[test]
fn enter_in_the_open_menu_runs_one_item() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    menu_on(&mut ui, "tree-table-shop.orders");
    ui.focus("tree-menu-copy-name");
    ui.key("Enter");
    ui.frame();
    for _ in 0..3 {
        ui.frame();
    }
    assert_eq!(ui.copied().as_deref(), Some("orders"), "Enter chose Copy name");
    assert_eq!(tab_count(&mut ui), 0, "and opened nothing");
}

/// The value `id` was drawn with in the last frame, read from the window itself (a control
/// request would run frames of its own and move the clock).
fn drawn_value(ui: &Ui, id: &str) -> Option<serde_json::Value> {
    ui.harness.state().tags().value(id).cloned()
}

/// Whether `id` was drawn in the last frame, read from the window itself.
fn drawn(ui: &Ui, id: &str) -> bool {
    ui.harness.state().tags().rect(id).is_some()
}

/// The alpha the words `words` were painted with inside `within` (the most opaque of their
/// glyphs: a dim multiplies them all), when drawn.
fn alpha_of(ui: &Ui, within: egui::Rect, words: &str) -> Option<u8> {
    ui.shapes().into_iter().find_map(|(_, s)| match s {
        egui::Shape::Text(t) if t.galley.text() == words && within.expand(1.0).contains(t.galley.rect.translate(t.pos.to_vec2()).center()) => {
            t.galley.rows.iter().flat_map(|r| r.row.visuals.mesh.vertices.iter().map(|v| v.color.a())).max()
        }
        _ => None,
    })
}

/// Whether a tree refresh runs.
fn refreshing(ui: &mut Ui) -> bool {
    ui.harness.state().session().running("schema.refresh")
}

/// A `shop_open` window whose frames are 50 ms apart, and a scratch table opened behind a lock
/// that holds its first page: the browse connection's turn is taken, so a refresh waits behind it.
fn browse_held(db: &dbee_testkit::TestDb) -> (Ui, Scratch, dbee_testkit::Held) {
    let table = Scratch::new(db, "t_tree", |t| format!("CREATE TABLE scratch.{t} (id int PRIMARY KEY)"));
    let mut ui = shop_open(db, Setup { step: Some(0.05), ..Setup::default() });
    let lock = dbee_testkit::hold(pg14_server(db), &format!("LOCK TABLE scratch.{} IN ACCESS EXCLUSIVE MODE", table.0)).unwrap();
    ui.ok("engine.execute", json!({ "command": "table.open", "params": { "schema": "scratch", "table": table.0 }, "wait": false }));
    (ui, table, lock)
}

/// Review Focus 5: a refresh changes nothing for 300 ms; then the count reads LOADING over the
/// rows at half, which still open; when it ends, the count's words at full.
#[test]
fn a_tree_refresh_reads_loading_over_its_rows_at_half() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _table, lock) = browse_held(db);
    let before = ui.value("tree-count");
    let words = before.as_str().expect("the count's words").to_owned();
    assert!(words.ends_with(" tables"), "{words}");
    let rx = ui.send("engine.execute", json!({ "command": "schema.refresh", "params": {}, "wait": false }));
    let mut seen = false;
    ui.frames_while(refreshing, 0.45, |ui, gone| {
        let orders = ui.drawn("tree-table-shop.orders");
        if gone <= 0.25 {
            assert_eq!(drawn_value(ui, "tree-count"), Some(json!(words)), "at {gone:.2} s: the count as it was");
            assert!(!drawn(ui, "tree-dimmed"), "at {gone:.2} s: no dim yet");
            assert_eq!(alpha_of(ui, orders, "orders"), Some(255), "at {gone:.2} s: the rows at full");
        }
        if gone >= 0.4 {
            assert_eq!(drawn_value(ui, "tree-count"), Some(json!("Loading")), "at {gone:.2} s");
            assert!(ui.texts().iter().any(|(_, g)| g.text() == "LOADING"), "at {gone:.2} s: LOADING painted");
            assert_eq!(drawn_value(ui, "tree-dimmed"), Some(json!(true)), "at {gone:.2} s");
            let a = alpha_of(ui, orders, "orders").expect("orders is drawn");
            assert!(a.abs_diff(128) <= 2, "at {gone:.2} s: the rows at half: {a}");
            seen = true;
        }
    });
    assert!(seen, "LOADING showed");
    ui.reply(&rx, "the refresh's start");
    let tabs = tab_count(&mut ui);
    ui.double_click("tree-table-shop.orders");
    ui.until("an orders tab", |ui| tab_count(ui) == tabs + 1);
    assert!(refreshing(&mut ui), "still held");
    drop(lock);
    ui.until("the refresh's end", |ui| !refreshing(ui));
    ui.frame();
    assert_eq!(ui.value("tree-count").as_str().map(|w| w.ends_with(" tables")), Some(true), "the count's words back");
    assert!(ui.tag("tree-dimmed").is_none(), "no dim");
    let orders = ui.drawn("tree-table-shop.orders");
    assert_eq!(alpha_of(&ui, orders, "orders"), Some(255), "the rows at full");
}

/// A refresh of a tree with no rows to show draws eight rows of bars once it has run 300 ms.
#[test]
fn a_refresh_of_a_tree_with_nothing_shows_eight_bar_rows() {
    let db = dbee_testkit::require_testdb!();
    let (mut ui, _table, lock) = browse_held(db);
    ui.click("tree-filter");
    ui.text("zzz");
    ui.until("no match", |ui| ui.value("tree-count") == "0 tables");
    let rx = ui.send("engine.execute", json!({ "command": "schema.refresh", "params": {}, "wait": false }));
    let mut seen = false;
    ui.frames_while(refreshing, 0.45, |ui, gone| {
        if gone <= 0.25 {
            assert!(!drawn(ui, "tree-skeleton"), "at {gone:.2} s: no bars yet");
            assert_eq!(drawn_value(ui, "tree-count"), Some(json!("0 tables")), "at {gone:.2} s");
        }
        if gone >= 0.4 {
            assert_eq!(drawn_value(ui, "tree-skeleton"), Some(json!(8)), "at {gone:.2} s");
            assert_eq!(drawn_value(ui, "tree-count"), Some(json!("Loading")), "at {gone:.2} s");
            assert!(!drawn(ui, "tree-empty"), "at {gone:.2} s: no sentence");
            seen = true;
        }
    });
    assert!(seen, "the bars showed");
    ui.reply(&rx, "the refresh's start");
    drop(lock);
    ui.until("the refresh's end", |ui| !refreshing(ui));
    ui.frame();
    assert_eq!(ui.value("tree-count"), "0 tables");
    assert!(ui.tag("tree-skeleton").is_none(), "no bars after");
}

/// A second refresh started while the first runs waits its own 300 ms once the first ends: the
/// count's words come back, and LOADING only after the second has run 300 ms alone (the clock is
/// the job's, not the command's).
#[test]
fn a_second_refresh_starts_its_own_300_ms() {
    let db = dbee_testkit::require_testdb!();
    // In the catalog from the start, for the second page load below.
    let other = Scratch::new(db, "t_tree2", |t| format!("CREATE TABLE scratch.{t} (id int PRIMARY KEY)"));
    let (mut ui, _table, lock) = browse_held(db);
    let job = |reply: serde_json::Value| dbee_engine::JobId(reply["result"]["job"].as_u64().expect("a job"));
    let started = |ui: &mut Ui| ui.call("engine.execute", json!({ "command": "schema.refresh", "params": {}, "wait": false }));
    let first = job(started(&mut ui));
    ui.frames_while(refreshing, 0.45, |_, _| {});
    assert_eq!(drawn_value(&ui, "tree-count"), Some(json!("Loading")), "the first refresh shows LOADING");
    // A second page load behind its own lock, then the second refresh behind it.
    let lock_b = dbee_testkit::hold(pg14_server(db), &format!("LOCK TABLE scratch.{} IN ACCESS EXCLUSIVE MODE", other.0)).unwrap();
    ui.ok("engine.execute", json!({ "command": "table.open", "params": { "schema": "scratch", "table": other.0 }, "wait": false }));
    let second = job(started(&mut ui));
    drop(lock);
    let alone = move |ui: &mut Ui| {
        let s = ui.harness.state().session();
        !s.job_running(first) && s.job_running(second)
    };
    let mut seen = false;
    ui.frames_while(alone, 0.45, |ui, gone| {
        if gone <= 0.15 {
            // The first refresh's count (other tests make tables meanwhile, so not `words`).
            let count = drawn_value(ui, "tree-count");
            assert!(
                count.as_ref().and_then(|c| c.as_str()).is_some_and(|c| c.ends_with(" tables")),
                "at {gone:.2} s of the second alone: the count's words, not {count:?}"
            );
        }
        if gone >= 0.4 {
            assert_eq!(drawn_value(ui, "tree-count"), Some(json!("Loading")), "at {gone:.2} s of the second alone");
            seen = true;
        }
    });
    assert!(seen, "the second showed LOADING after its own 300 ms");
    drop(lock_b);
    ui.until("the second refresh's end", |ui| !refreshing(ui));
}

// ---- Export and import items: table, view and schema rows ------------------------------------

/// The value of menu item `id`, and whether it is on.
fn item(ui: &mut Ui, id: &str) -> (serde_json::Value, bool) {
    let e = ui.tag(id).unwrap_or_else(|| panic!("`{id}` drawn"));
    (e["value"].clone(), e.get("enabled") != Some(&json!(false)))
}

/// A right-click on `row`, and a few frames for whatever menu it opens.
fn right_click_on(ui: &mut Ui, row: &str) -> Vec<String> {
    ui.right_click(row);
    for _ in 0..3 {
        ui.frame();
    }
    menu_items(ui)
}

#[test]
fn a_table_rows_menu_offers_export_and_import() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    menu_on(&mut ui, "tree-table-shop.orders");
    assert_eq!(item(&mut ui, "tree-menu-export"), (json!({ "label": "Export…", "shortcut": null }), true));
    assert_eq!(item(&mut ui, "tree-menu-import"), (json!({ "label": "Import…", "shortcut": null }), true));
    // Export… opens the export dialog for that table (menu-style: `dialog: true`).
    ui.click("tree-menu-export");
    ui.until("the export dialog", |ui| ui.inspect()["dialog"] == "export");
}

#[test]
fn a_views_menu_greys_import_with_its_reason() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    for (view, kind) in [("order_totals", "a view"), ("customer_counts", "a materialized view")] {
        menu_on(&mut ui, &format!("tree-table-shop.{view}"));
        assert!(item(&mut ui, "tree-menu-export").1, "{view}: a view exports");
        let why = format!("{view} is {kind}.");
        assert_eq!(item(&mut ui, "tree-menu-import"), (json!({ "label": "Import…", "shortcut": null, "why": why }), false), "{view}");
        // The reason alone on hover, in plain words (no `Import…: not now, …`).
        let at = ui.centre("tree-menu-import");
        ui.rest(at);
        assert!(ui.texts().iter().any(|(_, g)| g.text() == why), "hovering Import… says `{why}`");
        ui.key("Escape");
        ui.frame();
    }
}

/// A foreign table takes no rows either: its menu greys Import… with the engine's reason.
#[test]
fn a_foreign_tables_menu_greys_import_with_its_reason() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    // A wrapper without a handler: the foreign table is in the catalog; nothing reads it.
    let fdw = dbee_testkit::unique("dbee_fdw");
    let _drop = dbee_testkit::DropAtEnd::new(server, [format!("FOREIGN DATA WRAPPER IF EXISTS {fdw} CASCADE")]);
    let make = format!(
        "CREATE FOREIGN DATA WRAPPER {fdw}; CREATE SERVER {fdw}_s FOREIGN DATA WRAPPER {fdw}; \
         CREATE FOREIGN TABLE scratch.{fdw}_t (id int) SERVER {fdw}_s;"
    );
    dbee_testkit::psql(server, &make).unwrap();
    let mut ui = shop_open(db, Setup::default());
    ui.focus("tree-filter");
    ui.text(&fdw);
    ui.frame();
    let row = format!("tree-table-scratch.{fdw}_t");
    ui.until("the foreign table's row", |ui| ui.tag(&row).is_some());
    menu_on(&mut ui, &row);
    let why = format!("{fdw}_t is a foreign table.");
    assert_eq!(item(&mut ui, "tree-menu-import"), (json!({ "label": "Import…", "shortcut": null, "why": why }), false));
}

#[test]
fn a_schema_row_has_its_own_menu() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    let items = right_click_on(&mut ui, "tree-schema-shop");
    assert_eq!(items, ["tree-menu-export-tables", "tree-menu-import-new-table"], "Postgres: no database pair");
    assert_eq!(item(&mut ui, "tree-menu-export-tables"), (json!({ "label": "Export tables…", "shortcut": null }), true));
    assert_eq!(item(&mut ui, "tree-menu-import-new-table"), (json!({ "label": "Import as new table…", "shortcut": null }), true));
    ui.click("tree-menu-export-tables");
    ui.until("the several tables' dialog", |ui| ui.inspect()["dialog"] == "exportTables");
    ui.key("Escape");
    ui.frame();
    // The right-click opened no schema and selected nothing.
    assert_eq!(ui.value("tree-schema-shop")["open"], json!(true));
}

#[test]
fn a_mysql_schema_row_has_the_database_pair() {
    let db = dbee_testkit::require_testdb!();
    let mysql = dbee_testkit::target(db.server("mysql80").unwrap());
    let mut ui = connected_to_target(db, &mysql, None, egui::vec2(1100.0, 720.0));
    let items = right_click_on(&mut ui, "tree-schema-shop");
    assert_eq!(
        items,
        ["tree-menu-export-tables", "tree-menu-import-new-table", "tree-menu-export-database", "tree-menu-import-database"],
        "MySQL's schema rows are its databases"
    );
    assert_eq!(item(&mut ui, "tree-menu-export-database"), (json!({ "label": "Export database…", "shortcut": null }), true));
    assert_eq!(item(&mut ui, "tree-menu-import-database"), (json!({ "label": "Import database…", "shortcut": null }), true));
    ui.click("tree-menu-export-database");
    ui.until("the database export's dialog", |ui| ui.inspect()["dialog"] == "exportDatabase");
}

#[test]
fn system_rows_have_no_m4_items() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    assert!(right_click_on(&mut ui, "tree-system").is_empty(), "the system group has no menu");
    ui.click("tree-system");
    ui.frame();
    assert!(right_click_on(&mut ui, "tree-schema-pg_catalog").is_empty(), "a system schema has no menu");
}

/// A system table's menu keeps Open, New query and Copy name, and has none of the export and import items.
#[test]
fn a_system_tables_menu_has_no_m4_items() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = shop_open(db, Setup::default());
    // The filter shows the system table's row, its group and schema open, in view.
    ui.focus("tree-filter");
    ui.text("pg_class");
    ui.frame();
    ui.frame();
    let items = right_click_on(&mut ui, "tree-table-pg_catalog.pg_class");
    assert_eq!(items, ["tree-menu-open", "tree-menu-new-query", "tree-menu-copy-name"], "no Export…, no Import…");
}

/// While a held export of a table runs, its row's menu reads Cancel export in Export…'s place
/// and its Import… is off with the reason; another table's Export… is off too; Cancel export
/// stops it.
#[test]
fn a_running_export_reads_cancel_export_in_its_rows_menu() {
    let db = dbee_testkit::require_testdb!();
    let server = pg14_server(db);
    let name = dbee_testkit::unique("t_tree");
    let (one, other) = (format!("{name}_a"), format!("{name}_b"));
    let _drop = dbee_testkit::DropAtEnd::new(server, [format!("TABLE IF EXISTS scratch.{one}"), format!("TABLE IF EXISTS scratch.{other}")]);
    dbee_testkit::psql(server, &format!("CREATE TABLE scratch.{one} (id int); CREATE TABLE scratch.{other} (id int)")).unwrap();
    let mut ui = Ui::connected_with(db, Setup { size: egui::vec2(1100.0, 720.0), ..Setup::default() });
    // The filter shows the two tables' rows, their schema open, in view.
    ui.focus("tree-filter");
    ui.text(&name);
    ui.frame();
    let (row, other_row) = (format!("tree-table-scratch.{one}"), format!("tree-table-scratch.{other}"));
    ui.until("the two rows", |ui| ui.tag(&row).is_some() && ui.tag(&other_row).is_some());
    // Held by a lock on its table, the export runs until it is cancelled.
    let _held = dbee_testkit::hold(server, &format!("LOCK TABLE scratch.{one} IN ACCESS EXCLUSIVE MODE")).unwrap();
    let path = ui.home.home.join("held.csv");
    let params = json!({ "schema": "scratch", "table": one, "path": path });
    let r = ui.call("engine.execute", json!({ "command": "table.export", "params": params, "wait": false }));
    assert!(r["result"]["job"].is_u64(), "{r}");
    ui.frame();
    let items = right_click_on(&mut ui, &row);
    assert!(items.contains(&"tree-menu-cancel-transfer".to_owned()) && !items.contains(&"tree-menu-export".to_owned()), "{items:?}");
    assert_eq!(item(&mut ui, "tree-menu-cancel-transfer"), (json!({ "label": "Cancel export", "shortcut": null }), true));
    assert_eq!(item(&mut ui, "tree-menu-import"), (json!({ "label": "Import…", "shortcut": null, "why": "An export is already running." }), false));
    ui.key("Escape");
    ui.frame();
    // Another table's row: Export… is off while the export runs.
    menu_on_any(&mut ui, &other_row);
    assert_eq!(item(&mut ui, "tree-menu-export"), (json!({ "label": "Export…", "shortcut": null, "why": "An export is already running." }), false));
    ui.key("Escape");
    ui.frame();
    right_click_on(&mut ui, &row);
    ui.click("tree-menu-cancel-transfer");
    ui.until("the export stopped", |ui| ui.document()["transfers"].as_array().is_some_and(|t| t.is_empty() || t[0]["stopping"] == true));
}

/// [`menu_on`] for a menu whose items differ from [`MENU_IDS`].
fn menu_on_any(ui: &mut Ui, row: &str) {
    right_click_on(ui, row);
}

/// A pg14 window of `size` with `shop` open in the tree.
fn shop_open_in(db: &dbee_testkit::TestDb, size: egui::Vec2) -> Ui {
    let mut ui = Ui::connected_with(db, Setup { size, ..Setup::default() });
    if ui.tag("tree-table-shop.orders").is_none() {
        ui.click("tree-schema-shop");
        ui.frame();
    }
    ui
}

/// Tab until `id` has the keyboard, at most 40 times.
fn tab_to(ui: &mut Ui, id: &str) {
    for _ in 0..40 {
        if ui.focused(id) {
            return;
        }
        ui.key("Tab");
        ui.frame();
    }
    panic!("Tab reaches `{id}`");
}

/// Shift+F10 on the row that has the keyboard, and a few frames for its menu.
fn shift_f10(ui: &mut Ui) -> Vec<String> {
    ui.key_with("F10", json!({ "shift": true }));
    for _ in 0..3 {
        ui.frame();
    }
    menu_items(ui)
}

/// The keys reach `id`: Tab from the tree's filter, row after row (the tree brings each row Tab
/// lands on into view), at most 300 times.
fn keys_to(ui: &mut Ui, id: &str) {
    ui.focus("tree-filter");
    for _ in 0..300 {
        if ui.focused(id) {
            return;
        }
        ui.key("Tab");
        ui.frame();
        ui.frame();
    }
    panic!("Tab from the filter reaches `{id}`");
}

/// One Tab (`shift`: Shift+Tab) in an open menu reaches `id`.
fn step_to(ui: &mut Ui, id: &str, shift: bool) {
    ui.key_with("Tab", json!({ "shift": shift }));
    ui.frame();
    ui.frame();
    assert!(ui.focused(id), "{} reaches `{id}`", if shift { "Shift+Tab" } else { "Tab" });
}

/// The keys alone, from the tree's filter: Tab reaches a table row and Shift+F10 opens its menu,
/// its first item on the keyboard; Tab reaches each of its entries in turn, Shift+Tab goes back,
/// Enter chooses Export…. The same on a schema row, whose Export tables… Enter chooses.
#[test]
fn shift_f10_opens_the_focused_rows_menu_for_the_keys() {
    let db = dbee_testkit::require_testdb!();
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let mut ui = shop_open_in(db, size);
        keys_to(&mut ui, "tree-table-shop.orders");
        assert_eq!(shift_f10(&mut ui), MENU_IDS, "{size:?}: the table row's menu");
        assert!(ui.focused("tree-menu-open"), "{size:?}: its first item has the keyboard");
        for id in &MENU_IDS[1..] {
            step_to(&mut ui, id, false);
        }
        step_to(&mut ui, "tree-menu-export", true);
        ui.key("Enter");
        ui.until("the export dialog", |ui| ui.inspect()["dialog"] == "export");
        ui.key("Escape");
        ui.frame();
        keys_to(&mut ui, "tree-schema-shop");
        assert_eq!(shift_f10(&mut ui), ["tree-menu-export-tables", "tree-menu-import-new-table"], "{size:?}: the schema row's menu");
        assert!(ui.focused("tree-menu-export-tables"), "{size:?}: its first item has the keyboard");
        step_to(&mut ui, "tree-menu-import-new-table", false);
        step_to(&mut ui, "tree-menu-export-tables", true);
        ui.key("Enter");
        ui.until("the several tables' dialog", |ui| ui.inspect()["dialog"] == "exportTables");
        ui.key("Escape");
        ui.frame();
    }
}

/// File ▸ Export Tables… is off with its reason while the tree has no schema selected, and with
/// one, reached and chosen by the keys alone, opens the several tables' dialog for it.
#[test]
fn file_export_tables_acts_on_the_schema_selected_in_the_tree() {
    let db = dbee_testkit::require_testdb!();
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let mut ui = Ui::connected_in(db, size);
        ui.focus("menu-File");
        ui.key("Enter");
        ui.frame();
        ui.frame();
        let entry = ui.tag("menu-schema.exportTables").unwrap_or_else(|| panic!("{size:?}: File lists Export Tables…"));
        assert_eq!(entry["value"]["label"], json!("Export Tables…"), "{size:?}");
        assert_eq!(entry.get("enabled"), Some(&json!(false)), "{size:?}: off with no schema selected");
        assert_eq!(entry["value"]["why"], json!("Select a schema or a table in the tree first."), "{size:?}");
        ui.key("Escape");
        ui.frame();
        ui.focus("tree-schema-shop");
        ui.key("Space");
        ui.frame();
        ui.focus("menu-File");
        ui.key("Enter");
        ui.frame();
        ui.frame();
        tab_to(&mut ui, "menu-schema.exportTables");
        ui.key("Enter");
        ui.until("the several tables' dialog", |ui| ui.inspect()["dialog"] == "exportTables");
        ui.key("Escape");
        ui.frame();
    }
}
