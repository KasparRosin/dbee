//! The import page: the tab File ▸ Import into Table… and the tree's Import… open, read from
//! files the tests write into the window's home, into tables of their own in pg14's `scratch`
//! (each dropped at the end, also when an assertion fails). A run is held where a test looks at
//! it by a lock a session of the test's own takes on the table, or by a gate on its COMMIT.

mod common;

use common::Ui;
use serde_json::json;

type Json = serde_json::Value;

/// The size most tests draw the window at.
const SIZE: egui::Vec2 = egui::vec2(1400.0, 900.0);
/// The smallest window the page is laid out for.
const SMALL: egui::Vec2 = egui::vec2(640.0, 420.0);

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

// ---- Tables, files and held runs ----------------------------------------------------------------

/// `currency` with a default: a file without it can be imported.
const DEFAULTED: &str = "char(3) NOT NULL DEFAULT 'EUR'";
/// `currency` NOT NULL without a default: a file without it can't be imported.
const NEEDS_VALUE: &str = "char(3) NOT NULL";

/// `scratch.<unique>` on pg14 for a price list: `id` the key, `product` text, `price` a
/// two-place decimal, `valid_from` a date, `currency` of the type `currency` says; holding the one
/// row `2, Old, 1.00, 2020-01-01, EUR`.
fn prices_table(db: &dbee_testkit::TestDb, currency: &str) -> common::Scratch {
    common::Scratch::new(db, "imp_page", |t| {
        format!(
            "CREATE TABLE scratch.{t} (id integer PRIMARY KEY, product text, price numeric(10,2), valid_from date, currency {currency});
             INSERT INTO scratch.{t} VALUES (2, 'Old', 1.00, '2020-01-01', 'EUR')"
        )
    })
}

/// The file of the day: `;` between fields, a decimal comma, day-first dates, and `note`, which no
/// column of the price list takes; its row of `id` 2 is one the price list holds already.
const PRICES: &str =
    "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n2;Tea;2,80;15.03.2026;green\n3;Cocoa;3,10;02.04.2026;dark\n";

/// [`PRICES`] with a price in row 2 that is not a number.
const PROBLEMS: &str =
    "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n2;Tea;2,8x;15.03.2026;green\n3;Cocoa;3,10;02.04.2026;dark\n";

/// FILE set to `path` and Enter: frames until the draft of that file has been read.
fn read_file(ui: &mut Ui, path: &std::path::Path) {
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the draft", |ui| ui.document()["import"]["draft"]["path"] == json!(path) && ui.document()["import"]["previewing"].is_null());
    ui.frame();
}

/// `text` written to `prices.csv` in the window's home, named in FILE and read.
fn read_text(ui: &mut Ui, text: impl AsRef<[u8]>) {
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, text).unwrap();
    read_file(ui, &path);
}

/// FILE set to `other.csv` of the window's home, an empty file, which the engine refuses to
/// read, and Enter: frames until the read has ended with the reason under FILE.
fn read_refused(ui: &mut Ui) {
    let other = ui.home.home.join("other.csv");
    std::fs::write(&other, "").unwrap();
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&other.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the refused read", |ui| ui.document()["import"]["previewing"].is_null() && ui.tag("import-file-error").is_some());
    ui.frame();
    ui.frame();
}

/// A window of `size` on pg14 with the import page into `scratch.<table>` open, no file read
/// yet: opened by File ▸ Import into Table… from the table's own tab (`from_tab`), else by
/// `table.import` with no tab of the table open.
fn import_page(db: &dbee_testkit::TestDb, table: &str, size: egui::Vec2, from_tab: bool) -> Ui {
    let mut ui = Ui::connected_in(db, size);
    if from_tab {
        ui.open("scratch", table);
        ui.until("the table", |ui| ui.table()["loading"].is_null());
        file_menu(&mut ui, "table.import");
    } else {
        ui.execute("table.import", json!({ "schema": "scratch", "table": table, "dialog": true }));
        ui.frame();
    }
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    ui
}

/// The import page into `scratch.<table>` in a window of `size`, `text` read from `prices.csv`.
fn page_on(db: &dbee_testkit::TestDb, table: &str, text: impl AsRef<[u8]>, size: egui::Vec2) -> Ui {
    let mut ui = import_page(db, table, size, false);
    read_text(&mut ui, text);
    ui
}

/// The import page into `scratch.<table>`, [`PRICES`] read.
fn page(db: &dbee_testkit::TestDb, table: &str) -> Ui {
    page_on(db, table, PRICES, SIZE)
}

/// A session of the test's own holding `lock` on `scratch.<table>` until dropped: `EXCLUSIVE` makes
/// an import wait (its look for the rows whose key the table holds is a `SELECT … FOR UPDATE`, which
/// `SHARE` lets through), `ACCESS EXCLUSIVE` a preview's read of the table's columns too.
fn locked(db: &dbee_testkit::TestDb, table: &str, lock: &str) -> dbee_testkit::Held {
    dbee_testkit::hold(common::pg14_server(db), &format!("LOCK TABLE scratch.{table} IN {lock} MODE")).unwrap()
}

/// IMPORT clicked with `scratch.<table>` locked: the import runs, waiting on the lock until the
/// returned session is dropped.
fn running_on_lock(db: &dbee_testkit::TestDb, ui: &mut Ui, table: &str) -> dbee_testkit::Held {
    let held = locked(db, table, "EXCLUSIVE");
    ui.click("import-run");
    ui.until("running", |ui| ui.value("import-run")["state"] == json!("running"));
    held
}

/// The id of an open tab that is not `page`.
fn other_tab(ui: &mut Ui, page: &Json) -> Json {
    let d = ui.document();
    d["tabs"].as_array().and_then(|t| t.iter().find(|t| t["id"] != *page).map(|t| t["id"].clone())).unwrap_or_default()
}

// ---- Import into a table ------------------------------------------------------------------------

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
/// rows as stored; no ENCODING for a UTF-8 file; the same-key choice has no answer, and IMPORT
/// waits for one.
#[test]
fn the_page_shows_the_draft_and_waits_for_the_same_key_answer() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page(db, &made.0);
    assert_eq!(ui.value("import-facts"), json!("3 rows  5 columns"));
    let (product, currency) = (from(&mut ui, "product"), from(&mut ui, "currency"));
    assert_eq!(ui.value(&product), json!({ "table": "product", "from": "product", "index": 1, "generated": false, "needsValue": false }));
    assert_eq!(ui.value(&currency), json!({ "table": "currency", "from": null, "index": null, "generated": false, "needsValue": false }));
    assert_eq!(ui.value("import-note"), json!("Not imported: `note`."));
    assert!(ui.tag("import-match-by-name").is_none(), "matched by name: no MATCH BY NAME");
    assert_eq!(ui.value("import-cell-0-2")["text"], json!("3.50"), "the value as stored");
    assert!(ui.tag("import-encoding").is_none(), "a UTF-8 file shows no ENCODING");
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
    let made = prices_table(db, DEFAULTED);
    for size in [egui::vec2(1280.0, 800.0), SMALL] {
        let mut ui = page_on(db, &made.0, PRICES, size);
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
    let made = prices_table(db, DEFAULTED);
    for size in [egui::vec2(1280.0, 800.0), SMALL] {
        let mut ui = page_on(db, &made.0, PRICES, size);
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
    let made = prices_table(db, DEFAULTED);
    let mut ui = page(db, &made.0);
    let currency = from(&mut ui, "currency");
    ui.click(&currency);
    ui.frame();
    ui.click(&format!("{currency}-file-0"));
    ui.until("the new draft", |ui| ui.document()["import"]["draft"]["applied"][4]["from"] == json!(0));
    ui.frame();
    let applied = ui.document()["import"]["draft"]["applied"].clone();
    assert_eq!(applied[0], json!({ "table": "id", "from": 0 }), "id keeps its column: {applied}");
    assert_eq!(ui.value(&currency)["index"], json!(0));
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
    let made = prices_table(db, DEFAULTED);
    let mut ui = page(db, &made.0);
    let facts = ui.value("import-facts");
    let rows = ui.value("import-grid")["rows"].clone();
    assert_eq!(ui.value("import-grid")["dimmed"], json!(false), "a read draft is not dimmed");
    // The preview reads the table's columns, which waits while the table is locked.
    let mut held = Some(locked(db, &made.0, "ACCESS EXCLUSIVE"));
    let currency = from(&mut ui, "currency");
    ui.click(&currency);
    ui.frame();
    ui.click(&format!("{currency}-file-0"));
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
            if held.is_none() {
                break;
            }
            continue;
        }
        assert_eq!(grid["rows"], rows, "the old rows stay");
        // Some frames of the held read seen: the lock goes and the read ends.
        if seen.iter().filter(|(d, _)| *d == json!(true)).count() >= 5 {
            held = None;
        }
    }
    assert!(held.is_none(), "the preview was seen reading: {seen:?}");
    assert!(seen.iter().any(|(d, f)| *d == json!(true) && *f == json!("Reading…")), "dimmed and READING while it reads: {seen:?}");
    assert!(seen.iter().all(|(d, f)| (*d == json!(true)) == (*f == json!("Reading…"))), "together: {seen:?}");
    ui.until("the new draft", |ui| ui.document()["import"]["draft"]["applied"][4]["from"] == json!(0));
    ui.frame();
    assert_eq!(ui.value("import-facts"), facts, "the facts back with the draft");
}

/// A NOT NULL column without a default and without a source: its FROM has the error edge, the
/// note line says it in danger, and IMPORT is off with the same words.
#[test]
fn a_column_that_needs_a_value_stops_the_import_in_view() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, NEEDS_VALUE);
    let mut ui = page(db, &made.0);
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

/// A file whose header names a column twice: the table's column of that name takes neither until
/// one is chosen under FROM. Its FROM has the error edge, the note line says it in danger, and
/// IMPORT is off with the same words; once a column is chosen, the words go.
#[test]
fn a_column_the_file_names_twice_is_chosen_under_from() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let text = "id;product;price;valid_from;product\n1;Coffee;3,50;01.03.2026;Tea\n3;Cocoa;3,10;02.04.2026;Milk\n";
    let mut ui = page_on(db, &made.0, text, SIZE);
    let words = "The file has more than one column named `product`: choose its column under FROM.";
    assert_eq!(ui.value("import-note"), json!(words));
    let product = from(&mut ui, "product");
    assert_eq!(ui.value(&product)["twiceInFile"], json!(true));
    ui.click("import-same-key-stop");
    ui.frame();
    assert!(!enabled(&mut ui, "import-run"));
    let run = ui.drawn("import-run").center();
    ui.rest(run);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == words), "IMPORT's hover");
    ui.hover_away();
    // The second `product` chosen: the engine reads the file again with it.
    ui.click(&product);
    ui.frame();
    ui.click(&format!("{product}-file-4"));
    ui.until("the draft with the choice", |ui| ui.document()["import"]["draft"]["twiceInFile"] == json!([]));
    ui.frame();
    assert_ne!(ui.tag("import-note").map(|t| t["value"].clone()), Some(json!(words)), "the words go");
    assert!(enabled(&mut ui, "import-run"), "IMPORT on");
}

/// A value the preview can't store: the band names the row and the column with the engine's
/// words, the cell is marked, IMPORT is off.
#[test]
fn a_value_that_cant_be_stored_shows_the_band_and_the_cell() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page_on(db, &made.0, PROBLEMS, SIZE);
    assert_eq!(ui.value("import-band"), json!({ "heading": "Row 2 can't be stored", "message": "price: \"2,8x\" is not a number" }));
    assert_eq!(ui.value("import-cell-1-2")["failed"], json!(true));
    ui.click("import-same-key-stop");
    ui.frame();
    assert!(!enabled(&mut ui, "import-run"));
}

/// A row the file can't be read past (one field too many) is the row's as read: the band names
/// the row and the file's line, and no cell is marked.
#[test]
fn a_problem_without_a_column_says_its_row_and_line() {
    const RAGGED: &str =
        "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n2;Tea;2,80;15.03.2026;green;extra\n3;Cocoa;3,10;02.04.2026;dark\n";
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page_on(db, &made.0, RAGGED, SIZE);
    assert_eq!(
        ui.value("import-band"),
        json!({ "heading": "Row 2 can't be read", "message": "Line 3 of the file: the row has 6 fields, where the header has 5" })
    );
    assert!(ui.inspect()["automation"].as_array().unwrap().iter().all(|w| w["value"]["failed"] != json!(true)), "no cell marked");
}

/// At 640 × 420 what stops the import (the note line, the band, IMPORT) is drawn inside the
/// window without scrolling.
#[test]
fn what_stops_the_import_is_in_view_in_the_small_window() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let ui = page_on(db, &made.0, PROBLEMS, SMALL);
    for id in ["import-note", "import-band", "import-run"] {
        let r = ui.drawn(id);
        assert!(r.top() >= 0.0 && r.bottom() <= 420.0, "{id} in view: {r:?}");
    }
}

/// At 640 × 420 the grid is given its FROM row, its header and three rows, never only its header:
/// the page scrolls to it, and IMPORT stays in view at the page's foot meanwhile.
#[test]
fn the_small_window_gives_the_grid_three_rows_and_keeps_import_in_view() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page_on(db, &made.0, PRICES, SMALL);
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, SMALL);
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
    let made = prices_table(db, DEFAULTED);
    let ui = page_on(db, &made.0, PRICES, SMALL);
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

/// A running import (held by a lock on its table): IMPORT says its share and takes no click,
/// CANCEL stops it, the read-as choices are off; while it commits (its COMMIT held at a gate),
/// CANCEL is off with the reason; once committed the page closes.
#[test]
fn a_running_import_shows_its_share_then_commits() {
    let db = dbee_testkit::require_testdb!();
    let t = dbee_testkit::target(common::pg14_server(db));
    assert!(t.can_hold_commit(), "pg14 holds a COMMIT at a gate");
    let made = prices_table(db, DEFAULTED);
    // UPDATE for the row of `id` 2 the table holds: the COMMIT waits at the gate.
    let mut gate = t.commit_gate(&made.0).unwrap();
    let mut ui = page(db, &made.0);
    ui.click("import-same-key-update");
    ui.frame();
    let held = running_on_lock(db, &mut ui, &made.0);
    assert!(!enabled(&mut ui, "import-run"), "IMPORT takes no click while it runs");
    assert!(enabled(&mut ui, "import-cancel"), "CANCEL stops it");
    assert!(!enabled(&mut ui, "import-decimal"), "the read-as choices are off");
    drop(held);
    gate.until_committing().unwrap();
    ui.until("committing", |ui| ui.value("import-run")["state"] == json!("committing"));
    assert!(!enabled(&mut ui, "import-cancel"), "a commit can't be stopped");
    let cancel = ui.drawn("import-cancel").center();
    ui.rest(cancel);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "Nearly done: the import is being committed."), "why, on hover");
    ui.hover_away();
    drop(gate);
    ui.until("the import done", |ui| import_tabs(ui).is_empty());
}

/// The page's grid is a preview: a click on a cell selects nothing and opens no editor; a table
/// wider than the page scrolls sideways, the FROM row with it.
#[test]
fn the_preview_grid_takes_no_edit_and_a_wide_table_scrolls() {
    let db = dbee_testkit::require_testdb!();
    let n = 20;
    let columns: Vec<String> = (0..n).map(|i| format!("c{i} text")).collect();
    let made = common::Scratch::new(db, "imp_wide", |t| format!("CREATE TABLE scratch.{t} ({})", columns.join(", ")));
    let header: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
    let row: Vec<String> = (0..n).map(|i| format!("value {i}")).collect();
    let mut ui = page_on(db, &made.0, format!("{}\n{}\n", header.join(","), row.join(",")), SIZE);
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
    let made = common::Scratch::new(db, "imp_ids", |t| format!("CREATE TABLE scratch.{t} (\"a\" text, \"a-default\" text, \"a-0\" text)"));
    let mut ui = page_on(db, &made.0, "a,a-default,a-0\n1,2,3\n", SIZE);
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

/// An import that ends: the page closes, the table's tab it was opened from comes forward, and
/// the notice says what was imported and what the same-key answer did.
#[test]
fn a_done_import_closes_the_page_and_says_what_it_did() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = import_page(db, &made.0, SIZE, true);
    read_text(&mut ui, PRICES);
    ui.click("import-same-key-skip");
    ui.frame();
    ui.click("import-run");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!(format!("Imported 2 rows into {}: 2 added, 1 skipped, already there.", made.0)));
    ui.frame();
    assert!(import_tabs(&mut ui).is_empty(), "the page closed");
    let d = ui.document();
    let active = d["tabs"].as_array().and_then(|t| t.iter().find(|t| t["id"] == d["active"]).cloned());
    let title = active.map(|t| t["title"].clone()).unwrap_or_default();
    assert!(title.as_str().is_some_and(|t| t.ends_with(made.0.as_str())), "the table's tab came forward: {title}");
}

/// A login role of a test's own on a server and a table it was granted: when the test ends, also
/// when an assertion fails, the role's sessions are ended, then the table, what the role was
/// granted and the role are dropped.
struct Login<'a> {
    server: &'a dbee_testkit::Server,
    login: String,
    table: String,
}

impl Drop for Login<'_> {
    fn drop(&mut self) {
        let (login, table) = (&self.login, &self.table);
        let end = format!("SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE usename = '{login}'");
        for sql in [end, format!("DROP TABLE IF EXISTS scratch.{table}"), format!("DROP OWNED BY {login}"), format!("DROP ROLE IF EXISTS {login}")] {
            let _ = dbee_testkit::psql(self.server, &sql);
        }
    }
}

/// An import that ends with the engine's warning (a login that may not move the sequence of the
/// table's `id`): the notice lists the warning and stays until closed, well past a notice's few
/// seconds.
#[test]
fn a_done_imports_warnings_are_shown_and_stay() {
    let db = dbee_testkit::require_testdb!();
    let server = common::pg14_server(db);
    let (table, login) = (dbee_testkit::unique("imp_seq"), dbee_testkit::unique("imp_login"));
    let _gone = Login { server, login: login.clone(), table: table.clone() };
    dbee_testkit::psql(
        server,
        &format!(
            "CREATE TABLE scratch.{table} (id serial PRIMARY KEY, product text, price numeric(10,2), valid_from date);
             CREATE ROLE {login} LOGIN PASSWORD '{}';
             GRANT USAGE ON SCHEMA scratch TO {login};
             GRANT SELECT, INSERT, UPDATE ON scratch.{table} TO {login}",
            db.password
        ),
    )
    .unwrap();
    let mut config = common::pg14(db);
    config.user = login;
    let mut ui = Ui::connected_with(db, common::Setup { config: Some(config), ..common::Setup::default() });
    ui.execute("table.import", json!({ "schema": "scratch", "table": table, "dialog": true }));
    ui.frame();
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    read_text(&mut ui, PRICES);
    ui.click("import-same-key-skip");
    ui.frame();
    ui.click("import-run");
    // The notice of the import, among the notices on the screen.
    let slot = |ui: &mut Ui| {
        let done = |v: &str| v.starts_with("Imported");
        ["", "-2", "-3"].into_iter().find(|s| ui.tag(&format!("notice{s}")).is_some_and(|n| n["value"].as_str().is_some_and(done)))
    };
    ui.until("the import's notice", |ui| slot(ui).is_some());
    let s = slot(&mut ui).unwrap_or_default();
    let all: Vec<Json> = ["", "-2", "-3"].iter().filter_map(|s| ui.tag(&format!("notice{s}")).map(|n| n["value"].clone())).collect();
    let warned = ui.tag(&format!("notice-warnings{s}")).map(|t| t["value"].clone());
    assert_eq!(warned, Some(json!(["sequenceNotAdvanced"])), "the engine's warning is on the notice: {all:?}");
    ui.frames_while(|_| true, 10.0, |_, _| {});
    assert!(slot(&mut ui).is_some(), "a notice with a warning stays until closed");
}

/// An import that fails (STOP for a key the table holds): the page stays with the band and the
/// engine's words, its controls back, and no toast: the band is where the user acted.
#[test]
fn a_failed_import_stays_on_the_page_with_its_band() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page(db, &made.0);
    ui.click("import-same-key-stop");
    ui.frame();
    ui.click("import-run");
    ui.until("the band", |ui| ui.tag("import-band").is_some());
    ui.frame();
    assert_eq!(import_tabs(&mut ui).len(), 1, "the page stays");
    assert!(enabled(&mut ui, "import-run"), "IMPORT is back");
    assert!(ui.tag("notice").is_none(), "no toast while the page is the active tab");
}

/// An import that fails (STOP for a key the table holds) while another tab is in front: its
/// notice says the engine's words, as the page's band does, not words of its own.
#[test]
fn a_failed_import_behind_another_tab_says_the_engines_words() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = import_page(db, &made.0, SIZE, true);
    read_text(&mut ui, PRICES);
    let page = import_tabs(&mut ui)[0]["id"].clone();
    let other = other_tab(&mut ui, &page);
    ui.click("import-same-key-stop");
    ui.frame();
    let held = running_on_lock(db, &mut ui, &made.0);
    ui.execute("tab.activate", json!({ "tab": other }));
    ui.frame();
    drop(held);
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
    let made = prices_table(db, DEFAULTED);
    let mut ui = page(db, &made.0);
    ui.click("import-same-key-stop");
    ui.frame();
    ui.click("import-run");
    ui.until("the band", |ui| ui.tag("import-band").is_some());
    let currency = from(&mut ui, "currency");
    ui.click(&currency);
    ui.frame();
    ui.click(&format!("{currency}-file-0"));
    ui.until("the new draft", |ui| ui.document()["import"]["draft"]["applied"][4]["from"] == json!(0));
    ui.frame();
    assert!(ui.tag("import-band").is_none(), "the old run's band went with the new preview: {:?}", ui.tag("import-band"));
}

/// The read of another file refused: why is said under FILE, where the file was named, not in a
/// notice, and IMPORT, on for the file read, is off with the same words: the draft is of the
/// first file, not of the one FILE names.
#[test]
fn a_refused_read_of_another_file_says_why_under_file() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page(db, &made.0);
    ui.click("import-same-key-skip");
    ui.frame();
    assert!(enabled(&mut ui, "import-run"), "the read file may be imported");
    read_refused(&mut ui);
    let said = ui.tag("import-file-error").map(|t| t["value"].clone());
    assert!(said.as_ref().and_then(Json::as_str).is_some_and(|s| !s.is_empty()), "the reason under FILE: {said:?}");
    assert!(ui.tag("notice").is_none(), "not a notice: {:?}", ui.tag("notice"));
    assert!(!enabled(&mut ui, "import-run"), "not the first file's rows under the second file's name");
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
    let made = prices_table(db, DEFAULTED);
    let mut ui = page_on(db, &made.0, PRICES, SMALL);
    read_refused(&mut ui);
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

/// A window of `size` on pg14 with the new-table page on `scratch`, `text` written to
/// `<unique>.csv` in the home and read: TABLE is the engine's name for it, the file's name. The
/// table an import there makes is dropped at the end, after the window.
fn new_table_page_in(db: &dbee_testkit::TestDb, text: impl AsRef<[u8]>, size: egui::Vec2) -> (common::Scratch, Ui) {
    let made = common::Scratch(dbee_testkit::unique("imp_new"));
    let mut ui = Ui::connected_in(db, size);
    ui.execute("schema.importNewTable", json!({ "schema": "scratch", "dialog": true }));
    ui.frame();
    ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join(format!("{}.csv", made.0));
    std::fs::write(&path, text).unwrap();
    read_file(&mut ui, &path);
    (made, ui)
}

/// The new-table page with [`PRICES`] read.
fn new_table_page(db: &dbee_testkit::TestDb) -> (common::Scratch, Ui) {
    new_table_page_in(db, PRICES, SIZE)
}

/// The page opens on the engine's suggestion: TABLE the file's name, a COLUMNS row per file
/// column with its name and type, `id` the key; no FROM row and no same-key choice; IMPORT is on.
#[test]
fn a_new_table_opens_on_the_engines_names_and_types() {
    let db = dbee_testkit::require_testdb!();
    let (made, mut ui) = new_table_page(db);
    assert_eq!(ui.value("newtable-name"), json!(made.0));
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
    let (_made, ui) = new_table_page(db);
    assert!(ui.harness.query_by_label("Include product").is_some(), "INCLUDE named");
    drop(ui);
    let table = prices_table(db, DEFAULTED);
    let ui = page(db, &table.0);
    assert!(ui.harness.query_by_label("product from product").is_some(), "FROM named for its table column");
}

/// KEY moves to the column clicked; INCLUDE unticked leaves the column out of the preview; each
/// change reruns the preview with the whole list.
#[test]
fn key_moves_and_include_leaves_a_column_out() {
    let db = dbee_testkit::require_testdb!();
    let (_made, mut ui) = new_table_page(db);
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
    let (_made, mut ui) = new_table_page(db);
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
    let (_made, mut ui) = new_table_page(db);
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

/// A file without an `id` gets dbee's added key column: its row comes first with KEY on and
/// `id  added`; unticking it reads the preview again without it.
#[test]
fn the_added_id_row_comes_first_and_can_be_left_out() {
    const NO_ID: &str = "product;price;valid_from;note\nCoffee;3,50;01.03.2026;house blend\nTea;2,80;15.03.2026;green\nCocoa;3,10;02.04.2026;dark\n";
    let db = dbee_testkit::require_testdb!();
    let (_made, mut ui) = new_table_page_in(db, NO_ID, SIZE);
    assert_eq!(ui.value("newtable-columns"), json!({ "columns": 4, "addId": true }));
    assert_eq!(ui.value("newtable-key-id"), json!(true), "the added column is the key");
    assert!(ui.drawn("newtable-key-id").top() < ui.drawn("newtable-key-0").top(), "it comes first");
    assert!(ui.texts().iter().any(|(_, g)| g.text() == "id  added"), "named as added");
    ui.click("newtable-include-id");
    ui.until("read without it", |ui| ui.document()["import"]["draft"]["newTable"]["addId"] == json!(false));
    ui.frame();
    assert!(ui.tag("newtable-key-id").is_none(), "its row is gone");
}

/// An empty TABLE name: the field's error, the reason beside it, IMPORT off with the same words.
#[test]
fn an_empty_table_name_stops_the_import() {
    let db = dbee_testkit::require_testdb!();
    let (_made, mut ui) = new_table_page(db);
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
    let (_made, mut ui) = new_table_page(db);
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
    let (_made, mut ui) = new_table_page(db);
    ui.focus("newtable-name");
    ui.ctrl("A");
    ui.text("my_prices");
    ui.frame();
    assert_eq!(ui.value("newtable-name"), json!("my_prices"));
    let second = dbee_testkit::unique("imp_other");
    let other = ui.home.home.join(format!("{second}.csv"));
    std::fs::write(&other, "id;product;price;valid_from;note\n2;Tea;2,10;02.03.2026;green\n").unwrap();
    read_file(&mut ui, &other);
    assert_eq!(ui.value("newtable-name"), json!(second), "the engine's name for the new file");
}

/// A done import into a new table closes the page and says what it made.
#[test]
fn a_new_table_import_says_what_it_created() {
    let db = dbee_testkit::require_testdb!();
    let (made, mut ui) = new_table_page(db);
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    for _ in 0..4 {
        ui.frame();
    }
    let said = format!("Created scratch.{} with 3 rows.", made.0);
    assert!(ui.texts().iter().any(|(_, g)| g.text() == said), "the notice: {said}");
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
    let (_made, ui) = new_table_page(db);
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
    let made = prices_table(db, DEFAULTED);
    let mut ui = import_page(db, &made.0, SIZE, true);
    ui.frame();
    assert_eq!(focused_id(&mut ui), "import-file", "the keyboard starts on FILE");
    let path = ui.home.home.join("prices.csv");
    std::fs::write(&path, PRICES).unwrap();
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
    // The import waits on the lock, so it is seen running.
    let held = locked(db, &made.0, "EXCLUSIVE");
    ui.key("Enter");
    ui.frame();
    ui.until("the import started", |ui| ui.tag("import-run").is_none_or(|t| t["value"]["state"] != "ready"));
    drop(held);
}

/// The new-table page opens with the keyboard on FILE, and IMPORT is reached by Tab past every
/// COLUMNS row and run with Enter, also at 640 × 420.
#[test]
fn the_new_table_page_reaches_import_by_tab() {
    let db = dbee_testkit::require_testdb!();
    let mut ui = Ui::connected(db);
    ui.execute("schema.importNewTable", json!({ "schema": "scratch", "dialog": true }));
    ui.frame();
    ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
    ui.frame();
    assert_eq!(focused_id(&mut ui), "import-file", "the keyboard starts on FILE");
    drop(ui);
    let (_made, mut ui) = new_table_page_in(db, PRICES, SMALL);
    ui.focus("import-file");
    let trail = tab_to(&mut ui, "import-run", 80);
    assert!(trail.contains(&"newtable-name".to_owned()), "TABLE's name on the way: {trail:?}");
    let run = ui.drawn("import-run");
    assert!(run.height() >= 27.0 && run.bottom() <= 420.0, "IMPORT in view: {run:?}");
    ui.key("Enter");
    ui.frame();
    ui.until("the import started", |ui| ui.tag("import-run").is_none_or(|t| t["value"]["state"] != "ready"));
    ui.until("the import done", |ui| import_tabs(ui).is_empty());
}

// ---- ENCODING ---------------------------------------------------------------------------------

/// A file that is not UTF-8 (`ü` in Windows-1252 on line 3): ENCODING stands first in the
/// read-as row with nothing chosen, the note says which line and asks for the encoding, IMPORT is
/// off with the same ask; its list is the engine's encodings, and a choice reads the file again.
#[test]
fn a_file_not_in_utf8_asks_for_its_encoding_and_reads_again_with_it() {
    const NOT_UTF8: &[u8] =
        b"id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;house blend\n2;Tea;2,80;15.03.2026;gr\xFCn\n3;Cocoa;3,10;02.04.2026;dark\n";
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page_on(db, &made.0, NOT_UTF8, SIZE);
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

/// At 640 × 420 every control Tab reaches on the import page, the part that scrolls included
/// (the read-as row, the FROM dropdowns), is brought into view when it gets the keyboard.
#[test]
fn tab_brings_each_control_of_the_small_page_into_view() {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    let mut ui = page_on(db, &made.0, PRICES, SMALL);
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

/// Five imports that fail (STOP, each for another row whose key the table holds) while another
/// tab is in front leave five notices that stay: three shown and "2 more waiting". Back on the
/// import page, at 1280 × 800 and at 640 × 420, neither IMPORT nor CANCEL is under a notice, and a
/// click on IMPORT starts the import.
#[test]
fn notices_that_stay_never_cover_the_import_pages_buttons() {
    const FIVE: &str = "id;product\n1;Coffee\n2;Tea\n3;Cocoa\n4;Milk\n5;Juice\n";
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(db, DEFAULTED);
    for size in [egui::vec2(1280.0, 800.0), SMALL] {
        let at = format!("{size:?}");
        let mut ui = import_page(db, &made.0, size, true);
        read_text(&mut ui, FIVE);
        let page = import_tabs(&mut ui)[0]["id"].clone();
        let other = other_tab(&mut ui, &page);
        ui.click("import-same-key-stop");
        ui.frame();
        // Each a failure of its own: the same outcome posted again takes the place of the one
        // before. The table holds only the row of `id` n, so STOP fails on the file's row n.
        for n in 1..=5 {
            let rows = format!("DELETE FROM scratch.{0}; INSERT INTO scratch.{0} (id, product) VALUES ({n}, 'Old')", made.0);
            dbee_testkit::psql(common::pg14_server(db), &rows).unwrap();
            ui.execute("tab.activate", json!({ "tab": page }));
            ui.until("the page's IMPORT on", |ui| enabled(ui, "import-run"));
            let held = locked(db, &made.0, "EXCLUSIVE");
            // By the keyboard: what a click lands on is what the end of this test looks at.
            ui.focus("import-run");
            ui.key("Enter");
            ui.frame();
            ui.until("running", |ui| ui.value("import-run")["state"] == json!("running"));
            ui.execute("tab.activate", json!({ "tab": other }));
            ui.frame();
            drop(held);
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
        let held = running_on_lock(db, &mut ui, &made.0);
        drop(held);
    }
}
