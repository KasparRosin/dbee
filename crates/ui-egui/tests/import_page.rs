//! The import page: the tab File ▸ Import into Table… and the tree's
//! Import… open, read through the armed `import.preview` and its canned draft.

mod common;

use common::Ui;
use serde_json::json;

type Json = serde_json::Value;

/// pg14 with `shop.orders` open in a table tab.
fn on_orders(db: &dbee_testkit::TestDb) -> Ui {
    let mut ui = Ui::connected(db);
    ui.open("shop", "orders");
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    ui
}

/// File ▸ `id`, then frames for what it opens.
fn file_menu(ui: &mut Ui, id: &str) {
    ui.click("menu-File");
    ui.frame();
    ui.click(&format!("menu-{id}"));
    ui.frame();
    ui.frame();
}

/// The open tabs of kind `import`.
fn import_tabs(ui: &mut Ui) -> Vec<Json> {
    let d = ui.document();
    d["tabs"].as_array().map(|t| t.iter().filter(|t| t["kind"] == "import").cloned().collect()).unwrap_or_default()
}

/// The id of the FROM dropdown that feeds table column `table`.
fn from(ui: &mut Ui, table: &str) -> String {
    let all = ui.inspect()["automation"].as_array().cloned().unwrap_or_default();
    let found = all.iter().find(|w| w["id"].as_str().is_some_and(|id| id.starts_with("import-from-")) && w["value"]["table"] == table);
    found.and_then(|w| w["id"].as_str().map(str::to_owned)).unwrap_or_else(|| panic!("a FROM dropdown for `{table}`"))
}

fn enabled(ui: &mut Ui, id: &str) -> bool {
    ui.tag(id).is_some_and(|t| t.get("enabled") != Some(&json!(false)))
}

/// The import page on `shop.orders` with a file read through the armed preview `preview`.
fn page_with(db: &dbee_testkit::TestDb, preview: Json) -> Ui {
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "preview": preview }));
    file_menu(&mut ui, "table.import");
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the draft", |ui| ui.tag("import-grid").is_some() && ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui
}

/// File ▸ Import into Table… (real, unarmed) opens the import tab for the active table, titled
/// for it; asked again from its table, it focuses the same tab; the tree's Import… opens the one
/// for the table clicked.
#[test]
fn import_into_table_opens_the_tab_and_focuses_it_again() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    let orders = ui.document()["active"].clone();
    file_menu(&mut ui, "table.import");
    let tabs = import_tabs(&mut ui);
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    assert_eq!(tabs[0]["title"], json!("Import into orders"));
    assert_eq!(ui.document()["active"], tabs[0]["id"], "the page is the active tab");
    assert!(ui.tag("import-file").is_some() && ui.tag("import-choose").is_some(), "the file bar drawn");
    ui.execute("tab.activate", json!({ "tab": orders }));
    ui.frame();
    file_menu(&mut ui, "table.import");
    assert_eq!(import_tabs(&mut ui).len(), 1, "no second page");
    assert_eq!(ui.document()["active"], tabs[0]["id"], "the same page, focused");
    // The tree's Import… on another table.
    if ui.tag("tree-table-shop.customers").is_none() {
        ui.click("tree-schema-shop");
        ui.frame();
    }
    ui.right_click("tree-table-shop.customers");
    ui.frame();
    ui.frame();
    ui.click("tree-menu-import");
    ui.frame();
    ui.frame();
    let tabs = import_tabs(&mut ui);
    assert_eq!(tabs.len(), 2, "{tabs:?}");
    assert!(tabs.iter().any(|t| t["title"] == "Import into customers" && ui.document()["active"] == t["id"]), "{tabs:?}");
}

/// The page opens on the name match: each table column's FROM names its file column, a column
/// the file lacks reads `default`; the file's facts, the file column no table column takes, the
/// rows as stored; the same-key choice has no answer, and IMPORT waits for one.
#[test]
fn the_page_shows_the_draft_and_waits_for_the_same_key_answer() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    assert_eq!(ui.value("import-facts"), json!("3 rows  5 columns"));
    let (product, currency) = (from(&mut ui, "product"), from(&mut ui, "currency"));
    assert_eq!(ui.value(&product), json!({ "table": "product", "from": "product", "index": 1, "generated": false, "needsValue": false }));
    assert_eq!(ui.value(&currency), json!({ "table": "currency", "from": null, "index": null, "generated": false, "needsValue": false }));
    assert_eq!(ui.value("import-note"), json!("Not imported: `note`."));
    assert!(ui.tag("import-match-by-name").is_none(), "matched by name: no MATCH BY NAME");
    assert_eq!(ui.value("import-cell-0-2")["text"], json!("3.50"), "the value as stored");
    assert_eq!(ui.value("import-same-key"), json!(null), "nothing preselected");
    assert!(!enabled(&mut ui, "import-run"), "IMPORT off until answered");
    let run = ui.drawn("import-run").center();
    ui.rest(run);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Choose what happens when a row's `id` is already there."), "why, on hover");
    ui.hover_away();
    ui.click("import-same-key-skip");
    ui.frame();
    assert_eq!(ui.value("import-same-key"), json!("skip"));
    assert!(enabled(&mut ui, "import-run"));
}

/// IMPORT into a table whose key the file feeds is off until STOP, UPDATE or SKIP is chosen, and
/// the page says so in words on the screen, whole, apart from the note line's other words, at
/// 1280 × 800 and at 640 × 420; once one is chosen the words go.
#[test]
fn import_off_for_the_same_key_answer_says_why_on_the_page() {
    const KEY_WHY: &str = "To import, choose STOP, UPDATE or SKIP below.";
    let db = dbee_testkit::require_testdb!();
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let mut ui = page_in(db, "table", size);
        assert!(!enabled(&mut ui, "import-run"), "{size:?}: IMPORT off until answered");
        assert_eq!(ui.value("import-why"), json!(KEY_WHY), "{size:?}");
        let why = ui.drawn("import-why");
        assert!(why.left() >= 0.0 && why.right() <= size.x && why.top() >= 0.0 && why.bottom() <= size.y, "{size:?}: in view: {why:?}");
        if ui.tag("import-note").is_some() {
            assert!(!why.intersects(ui.drawn("import-note")), "{size:?}: apart from the note");
        }
        // On one line where the page is wide enough; in the smallest window the words may wrap once.
        let most = if size.x >= 1280.0 { 1 } else { 2 };
        let rows = ui.texts().iter().find(|(_, g)| g.text() == KEY_WHY).map(|(_, g)| g.rows.len());
        assert!(rows.is_some_and(|n| n <= most), "{size:?}: on at most {most} line(s): {rows:?}");
        ui.click("import-same-key-skip");
        ui.frame();
        assert!(enabled(&mut ui, "import-run"), "{size:?}");
        assert!(ui.tag("import-why").is_none(), "{size:?}: the words go once answered");
    }
}

/// IMPORT off for a reason nothing else on the page shows (FILE typed and not yet read) says it
/// on the note line, in view, at 1280 × 800 and at 640 × 420; once FILE names the file read, the
/// words go.
#[test]
fn import_off_for_a_file_not_read_says_why_on_the_page() {
    const WHY: &str = "Press Enter to read the file named in FILE.";
    let db = dbee_testkit::require_testdb!();
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let mut ui = page_in(db, "table", size);
        ui.click("import-same-key-skip");
        ui.frame();
        let read = ui.value("import-file");
        ui.focus("import-file");
        ui.ctrl("A");
        ui.text("/nowhere/other.csv");
        ui.frame();
        assert!(!enabled(&mut ui, "import-run"), "{size:?}: IMPORT off");
        assert_eq!(ui.value("import-off"), json!(WHY), "{size:?}");
        let why = ui.drawn("import-off");
        assert!(why.left() >= 0.0 && why.right() <= size.x && why.top() >= 0.0 && why.bottom() <= size.y, "{size:?}: in view: {why:?}");
        ui.ctrl("A");
        ui.text(read.as_str().unwrap_or_default());
        ui.frame();
        assert!(ui.tag("import-off").is_none(), "{size:?}: the words go with the file read named again");
    }
}

/// A FROM changed by hand sends the whole matching with indexes: the new draft has it, the page
/// shows MATCH BY NAME, one file column may feed two table columns, and MATCH BY NAME goes back.
#[test]
fn a_column_matched_by_hand_reruns_the_preview_and_match_by_name_resets_it() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    let currency = from(&mut ui, "currency");
    ui.click(&currency);
    ui.frame();
    ui.click(&format!("{currency}-file-2"));
    ui.until("the new draft", |ui| ui.document()["import"]["draft"]["applied"][4]["from"] == json!(2));
    ui.frame();
    let applied = ui.document()["import"]["draft"]["applied"].clone();
    assert_eq!(applied[2], json!({ "table": "price", "from": 2 }), "price keeps its column: {applied}");
    assert_eq!(ui.value(&currency)["index"], json!(2));
    assert!(ui.tag("import-match-by-name").is_some(), "differs from the name match");
    ui.click("import-match-by-name");
    ui.until("the name match back", |ui| ui.document()["import"]["draft"]["applied"][4]["from"].is_null());
    ui.frame();
    assert!(ui.tag("import-match-by-name").is_none());
}

/// While the preview is read again the old rows stay, dimmed, and the file bar's fact says
/// READING; once the read has ended the rows are back at full strength with their facts.
#[test]
fn the_old_rows_dim_while_the_preview_is_read_again() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    let facts = ui.value("import-facts");
    let rows = ui.value("import-grid")["rows"].clone();
    assert_eq!(ui.value("import-grid")["dimmed"], json!(false), "a read draft is not dimmed");
    // The preview is read for 1.5 s and then refused, so the last draft is kept.
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "fail": { "code": "badFile", "afterMs": 1500 } }));
    let currency = from(&mut ui, "currency");
    ui.click(&currency);
    ui.frame();
    ui.click(&format!("{currency}-file-2"));
    // Each frame drawn while the preview runs shows the old rows dimmed and READING.
    let mut seen = Vec::new();
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(10));
        ui.frame();
        // One frame's grid and facts: both come from the same state of the preview.
        let [grid, fact] = ui.values(["import-grid", "import-facts"]);
        seen.push((grid["dimmed"].clone(), fact.clone()));
        if grid["dimmed"] == json!(false) {
            break;
        }
        assert_eq!(grid["rows"], rows, "the old rows stay");
    }
    assert!(seen.iter().any(|(d, f)| *d == json!(true) && *f == json!("Reading…")), "dimmed and READING while it reads: {seen:?}");
    assert!(seen.iter().all(|(d, f)| (*d == json!(true)) == (*f == json!("Reading…"))), "together: {seen:?}");
    assert_eq!(ui.value("import-facts"), facts, "the facts back with the draft");
}

/// FILE names another file whose preview was refused: the old draft is of the first file, so
/// IMPORT is off until FILE's file has been read.
#[test]
fn import_is_off_while_file_names_a_file_the_draft_is_not_of() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    ui.click("import-same-key-skip");
    ui.frame();
    assert!(enabled(&mut ui, "import-run"), "the read file may be imported");
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "fail": { "code": "badFile" } }));
    let other = ui.home.home.join("other.csv");
    std::fs::write(&other, "id;product\n1;Tea\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&other.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the refused read", |ui| ui.document()["import"]["previewing"].is_null());
    ui.frame();
    assert!(!enabled(&mut ui, "import-run"), "not the first file's rows under the second file's name");
}

/// A NOT NULL column without a default and without a source: its FROM has the error edge, the
/// note line says it in danger, and IMPORT is off with the same words, all in view at 640 × 420.
#[test]
fn a_column_that_needs_a_value_stops_the_import_in_view() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("needsValue"));
    let words = "`currency` needs a value: choose its column from the file.";
    assert_eq!(ui.value("import-note"), json!(words));
    let currency = from(&mut ui, "currency");
    assert_eq!(ui.value(&currency)["needsValue"], json!(true));
    ui.click("import-same-key-stop");
    ui.frame();
    assert!(!enabled(&mut ui, "import-run"));
    let run = ui.drawn("import-run").center();
    ui.rest(run);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == words), "IMPORT's hover");
}

/// A value the preview can't store: the band names the row and the column with the engine's
/// words, the cell is marked, IMPORT is off.
#[test]
fn a_value_that_cant_be_stored_shows_the_band_and_the_cell() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("problems"));
    assert_eq!(ui.value("import-band"), json!({ "heading": "Row 2 can't be stored", "message": "price: \"2,8x\" is not a number" }));
    assert_eq!(ui.value("import-cell-1-2")["failed"], json!(true));
    ui.click("import-same-key-stop");
    ui.frame();
    assert!(!enabled(&mut ui, "import-run"));
}

/// A draft of `names` columns, matched by name, one row read, and `problems` from its scan.
fn draft_of(names: &[&str], problems: Json) -> Json {
    let cols: Vec<Json> = names
        .iter()
        .map(|n| json!({ "name": n, "typeLabel": "text", "notNull": false, "hasDefault": false, "generated": false, "key": false }))
        .collect();
    let files: Vec<Json> = names.iter().enumerate().map(|(i, n)| json!({ "index": i, "name": n, "example": "x" })).collect();
    let applied: Vec<Json> = names.iter().enumerate().map(|(i, n)| json!({ "table": n, "from": i })).collect();
    let row: Vec<Json> = names.iter().map(|n| json!(format!("{n} 1"))).collect();
    let used = json!({ "delimiter": ",", "decimal": "point", "dates": "ymd", "datesAmbiguous": false, "bom": false });
    json!({
        "seq": 1, "path": "/tmp/names.csv", "bytes": 10, "format": "csv", "detected": used, "used": used,
        "fileColumns": files, "tableColumns": cols, "byName": applied, "applied": applied, "unused": [], "needsValue": [],
        "scan": { "records": 9, "complete": true, "problems": problems }, "key": null, "sameKey": "stop", "rows": [row]
    })
}

/// A problem the scan found without a column (a row with too many fields) is the row's as read:
/// the band names the row and the file's line, and no cell is marked.
#[test]
fn a_problem_without_a_column_says_its_row_and_line() {
    let db = dbee_testkit::require_testdb!();
    let problem = json!([{ "row": 7, "line": 9, "message": "it has 4 fields; the header has 2." }]);
    let mut ui = page_with(db, draft_of(&["id", "name"], problem));
    assert_eq!(
        ui.value("import-band"),
        json!({ "heading": "Row 7 can't be read", "message": "Line 9 of the file: it has 4 fields; the header has 2." })
    );
    drop(ui);
    let problem = json!([{ "row": 1, "line": 2, "column": "", "message": "it has 3 fields; the header has 2." }]);
    let mut ui2 = page_with(db, draft_of(&["id", "name"], problem));
    assert_eq!(ui2.value("import-band")["heading"], json!("Row 1 can't be read"), "a row in view without a column is read, not stored");
    assert!(ui2.inspect()["automation"].as_array().unwrap().iter().all(|w| w["value"]["failed"] != json!(true)), "no cell marked");
}

/// At 640 × 420 what stops the import (the note line, the band, IMPORT) is drawn inside the
/// window without scrolling.
#[test]
fn what_stops_the_import_is_in_view_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.open("shop", "orders");
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    ui.execute("test.fakeTransfer", json!({ "preview": "problems" }));
    file_menu(&mut ui, "table.import");
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, "id\n1\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.until("the draft", |ui| ui.tag("import-band").is_some());
    ui.frame();
    for id in ["import-note", "import-band", "import-run"] {
        let r = ui.drawn(id);
        assert!(r.top() >= 0.0 && r.bottom() <= 420.0, "{id} in view: {r:?}");
    }
}

/// The import page at 640 × 420 on `shop.orders`, a file read through the armed preview `preview`.
fn small_page(db: &dbee_testkit::TestDb, preview: &str) -> Ui {
    page_in(db, preview, egui::vec2(640.0, 420.0))
}

/// The import page in a window of `size` on `shop.orders`, a file read through the armed preview
/// `preview`.
fn page_in(db: &dbee_testkit::TestDb, preview: &str, size: egui::Vec2) -> Ui {
    let mut ui = Ui::connected_in(db, size);
    ui.open("shop", "orders");
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    ui.execute("test.fakeTransfer", json!({ "preview": preview }));
    file_menu(&mut ui, "table.import");
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, "id\n1\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.until("the draft", |ui| ui.tag("import-grid").is_some() && ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui
}

/// At 640 × 420 the grid is given its FROM row, its header and three rows, never only its header:
/// the page scrolls to it, and IMPORT stays in view at the page's foot meanwhile.
#[test]
fn the_small_window_gives_the_grid_three_rows_and_keeps_import_in_view() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = small_page(db, "table");
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 420.0));
    let grid = common::scroll_to_grid(&mut ui, 36.0 + 30.0 + 3.0 * 26.0, |ui| {
        assert!(window.contains_rect(ui.drawn("import-run")) && ui.drawn("import-run").height() >= 24.0, "IMPORT in view");
    });
    assert!(grid.height() >= 36.0 + 30.0 + 3.0 * 26.0, "the grid's FROM row, header and three rows: {grid:?}");
    assert!(grid.bottom() <= ui.drawn("import-same-key").top() + 0.5, "the grid {grid:?} above the bottom bar");
}

/// At 640 × 420 the read-as row keeps DELIMITER, DECIMAL and DATES whole and apart, and the bottom
/// bar keeps the same-key choice clear of ROWS, CANCEL and IMPORT, all in view; the key column's
/// mark is the key icon, not a letter, and no line shows a name's backticks.
#[test]
fn the_small_window_keeps_the_read_as_row_and_the_bottom_bar_apart() {
    let db = dbee_testkit::require_testdb!();
    let ui = small_page(db, "table");
    let read_as = ["import-delimiter", "import-decimal", "import-dates"];
    let bottom = ["import-same-key", "import-rows", "import-cancel", "import-run"];
    for id in read_as.iter().chain(&bottom) {
        let r = ui.drawn(id);
        assert!(r.left() >= 0.0 && r.right() <= 640.0 && r.top() >= 0.0 && r.bottom() <= 420.0, "{id} in view: {r:?}");
    }
    for id in read_as {
        assert!(ui.drawn(id).width() >= 120.0, "{id} whole: {:?}", ui.drawn(id));
    }
    for (i, a) in read_as.iter().enumerate() {
        for b in &read_as[i + 1..] {
            assert!(!ui.drawn(a).intersects(ui.drawn(b)), "{a} and {b} apart");
        }
    }
    let choice = ui.drawn("import-same-key");
    for id in &bottom[1..] {
        assert!(!choice.intersects(ui.drawn(id)), "the same-key choice and {id} apart: {choice:?} {:?}", ui.drawn(id));
    }
    let texts = ui.texts();
    assert!(!texts.iter().any(|(_, g)| g.text().contains('⚿')), "the key mark is the icon");
    let ticked: Vec<String> = texts.iter().map(|(_, g)| g.text().to_owned()).filter(|t| t.contains('`')).collect();
    assert!(ticked.is_empty(), "no backticks drawn: {ticked:?}");
}

/// The table bar's IMPORT (real, unarmed) opens the import page for its table and focuses it.
#[test]
fn the_table_bars_import_opens_the_page() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    assert!(enabled(&mut ui, "table-import"), "IMPORT is on: {:?}", ui.tag("table-import"));
    ui.click("table-import");
    ui.frame();
    ui.frame();
    let tabs = import_tabs(&mut ui);
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    assert_eq!(tabs[0]["title"], json!("Import into orders"));
    assert_eq!(ui.document()["active"], tabs[0]["id"], "the page is the active tab");
}

/// A running import (armed): IMPORT says its share and takes no click, CANCEL stops it; while it
/// commits, CANCEL is off with the reason; the read-as choices and the same-key choice are off.
#[test]
fn a_running_import_shows_its_share_then_commits() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 2000, "stepMs": 2000 }));
    ui.click("import-same-key-skip");
    ui.frame();
    ui.click("import-run");
    ui.until("running", |ui| ui.value("import-run")["state"] == json!("running"));
    assert!(!enabled(&mut ui, "import-run"), "IMPORT takes no click while it runs");
    assert!(enabled(&mut ui, "import-cancel"), "CANCEL stops it");
    assert!(!enabled(&mut ui, "import-decimal"), "the read-as choices are off");
    ui.until("committing", |ui| ui.value("import-run")["state"] == json!("committing"));
    assert!(!enabled(&mut ui, "import-cancel"), "a commit can't be stopped");
    let cancel = ui.drawn("import-cancel").center();
    ui.rest(cancel);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Nearly done: the import is being committed."), "why, on hover");
}

/// The page's grid is a preview: a click on a cell selects nothing and opens no editor; a table
/// wider than the page scrolls sideways, the FROM row with it.
#[test]
fn the_preview_grid_takes_no_edit_and_a_wide_table_scrolls() {
    let db = dbee_testkit::require_testdb!();
    let n = 20;
    let cols: Vec<Json> = (0..n)
        .map(|i| json!({ "name": format!("c{i}"), "typeLabel": "text", "notNull": false, "hasDefault": false, "generated": false, "key": false }))
        .collect();
    let files: Vec<Json> = (0..n).map(|i| json!({ "index": i, "name": format!("c{i}"), "example": "x" })).collect();
    let applied: Vec<Json> = (0..n).map(|i| json!({ "table": format!("c{i}"), "from": i })).collect();
    let row: Vec<Json> = (0..n).map(|i| json!(format!("value {i}"))).collect();
    let used = json!({ "delimiter": ",", "decimal": "point", "dates": "ymd", "datesAmbiguous": false, "bom": false });
    let draft = json!({
        "seq": 1, "path": "/tmp/wide.csv", "bytes": 10, "format": "csv", "detected": used, "used": used,
        "fileColumns": files, "tableColumns": cols, "byName": applied, "applied": applied, "unused": [], "needsValue": [],
        "scan": { "records": 1, "complete": true, "problems": [] }, "key": null, "sameKey": "stop", "rows": [row]
    });
    let mut ui = page_with(db, draft);
    let last = from(&mut ui, &format!("c{}", n - 1));
    assert_eq!(ui.tag(&last).map(|t| t["visible"].clone()), Some(json!(false)), "the last column is out of view");
    // A click on a cell: nothing is selected, no editor opens.
    ui.click("import-cell-0-0");
    ui.frame();
    assert!(ui.document()["selection"].is_null() || ui.document()["selection"] == json!([]), "{}", ui.document()["selection"]);
    assert!(ui.inspect()["editor"].is_null(), "no editor");
    assert_eq!(ui.document()["active"], import_tabs(&mut ui)[0]["id"], "still on the page");
    // Scrolled right, the last column's FROM comes into view.
    let at = ui.drawn("import-cell-0-0").center();
    ui.hover(at);
    ui.frame_with(vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(-4000.0, 0.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    }]);
    for _ in 0..12 {
        ui.frame();
    }
    assert!(ui.tag(&last).is_some_and(|t| t["visible"] != json!(false)), "reached by scrolling right");
}

/// Table columns named so that a name-based id would collide (`a` and `a-default`, `a-0`): each
/// FROM dropdown has its own id, and each list's rows their own.
#[test]
fn from_ids_never_collide_whatever_the_column_names() {
    let db = dbee_testkit::require_testdb!();
    let names = ["a", "a-default", "a-0"];
    let cols: Vec<Json> = names
        .iter()
        .map(|n| json!({ "name": n, "typeLabel": "text", "notNull": false, "hasDefault": false, "generated": false, "key": false }))
        .collect();
    let files: Vec<Json> = names.iter().enumerate().map(|(i, n)| json!({ "index": i, "name": n, "example": "x" })).collect();
    let applied: Vec<Json> = names.iter().enumerate().map(|(i, n)| json!({ "table": n, "from": i })).collect();
    let used = json!({ "delimiter": ",", "decimal": "point", "dates": "ymd", "datesAmbiguous": false, "bom": false });
    let draft = json!({
        "seq": 1, "path": "/tmp/names.csv", "bytes": 10, "format": "csv", "detected": used, "used": used,
        "fileColumns": files, "tableColumns": cols, "byName": applied, "applied": applied, "unused": [], "needsValue": [],
        "scan": { "records": 1, "complete": true, "problems": [] }, "key": null, "sameKey": "stop", "rows": [["1", "2", "3"]]
    });
    let mut ui = page_with(db, draft);
    let ids: Vec<String> = names.iter().map(|n| from(&mut ui, n)).collect();
    // With `a`'s list open its rows' ids stand beside the other dropdowns' (`…-default`, `…-0`).
    ui.click(&ids[0]);
    ui.frame();
    let all: Vec<String> =
        ui.inspect()["automation"].as_array().cloned().unwrap_or_default().iter().filter_map(|w| w["id"].as_str().map(str::to_owned)).collect();
    assert!(all.iter().any(|a| a.starts_with(&format!("{}-", ids[0]))), "`a`'s list is open: {all:?}");
    for id in &ids {
        assert_eq!(all.iter().filter(|a| *a == id).count(), 1, "`{id}` once among {all:?}");
    }
    ui.frame();
    let rows: Vec<String> = all_ids(&mut ui).into_iter().filter(|i| i.starts_with(&format!("{}-", ids[0]))).collect();
    let mut unique = rows.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(rows.len(), names.len() + 1, "a row per file column and `default`: {rows:?}");
    assert_eq!(unique.len(), rows.len(), "no two rows alike: {rows:?}");
    assert!(!rows.iter().any(|r| ids.contains(r)), "no row shares a dropdown's id: {rows:?} {ids:?}");
}

/// Every automation id of the last frame, in drawing order.
fn all_ids(ui: &mut Ui) -> Vec<String> {
    ui.inspect()["automation"].as_array().cloned().unwrap_or_default().iter().filter_map(|w| w["id"].as_str().map(str::to_owned)).collect()
}

/// An import that ends (armed): the page closes, the table's tab comes forward, and the notice
/// says what was imported and what the same-key answer did.
#[test]
fn a_done_import_closes_the_page_and_says_what_it_did() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 300, "stepMs": 100, "rows": 1204, "total": 1204 }));
    ui.click("import-same-key-skip");
    ui.frame();
    ui.click("import-run");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!("Imported 1,084 rows into orders: 1,084 added, 120 skipped, already there."));
    ui.frame();
    assert!(import_tabs(&mut ui).is_empty(), "the page closed");
    let d = ui.document();
    let active = d["tabs"].as_array().and_then(|t| t.iter().find(|t| t["id"] == d["active"]).cloned());
    let title = active.map(|t| t["title"].clone()).unwrap_or_default();
    assert!(title.as_str().is_some_and(|t| t.ends_with("orders")), "the table's tab came forward: {title}");
}

/// An import that ends with the engine's warnings (armed), into a table and into a new table: the
/// notice lists each warning and stays until closed, well past a notice's few seconds.
#[test]
fn a_done_imports_warnings_are_shown_and_stay() {
    let db = dbee_testkit::require_testdb!();
    for preview in ["table", "newTable"] {
        let mut ui = if preview == "table" { page_with(db, json!("table")) } else { new_table_page(db) };
        ui.execute(
            "test.fakeTransfer",
            json!({ "preview": preview, "ms": 300, "stepMs": 100, "rows": 3, "total": 3, "warnings": ["sequenceNotAdvanced"] }),
        );
        if preview == "table" {
            ui.click("import-same-key-skip");
            ui.frame();
        }
        ui.click("import-run");
        // The notice of the import, among the notices on the screen.
        let slot = |ui: &mut Ui| {
            let done = |v: &str| v.starts_with("Imported") || v.starts_with("Created");
            ["", "-2", "-3"].into_iter().find(|s| ui.tag(&format!("notice{s}")).is_some_and(|n| n["value"].as_str().is_some_and(done)))
        };
        ui.until("the import's notice", |ui| slot(ui).is_some());
        let s = slot(&mut ui).unwrap_or_default();
        let all: Vec<Json> = ["", "-2", "-3"].iter().filter_map(|s| ui.tag(&format!("notice{s}")).map(|n| n["value"].clone())).collect();
        let warned = ui.tag(&format!("notice-warnings{s}")).map(|t| t["value"].clone());
        assert_eq!(warned, Some(json!(["sequenceNotAdvanced"])), "{preview}: the engine's warning is on the notice: {all:?}");
        ui.frames_while(|_| true, 10.0, |_, _| {});
        assert!(slot(&mut ui).is_some(), "{preview}: a notice with a warning stays until closed");
    }
}

/// An import that fails (armed): the page stays with the band and the engine's words, its
/// controls back, and no toast: the band is where the user acted.
#[test]
fn a_failed_import_stays_on_the_page_with_its_band() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 400, "fail": { "code": "server", "afterMs": 100 } }));
    ui.click("import-same-key-skip");
    ui.frame();
    ui.click("import-run");
    ui.until("the band", |ui| ui.tag("import-band").is_some());
    ui.frame();
    assert_eq!(import_tabs(&mut ui).len(), 1, "the page stays");
    assert!(enabled(&mut ui, "import-run"), "IMPORT is back");
    assert!(ui.tag("notice").is_none(), "no toast while the page is the active tab");
}

/// An import that fails (armed) while another tab is in front: its notice says the engine's
/// words, as the page's band does, not words of its own.
#[test]
fn a_failed_import_behind_another_tab_says_the_engines_words() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    let page = import_tabs(&mut ui)[0]["id"].clone();
    let d = ui.document();
    let other = d["tabs"].as_array().and_then(|t| t.iter().find(|t| t["id"] != page).map(|t| t["id"].clone())).unwrap_or_default();
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 600, "fail": { "code": "server", "afterMs": 400 } }));
    ui.click("import-same-key-skip");
    ui.frame();
    ui.click("import-run");
    ui.frame();
    ui.execute("tab.activate", json!({ "tab": other }));
    ui.until("the notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|v| v.contains("failed"))));
    let said = ui.value("notice");
    ui.execute("tab.activate", json!({ "tab": page }));
    ui.until("the band", |ui| ui.tag("import-band").is_some());
    let band = ui.value("import-band")["message"].as_str().unwrap_or_default().to_owned();
    assert!(
        !band.is_empty() && said.as_str().is_some_and(|s| s.contains(band.trim_end_matches('.'))),
        "the notice {said} says the engine's words: {band}"
    );
}

/// After a failed import, a choice that reads the preview again ends the run's band: what the
/// page shows next is the new preview's, never the old run's failure over it.
#[test]
fn a_new_preview_ends_the_failed_runs_band() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 400, "fail": { "code": "server", "afterMs": 100 } }));
    ui.click("import-same-key-skip");
    ui.frame();
    ui.click("import-run");
    ui.until("the band", |ui| ui.tag("import-band").is_some());
    ui.execute("test.fakeTransfer", json!({ "preview": "table" }));
    let currency = from(&mut ui, "currency");
    ui.click(&currency);
    ui.frame();
    ui.click(&format!("{currency}-file-2"));
    ui.until("the new draft", |ui| ui.document()["import"]["draft"]["applied"][4]["from"] == json!(2));
    ui.frame();
    assert!(ui.tag("import-band").is_none(), "the old run's band went with the new preview: {:?}", ui.tag("import-band"));
}

/// The read of another file refused: why is said under FILE, where the file was named, not in a
/// notice, and IMPORT is off with the same words.
#[test]
fn a_refused_read_of_another_file_says_why_under_file() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "fail": { "code": "badFile" } }));
    let other = ui.home.home.join("other.csv");
    std::fs::write(&other, "id;product\n1;Tea\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&other.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the refused read", |ui| ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui.frame();
    let said = ui.tag("import-file-error").map(|t| t["value"].clone());
    assert!(said.as_ref().and_then(Json::as_str).is_some_and(|s| !s.is_empty()), "the reason under FILE: {said:?}");
    assert!(ui.tag("notice").is_none(), "not a notice: {:?}", ui.tag("notice"));
    assert!(!enabled(&mut ui, "import-run"));
    // The rows and facts still shown are the first file's: dimmed, and no facts beside FILE.
    assert_eq!(ui.value("import-grid")["dimmed"], json!(true), "the old rows dimmed");
    assert!(ui.tag("import-facts").is_none(), "no facts of another file beside FILE: {:?}", ui.tag("import-facts"));
    let run = ui.drawn("import-run").center();
    ui.rest(run);
    let said = said.and_then(|s| s.as_str().map(str::to_owned)).unwrap_or_default();
    assert!(ui.texts().iter().any(|(_, g)| g.text() == said), "IMPORT's hover says it too");
}

/// At 640 × 420, with a refused read's line under FILE taking room, the grid keeps to what is left
/// above the bottom bar: no header of the grid is seen on the same-key line, and the grid's area
/// ends where the line begins.
#[test]
fn the_small_window_keeps_the_grid_off_the_same_key_line() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = small_page(db, "table");
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "fail": { "code": "badFile" } }));
    let other = ui.home.home.join("other.csv");
    std::fs::write(&other, "id;product\n1;Tea\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&other.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the refused read", |ui| ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui.frame();
    assert!(ui.tag("import-file-error").is_some(), "the refused read's line under FILE");
    let key = ui.drawn("import-same-key");
    // A header cell reads `<name>  <type>`; only the visible part of a text counts.
    let over: Vec<String> = ui
        .shapes()
        .into_iter()
        .filter_map(|(clip, s)| match s {
            egui::Shape::Text(t) => {
                let seen = t.galley.rect.translate(t.pos.to_vec2()).intersect(clip);
                (seen.is_positive() && seen.intersects(key) && t.galley.text().contains("  ")).then(|| t.galley.text().to_owned())
            }
            _ => None,
        })
        .collect();
    assert!(over.is_empty(), "the grid's header over the same-key line {key:?}: {over:?}");
    let grid = ui.drawn("import-grid");
    assert!(grid.bottom() <= key.top() + 0.5, "the grid {grid:?} ends above the same-key line {key:?}");
}

// ---- Import as a new table --------------------------------------------------------------

/// The new-table page on `shop` with a file read through the armed new-table draft.
fn new_table_page(db: &dbee_testkit::TestDb) -> Ui {
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "preview": "newTable" }));
    ui.execute("schema.importNewTable", json!({ "schema": "shop", "dialog": true }));
    ui.frame();
    ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the draft", |ui| ui.tag("newtable-columns").is_some() && ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui
}

/// The page opens on the engine's suggestion: TABLE `prices`, a COLUMNS row per file column with
/// its name and type, `id` the key; no FROM row and no same-key choice; IMPORT is on.
#[test]
fn a_new_table_opens_on_the_engines_names_and_types() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    assert_eq!(ui.value("newtable-name"), json!("prices"));
    assert_eq!(ui.value("newtable-columns"), json!({ "columns": 5, "addId": false }));
    assert_eq!(ui.value("newtable-key-0"), json!(true), "`id` is the key");
    assert_eq!(ui.value("newtable-col-name-1"), json!("product"));
    assert_eq!(ui.value("newtable-col-type-2"), json!("numeric"));
    let row: Vec<Json> = ui.inspect()["automation"].as_array().cloned().unwrap_or_default();
    assert!(!row.iter().any(|w| w["id"].as_str().is_some_and(|id| id.starts_with("import-from-"))), "no FROM row");
    assert!(ui.tag("import-same-key").is_none(), "no same-key choice");
    assert_eq!(ui.value("import-cell-0-2")["text"], json!("3.50"), "the rows under the new names");
    assert!(enabled(&mut ui, "import-run"));
}

/// The page's controls without words of their own are named for screen readers by what they do:
/// INCLUDE by its column, a FROM dropdown by the table column it feeds.
#[test]
fn include_and_from_are_named_for_their_columns() {
    use egui_kittest::kittest::Queryable;
    let db = dbee_testkit::require_testdb!();
    let ui = new_table_page(db);
    assert!(ui.harness.query_by_label("Include product").is_some(), "INCLUDE named");
    drop(ui);
    let ui = page_with(db, json!("table"));
    assert!(ui.harness.query_by_label("product from product").is_some(), "FROM named for its table column");
}

/// KEY moves to the column clicked; INCLUDE unticked leaves the column out of the preview; each
/// change reruns the preview with the whole list.
#[test]
fn key_moves_and_include_leaves_a_column_out() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    ui.click("newtable-key-1");
    ui.until("the key moved", |ui| ui.document()["import"]["draft"]["newTable"]["columns"][1]["key"] == json!(true));
    ui.frame();
    let cols = ui.document()["import"]["draft"]["newTable"]["columns"].clone();
    assert_eq!(cols[0]["key"], json!(false), "at most one key: {cols}");
    assert_eq!(ui.value("newtable-key-1"), json!(true));
    ui.click("newtable-include-4");
    ui.until("note left out", |ui| ui.document()["import"]["draft"]["newTable"]["columns"][4]["include"] == json!(false));
    ui.frame();
    assert_eq!(ui.value("import-grid")["columns"], json!(4), "four columns in the preview");
}

/// KEY turned off on the only key column brings dbee's added key back: a new table never ends up
/// without a key unless the user leaves out the added column itself.
#[test]
fn turning_the_key_off_brings_the_added_key_back() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    assert_eq!(ui.value("newtable-key-0"), json!(true), "`id` is the key");
    ui.click("newtable-key-0");
    ui.until("the added key back", |ui| ui.document()["import"]["draft"]["newTable"]["addId"] == json!(true));
    ui.frame();
    assert_eq!(ui.value("newtable-key-id"), json!(true), "the added column is the key");
    let cols = ui.document()["import"]["draft"]["newTable"]["columns"].clone();
    assert!(cols.as_array().into_iter().flatten().all(|c| c["key"] == json!(false)), "no file column is the key: {cols}");
}

/// A TYPE chosen in COLUMNS reaches `import.preview` with the whole list, and the column shows
/// the draft's type once it is read.
#[test]
fn a_changed_type_reaches_the_preview() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    let before = ui.document()["import"]["draft"]["newTable"].clone();
    assert_eq!(before["columns"][2]["type"], json!("numeric"));
    ui.click("newtable-col-type-2");
    ui.frame();
    ui.click("newtable-col-type-2-text");
    ui.until("the new type read", |ui| ui.document()["import"]["draft"]["newTable"]["columns"][2]["type"] == json!("text"));
    ui.frame();
    let after = ui.document()["import"]["draft"]["newTable"].clone();
    for n in [0, 1, 3, 4] {
        assert_eq!(after["columns"][n], before["columns"][n], "the other columns sent as they were");
    }
    assert_eq!(ui.value("newtable-col-type-2"), json!("text"));
}

/// A draft with dbee's added key column: its row comes first with KEY on and `id  added`;
/// unticking it reads the preview again without it.
#[test]
fn the_added_id_row_comes_first_and_can_be_left_out() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    let mut draft = ui.document()["import"]["draft"].clone();
    draft["newTable"]["addId"] = json!(true);
    for c in draft["newTable"]["columns"].as_array_mut().into_iter().flatten() {
        c["key"] = json!(false);
    }
    ui.execute("test.fakeTransfer", json!({ "preview": draft }));
    ui.focus("import-file");
    ui.key("Enter");
    ui.until("the draft with the added id", |ui| ui.document()["import"]["draft"]["newTable"]["addId"] == json!(true));
    ui.frame();
    assert_eq!(ui.value("newtable-columns"), json!({ "columns": 5, "addId": true }));
    assert_eq!(ui.value("newtable-key-id"), json!(true), "the added column is the key");
    assert!(ui.drawn("newtable-key-id").top() < ui.drawn("newtable-key-0").top(), "it comes first");
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "id  added"), "named as added");
    ui.execute("test.fakeTransfer", json!({ "preview": "newTable" }));
    ui.click("newtable-include-id");
    ui.until("read without it", |ui| ui.document()["import"]["draft"]["newTable"]["addId"] == json!(false));
    ui.frame();
    assert!(ui.tag("newtable-key-id").is_none(), "its row is gone");
}

/// An empty TABLE name: the field's error, the reason beside it, IMPORT off with the same words.
#[test]
fn an_empty_table_name_stops_the_import() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    ui.focus("newtable-name");
    ui.ctrl("A");
    ui.key("Backspace");
    ui.frame();
    ui.frame();
    assert_eq!(ui.value("newtable-error"), json!("A name can't be empty."));
    assert!(!enabled(&mut ui, "import-run"), "IMPORT off");
}

/// An empty column NAME: the field's error, and IMPORT off with the reason (the page never sends
/// the old name in its place).
#[test]
fn an_empty_column_name_stops_the_import() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    ui.focus("newtable-col-name-1");
    ui.ctrl("A");
    ui.key("Backspace");
    ui.frame();
    ui.frame();
    assert_eq!(ui.value("newtable-col-name-1"), json!(""));
    assert!(!enabled(&mut ui, "import-run"), "IMPORT off");
}

/// A second file gets the engine's names for it: what was typed for the first file's TABLE is not
/// carried over, even when the column count is the same.
#[test]
fn a_second_file_takes_the_engines_names_not_the_first_files() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    ui.focus("newtable-name");
    ui.ctrl("A");
    ui.text("my_prices");
    ui.frame();
    assert_eq!(ui.value("newtable-name"), json!("my_prices"));
    let other = ui.home.home.join("other.csv");
    std::fs::write(&other, "id;product;price;valid_from;note\n2;Tea;2,10;02.03.2026;green\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&other.display().to_string());
    ui.key("Enter");
    ui.until("the second file read", |ui| {
        ui.document()["import"]["draft"]["path"].as_str().is_some_and(|p| p.ends_with("other.csv")) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    assert_eq!(ui.value("newtable-name"), json!("prices"), "the engine's name for the new file");
}

/// A done import into a new table (armed) closes the page and says what it made.
#[test]
fn a_new_table_import_says_what_it_created() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = new_table_page(db);
    ui.execute("test.fakeTransfer", json!({ "preview": "newTable", "ms": 300, "stepMs": 100, "rows": 1204, "total": 1204 }));
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    for _ in 0..4 {
        ui.frame();
    }
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Created shop.prices with 1,204 rows."), "the notice");
}

/// The stroke colours of the rings drawn inside `within` (the key icon's bow).
fn rings_in(ui: &Ui, within: egui::Rect) -> Vec<egui::Color32> {
    ui.shapes()
        .into_iter()
        .filter_map(|(_, s)| match s {
            egui::Shape::Circle(c) if within.contains(c.center) && c.stroke.width > 0.0 => Some(c.stroke.color),
            _ => None,
        })
        .collect()
}

/// KEY says which column is the key by its colour, as the grid's header does: the key colour on,
/// faint off; and the read-as row stands above TABLE and COLUMNS, as on the import page, since
/// how the file is read comes before what is made of it.
#[test]
fn the_key_on_is_drawn_in_the_key_colour_and_read_as_comes_first() {
    let db = dbee_testkit::require_testdb!();
    let ui = new_table_page(db);
    let t = dbee_ui_egui::theme::tokens(&ui.harness.ctx);
    assert_eq!(rings_in(&ui, ui.drawn("newtable-key-0")), [t.key], "`id`, the key");
    assert_eq!(rings_in(&ui, ui.drawn("newtable-key-1")), [t.text_faint], "`product`, not the key");
    assert!(ui.drawn("import-delimiter").bottom() <= ui.drawn("newtable-name").top(), "DELIMITER above TABLE");
}

// ---- The keyboard ---------------------------------------------------------------------------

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

/// Tab from where the keyboard is until `id` has it, at most `most` times: the ids passed.
fn tab_to(ui: &mut Ui, id: &str, most: usize) -> Vec<String> {
    let mut trail = Vec::new();
    while trail.last().map(String::as_str) != Some(id) && trail.len() < most {
        trail.push(press(ui, "Tab"));
    }
    assert_eq!(trail.last().map(String::as_str), Some(id), "Tab reaches `{id}`: {trail:?}");
    trail
}

/// The import page opens with the keyboard on FILE; by keys alone the same-key choice is
/// answered (Tab to it, Space) and IMPORT is reached by Tab and run with Enter.
#[test]
fn the_import_page_is_driven_by_keys_alone() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 300 }));
    file_menu(&mut ui, "table.import");
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    ui.frame();
    assert_eq!(focused_id(&mut ui), "import-file", "the keyboard starts on FILE");
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n").unwrap();
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the draft", |ui| ui.tag("import-grid").is_some() && ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui.focus("import-file");
    let trail = tab_to(&mut ui, "import-same-key-stop", 40);
    assert!(!trail.contains(&"import-run".to_owned()), "IMPORT is off until answered, so Tab passes it: {trail:?}");
    press(&mut ui, "Space");
    assert_eq!(ui.value("import-same-key"), json!("stop"), "Space chose STOP");
    tab_to(&mut ui, "import-run", 40);
    ui.key("Enter");
    ui.frame();
    ui.until("the import started", |ui| ui.tag("import-run").is_none_or(|t| t["value"]["state"] != "ready"));
}

/// The new-table page opens with the keyboard on FILE, and IMPORT is reached by Tab past every
/// COLUMNS row and run with Enter, also at 640 × 420.
#[test]
fn the_new_table_page_reaches_import_by_tab() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = on_orders(db);
    ui.execute("test.fakeTransfer", json!({ "preview": "newTable", "ms": 300 }));
    ui.execute("schema.importNewTable", json!({ "schema": "shop", "dialog": true }));
    ui.frame();
    ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
    ui.frame();
    assert_eq!(focused_id(&mut ui), "import-file", "the keyboard starts on FILE");
    drop(ui);
    let mut ui = small_new_table_page(db);
    ui.focus("import-file");
    let trail = tab_to(&mut ui, "import-run", 80);
    assert!(trail.contains(&"newtable-name".to_owned()), "TABLE's name on the way: {trail:?}");
    let run = ui.drawn("import-run");
    assert!(run.height() >= 27.0 && run.bottom() <= 420.0, "IMPORT in view: {run:?}");
    ui.key("Enter");
    ui.frame();
    ui.until("the import started", |ui| ui.tag("import-run").is_none_or(|t| t["value"]["state"] != "ready"));
}

/// The new-table page at 640 × 420 with a file read through the armed new-table draft.
fn small_new_table_page(db: &dbee_testkit::TestDb) -> Ui {
    let mut ui = Ui::connected_in(db, egui::vec2(640.0, 420.0));
    ui.open("shop", "orders");
    ui.until("the page", |ui| ui.table()["loading"].is_null());
    ui.execute("test.fakeTransfer", json!({ "preview": "newTable", "ms": 300 }));
    ui.execute("schema.importNewTable", json!({ "schema": "shop", "dialog": true }));
    ui.frame();
    ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the draft", |ui| ui.tag("newtable-columns").is_some() && ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui
}

// ---- ENCODING ---------------------------------------------------------------------------------

/// A file that is not UTF-8 (armed): ENCODING stands first in the read-as row with nothing
/// chosen, the note says which line and asks for the encoding, IMPORT is off with the same ask;
/// its list is the engine's encodings, and a choice reads the file again.
#[test]
fn a_file_not_in_utf8_asks_for_its_encoding_and_reads_again_with_it() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("notUtf8"));
    assert_eq!(ui.value("import-encoding"), json!(null), "nothing chosen");
    assert_eq!(ui.value("import-note"), json!("`prices.csv` isn't UTF-8 (line 3): choose its encoding."));
    assert!(!enabled(&mut ui, "import-run"), "IMPORT waits for the encoding");
    assert!(ui.drawn("import-encoding").right() <= ui.drawn("import-delimiter").left(), "ENCODING first");
    ui.click("import-encoding");
    ui.until("ENCODING's list", |ui| ui.tag("import-encoding-windows-1252").is_some());
    for e in dbee_engine::cmd::import::ENCODINGS {
        assert!(ui.tag(&format!("import-encoding-{e}")).is_some(), "{e} listed");
    }
    let seq = ui.document()["import"]["seq"].clone();
    ui.click("import-encoding-windows-1252");
    ui.until("the file read again", |ui| ui.document()["import"]["seq"] != seq && ui.document()["import"]["previewing"].is_null());
}

/// A file read as UTF-8 shows no ENCODING.
#[test]
fn a_utf8_file_shows_no_encoding() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = page_with(db, json!("table"));
    assert!(ui.tag("import-encoding").is_none());
}

/// At 640 × 420 every control Tab reaches on the import page, the part that scrolls included
/// (the read-as row, the FROM dropdowns), is brought into view when it gets the keyboard.
#[test]
fn tab_brings_each_control_of_the_small_page_into_view() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = small_page(db, "table");
    ui.focus("import-file");
    // Tags are clipped to what shows, so a control out of view is shorter than its 24.
    let mut seen: Vec<(String, f64)> = Vec::new();
    while seen.last().is_none_or(|(id, _)| id != "import-same-key-stop") && seen.len() < 40 {
        let id = press(&mut ui, "Tab");
        let shown = ui.tag(&id).map_or(0.0, |t| t["rect"][3].as_f64().unwrap_or(0.0));
        seen.push((id, shown));
    }
    let hidden: Vec<&(String, f64)> = seen.iter().filter(|(_, h)| *h < 24.0).collect();
    assert!(hidden.is_empty(), "out of view when focused: {hidden:?} (of {seen:?})");
}

/// The notices on the screen: the shown ones' tags and rects, and how many wait behind them.
fn notices_on_screen(ui: &mut Ui) -> (Vec<(&'static str, egui::Rect)>, usize) {
    let mut shown: Vec<(&'static str, egui::Rect)> = Vec::new();
    for id in ["notice", "notice-2", "notice-3", "notices-waiting"] {
        if ui.tag(id).is_some() {
            shown.push((id, ui.drawn(id)));
        }
    }
    let waiting = ui
        .tag("notices-waiting")
        .and_then(|t| t["value"].as_str().and_then(|s| s.split(' ').next()).and_then(|n| n.parse::<usize>().ok()))
        .unwrap_or(0);
    let toasts = shown.iter().filter(|(id, _)| *id != "notices-waiting").count();
    (shown, toasts + waiting)
}

/// Five imports that fail (armed), each for a reason of its own and while another tab is in
/// front, leave five notices that stay: three shown and "2 more waiting". Back on the import page, at 1280 × 800 and at
/// 640 × 420, neither IMPORT nor CANCEL is under a notice, and a click on IMPORT starts the import.
#[test]
fn notices_that_stay_never_cover_the_import_pages_buttons() {
    let db = dbee_testkit::require_testdb!();
    for size in [egui::vec2(1280.0, 800.0), egui::vec2(640.0, 420.0)] {
        let at = format!("{size:?}");
        let mut ui = Ui::connected_in(db, size);
        ui.open("shop", "orders");
        ui.until("the page", |ui| ui.table()["loading"].is_null());
        ui.execute("test.fakeTransfer", json!({ "preview": "table" }));
        file_menu(&mut ui, "table.import");
        ui.until("the import page", |ui| ui.tag("import-file").is_some());
        let path = ui.home.home.join("prices.csv");
        std::fs::write(&path, "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n").unwrap();
        ui.focus("import-file");
        ui.ctrl("A");
        ui.text(&path.display().to_string());
        ui.key("Enter");
        ui.until("the draft", |ui| ui.tag("import-grid").is_some() && ui.document()["import"]["previewing"].is_null());
        let page = import_tabs(&mut ui)[0]["id"].clone();
        let d = ui.document();
        let other = d["tabs"].as_array().and_then(|t| t.iter().find(|t| t["id"] != page).map(|t| t["id"].clone())).unwrap_or_default();
        ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 600, "fail": { "code": "server", "afterMs": 400 } }));
        ui.click("import-same-key-skip");
        ui.frame();
        // Each a failure of its own: the same outcome posted again takes the place of the one
        // before.
        for (n, code) in (1..=5).zip(["server", "connectionLost", "badValue", "sameKey", "badFile"]) {
            ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 600, "fail": { "code": code, "afterMs": 400 } }));
            ui.execute("tab.activate", json!({ "tab": page }));
            ui.until("the page's IMPORT on", |ui| enabled(ui, "import-run"));
            // By the keyboard: what a click lands on is what the end of this test looks at.
            ui.focus("import-run");
            ui.key("Enter");
            ui.frame();
            ui.execute("tab.activate", json!({ "tab": other }));
            ui.until(&format!("{at}: notice {n}"), |ui| notices_on_screen(ui).1 == n);
        }
        ui.execute("tab.activate", json!({ "tab": page }));
        ui.until("the page's IMPORT on", |ui| enabled(ui, "import-run"));
        ui.frame();
        let (shown, all) = notices_on_screen(&mut ui);
        assert_eq!(all, 5, "{at}: the five failures' notices stay: {shown:?}");
        for button in ["import-run", "import-cancel"] {
            let b = ui.drawn(button);
            for (id, r) in &shown {
                assert!(!r.intersects(b), "{at}: {id} {r:?} over {button} {b:?}");
            }
        }
        ui.execute("test.fakeTransfer", json!({ "preview": "table", "ms": 2000, "stepMs": 2000 }));
        ui.click("import-run");
        ui.until(&format!("{at}: the import started by a click"), |ui| ui.value("import-run")["state"] == json!("running"));
    }
}
