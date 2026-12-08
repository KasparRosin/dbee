//! The import page on the real commands, unarmed: a file imported into a table and a file made
//! a new table, on a server of each family (PostgreSQL, MySQL, SQLite), each table made by the
//! test in `scratch` (SQLite: `main` of a copy of its own) and dropped at its end, also when an
//! assertion fails.

mod common;

use common::{Setup, Ui, config_of, connected_to_target};
use dbee_testkit::{DropAtEnd, Kind, TestTarget};
use dbee_ui_egui::DbeeApp;
use serde_json::json;

type Json = serde_json::Value;

const SIZE: egui::Vec2 = egui::vec2(1400.0, 900.0);

fn enabled(ui: &mut Ui, id: &str) -> bool {
    ui.tag(id).is_some_and(|t| t.get("enabled") != Some(&json!(false)))
}

/// The id of the FROM dropdown that feeds table column `table`.
fn from(ui: &mut Ui, table: &str) -> String {
    let all = ui.inspect()["automation"].as_array().cloned().unwrap_or_default();
    let found = all.iter().find(|w| w["id"].as_str().is_some_and(|id| id.starts_with("import-from-")) && w["value"]["table"] == table);
    found.and_then(|w| w["id"].as_str().map(str::to_owned)).unwrap_or_else(|| panic!("a FROM dropdown for `{table}`"))
}

fn import_tabs(ui: &mut Ui) -> Vec<Json> {
    let d = ui.document();
    d["tabs"].as_array().map(|t| t.iter().filter(|t| t["kind"] == "import").cloned().collect()).unwrap_or_default()
}

/// The pg14, mysql80 and SQLite targets.
fn families(db: &'static dbee_testkit::TestDb) -> Vec<TestTarget> {
    let mut all = vec![dbee_testkit::target(db.server("pg14").unwrap()), dbee_testkit::target(db.server("mysql80").unwrap())];
    all.extend(dbee_testkit::targets_of(&[Kind::Sqlite]));
    all
}

/// A table made on `t` by `create` (given its qualified name), dropped at the end on a server
/// (a SQLite copy goes with its target).
struct Made<'a> {
    schema: &'static str,
    name: String,
    _drop: Option<DropAtEnd<'a>>,
}

impl Made<'_> {
    fn qualified(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}

/// A name in `t`'s scratch place, to be made by the test or by dbee, dropped at the end.
fn scratch_name<'a>(t: &'a TestTarget, prefix: &str) -> Made<'a> {
    let schema = t.schema("scratch");
    let name = dbee_testkit::unique(prefix);
    let drop = t.server().map(|s| DropAtEnd::table(s, &format!("{schema}.{name}")));
    Made { schema, name, _drop: drop }
}

/// `scratch.<unique>` on `t`: `id` the key, `product` NOT NULL, `price` a two-place decimal,
/// `valid_from` a date, `note` text; holding the one row `2, Old, 1.00, 2020-01-01, old`.
fn prices_table(t: &TestTarget) -> Made<'_> {
    let made = scratch_name(t, "imp_prices");
    let q = made.qualified();
    let create = match t.kind() {
        Kind::Postgres => {
            format!("CREATE TABLE {q} (id integer PRIMARY KEY, product text NOT NULL, price numeric(10,2), valid_from date, note text)")
        }
        Kind::Sqlite => format!("CREATE TABLE {q} (id INTEGER PRIMARY KEY, product TEXT NOT NULL, price NUMERIC, valid_from DATE, note TEXT)"),
        _ => format!("CREATE TABLE {q} (id INT PRIMARY KEY, product VARCHAR(40) NOT NULL, price DECIMAL(10,2), valid_from DATE, note VARCHAR(40))"),
    };
    t.sql(&format!("{create}; INSERT INTO {q} VALUES (2, 'Old', 1.00, '2020-01-01', 'old')")).unwrap();
    made
}

/// A window on `t` (MySQL on its `scratch` database).
fn window_on(db: &dbee_testkit::TestDb, t: &TestTarget) -> Ui {
    let database = matches!(t.kind(), Kind::MySql | Kind::MariaDb).then_some("scratch");
    connected_to_target(db, t, database, SIZE)
}

/// FILE set to `path` and read.
fn read_file(ui: &mut Ui, path: &std::path::Path) {
    ui.focus("import-file");
    ui.ctrl("A");
    ui.text(&path.display().to_string());
    ui.key("Enter");
    ui.frame();
    ui.until("the draft", |ui| ui.document()["import"]["draft"]["path"] == json!(path) && ui.document()["import"]["previewing"].is_null());
    ui.frame();
}

/// The import page into `made`, its file `text` written to `<name>.csv` and read.
fn page_into(db: &dbee_testkit::TestDb, t: &TestTarget, made: &Made<'_>, text: impl AsRef<[u8]>) -> Ui {
    let mut ui = window_on(db, t);
    ui.execute("table.import", json!({ "schema": made.schema, "table": made.name, "dialog": true }));
    ui.frame();
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join(format!("{}.csv", made.name));
    std::fs::write(&path, text).unwrap();
    read_file(&mut ui, &path);
    ui
}

/// The file of the day: the header in another order than the table's, a decimal comma, day-first
/// dates, `label` for the table's `note`, and the row of `id` 2 that the table holds already.
const PRICES: &str = "valid_from;price;id;label;product\n01.03.2026;3,50;1;house blend;Coffee\n15.03.2026;2,80;2;green;Tea\n";

/// The rows of `made` on `t`, `id` order: `id|product|price|valid_from|note` a line.
fn rows_of(t: &TestTarget, made: &Made<'_>) -> String {
    t.sql(&format!("SELECT id, product, price, valid_from, note FROM {} ORDER BY id", made.qualified())).unwrap()
}

/// A two-place decimal as `t` stores it: SQLite's NUMERIC drops the trailing zero.
fn decimal(t: &TestTarget, two_places: &str) -> String {
    if t.is_file() { two_places.trim_end_matches('0').to_owned() } else { two_places.to_owned() }
}

/// The real import through the page on one family: the engine's guesses read from the file, a
/// column matched by hand, the values as the database will store them, UPDATE for the same key,
/// the notice with the engine's counts, and the table's rows as the file says.
fn the_file_imports_into_the_table(t: &TestTarget) {
    let db = dbee_testkit::require_testdb!();
    let made = prices_table(t);
    let mut ui = page_into(db, t, &made, PRICES);
    let at = t.name();
    // The engine's guesses.
    assert_eq!(ui.value("import-delimiter"), json!(";"), "{at}");
    assert_eq!(ui.value("import-decimal"), json!("comma"), "{at}");
    assert_eq!(ui.value("import-dates"), json!("dmy"), "{at}");
    assert_eq!(ui.value("import-facts"), json!("2 rows  5 columns"), "{at}");
    let note = from(&mut ui, "note");
    assert_eq!(ui.value(&note)["index"], json!(null), "{at}: `note` has no column of its name in the file");
    assert_eq!(ui.value("import-note"), json!("Not imported: `label`."), "{at}");
    // `note` from `label`, by hand.
    ui.click(&note);
    ui.frame();
    ui.click(&format!("{note}-file-3"));
    ui.until("the draft with `label`", |ui| {
        ui.document()["import"]["draft"]["applied"][4]["from"] == json!(3) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    assert_eq!(ui.value(&note)["from"], json!("label"), "{at}");
    assert!(ui.tag("import-note").is_none(), "{at}: every file column taken: {:?}", ui.tag("import-note"));
    // The first row as the database will store it, in the table's order.
    let row: Vec<Json> = (0..5).map(|c| ui.value(&format!("import-cell-0-{c}"))["text"].clone()).collect();
    assert_eq!(row, [json!("1"), json!("Coffee"), json!(decimal(t, "3.50")), json!("2026-03-01"), json!("house blend")], "{at}");
    // UPDATE for the row whose id is there already.
    assert!(!enabled(&mut ui, "import-run"), "{at}: IMPORT waits for the same-key answer");
    ui.click("import-same-key-update");
    ui.frame();
    ui.click("import-run");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!(format!("Imported 2 rows into {}: 1 added, 1 updated.", made.name)), "{at}");
    ui.frame();
    assert!(import_tabs(&mut ui).is_empty(), "{at}: the page closed");
    let want = format!("1|Coffee|{}|2026-03-01|house blend\n2|Tea|{}|2026-03-15|green\n", decimal(t, "3.50"), decimal(t, "2.80"));
    assert_eq!(rows_of(t, &made), want, "{at}: the table holds the file's rows");
}

#[test]
fn a_file_imports_into_a_postgres_table_through_the_page() {
    let db = dbee_testkit::require_testdb!();
    the_file_imports_into_the_table(&families(db).remove(0));
}

#[test]
fn a_file_imports_into_a_mysql_table_through_the_page() {
    let db = dbee_testkit::require_testdb!();
    the_file_imports_into_the_table(&families(db).remove(1));
}

#[test]
fn a_file_imports_into_a_sqlite_table_through_the_page() {
    let db = dbee_testkit::require_testdb!();
    the_file_imports_into_the_table(&families(db).remove(2));
}

/// The ids of the open tabs of `made`'s table.
fn table_tabs(ui: &mut Ui, made: &Made<'_>) -> Vec<u64> {
    let d = ui.document();
    let of_made = |t: &&Json| t["kind"] == "table" && t["title"].as_str().is_some_and(|s| s.ends_with(made.name.as_str()));
    d["tabs"].as_array().map(|t| t.iter().filter(of_made).filter_map(|t| t["id"].as_u64()).collect()).unwrap_or_default()
}

/// A finished import goes back to the table's tab it was started from, which shows the rows the
/// import wrote: still one tab of the table. One that ends while another tab is in front closes
/// its page and leaves that tab in front, opening none.
#[test]
fn a_finished_import_goes_back_to_the_tab_it_was_started_from() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let mut ui = window_on(db, &t);
    ui.open(made.schema, &made.name);
    ui.until("the table's row", |ui| ui.table()["rows"] == 1);
    let tab = ui.document()["active"].clone();
    let start = |ui: &mut Ui| {
        ui.execute("table.import", json!({ "schema": made.schema, "table": made.name, "dialog": true }));
        ui.frame();
        ui.until("the import page", |ui| ui.tag("import-file").is_some());
        let path = ui.home.home.join(format!("{}.csv", made.name));
        std::fs::write(&path, PRICES).unwrap();
        read_file(ui, &path);
        ui.click("import-same-key-update");
        ui.frame();
        ui.click("import-run");
    };
    start(&mut ui);
    ui.until("back on the table's tab, its rows the import's", |ui| ui.document()["active"] == tab && ui.table()["rows"] == 2);
    assert!(import_tabs(&mut ui).is_empty(), "the page closed");
    assert_eq!(table_tabs(&mut ui, &made).len(), 1, "one tab of the table");
    // Ended while a query tab is in front.
    let held = dbee_testkit::hold(t.server().unwrap(), &format!("LOCK TABLE {} IN SHARE MODE", made.qualified())).unwrap();
    start(&mut ui);
    ui.until("running", |ui| ui.value("import-run")["state"] == json!("running"));
    ui.ctrl("T");
    ui.frame();
    let query = ui.document()["active"].clone();
    assert_ne!(query, tab, "a query tab in front");
    drop(held);
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    for _ in 0..3 {
        ui.frame();
    }
    assert_eq!(ui.document()["active"], query, "the query tab stays in front");
    assert_eq!(table_tabs(&mut ui, &made).len(), 1, "no second tab of the table");
}

/// A value the table can't store, in the third row: the band names the row and the column, the
/// cell is marked, IMPORT is off.
#[test]
fn a_value_that_does_not_fit_names_its_row_and_column() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let text = format!("{PRICES}20.03.2026;2,8x;3;dark;Cocoa\n");
    let mut ui = page_into(db, &t, &made, &text);
    let band = ui.value("import-band");
    assert_eq!(band["heading"], json!("Row 3 can't be stored"), "{band}");
    assert!(band["message"].as_str().is_some_and(|m| m.starts_with("price: ")), "the column named: {band}");
    assert_eq!(ui.value("import-cell-2-2")["failed"], json!(true), "the cell marked");
    ui.click("import-same-key-update");
    ui.frame();
    assert!(!enabled(&mut ui, "import-run"), "IMPORT off");
}

/// STOP for a key the table holds: nothing is written, the page stays with the band that names
/// the row, and the table is as it was.
#[test]
fn the_same_key_with_stop_writes_nothing_and_names_the_row() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let before = rows_of(&t, &made);
    let mut ui = page_into(db, &t, &made, PRICES);
    let note = from(&mut ui, "note");
    ui.click(&note);
    ui.frame();
    ui.click(&format!("{note}-file-3"));
    ui.until("the draft with `label`", |ui| {
        ui.document()["import"]["draft"]["applied"][4]["from"] == json!(3) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    ui.click("import-same-key-stop");
    ui.frame();
    ui.click("import-run");
    ui.until("the band", |ui| ui.tag("import-band").is_some_and(|t| t["value"]["heading"] == json!("Nothing was imported")));
    let message = ui.value("import-band")["message"].clone();
    assert!(message.as_str().is_some_and(|m| m.starts_with("Row 2")), "the row named: {message}");
    assert!(message.as_str().is_some_and(|m| !m.to_lowercase().contains("nothing was imported")), "said once, by the heading: {message}");
    assert_eq!(import_tabs(&mut ui).len(), 1, "the page stays");
    assert_eq!(rows_of(&t, &made), before, "the table as it was");
}

/// Acts on the text around it: a control character (C0, C1), a line or paragraph separator, a
/// bidirectional embedding, override or isolate.
fn acts(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// No text the last frame drew acts on the text around it, and none holds `run` (a name cut in a
/// sentence keeps less of it).
fn nothing_acts(ui: &Ui, run: &str, at: &str) {
    for (r, g) in ui.texts() {
        assert!(!g.text().chars().any(acts), "{at}: drawn as escapes, not acted on: {:?} at {r:?}", g.text());
        assert!(!g.text().contains(run), "{at}: the long name cut: {} letters at {r:?}", g.text().chars().count());
    }
}

/// A table named with a newline, a tab and U+202E, a column of it named with a newline and a tab,
/// and a file whose columns are that one, one named with U+202E and one 5,000 letters long: the
/// page's column list and note, its band (a value the column can't store) and the notice draw
/// every name on its line with those shown as escapes, and the long name cut.
#[test]
fn names_with_controls_or_5000_letters_are_drawn_as_escapes_on_their_line() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let schema = t.schema("scratch");
    let name = format!("{}\n\t\u{202E}z", dbee_testkit::unique("imp_ctl"));
    let made = Made { schema, name: name.clone(), _drop: t.server().map(|s| DropAtEnd::table(s, &format!("{schema}.\"{name}\""))) };
    t.sql(&format!("CREATE TABLE {schema}.\"{name}\" (id integer PRIMARY KEY, \"n\n\tm\" integer)")).unwrap();
    let long = "w".repeat(5000);
    let header = format!("id;\"n\n\tm\";\"e\u{202E}f\";{long}\n");
    let mut ui = window_on(db, &t);
    ui.execute("table.import", json!({ "schema": made.schema, "table": made.name, "dialog": true }));
    ui.frame();
    ui.until("the import page", |ui| ui.tag("import-file").is_some());
    let bad = ui.home.home.join("ctl-bad.csv");
    std::fs::write(&bad, format!("{header}1;x;1;2\n")).unwrap();
    read_file(&mut ui, &bad);
    ui.until("the band", |ui| ui.tag("import-band").is_some());
    ui.frame();
    nothing_acts(&ui, &long[..200], "the page with its band");
    let drawn: Vec<String> = ui.texts().into_iter().map(|(_, g)| g.text().to_owned()).collect();
    assert!(drawn.iter().any(|s| s.contains("n\\n\\tm")), "the column's name with its escapes: {drawn:?}");
    assert!(drawn.iter().any(|s| s.contains("e\\u{202E}f")), "the file column's name with its escape: {drawn:?}");
    assert!(drawn.iter().any(|s| s.contains("\\n\\t\\u{202E}z")), "the table's name with its escapes: {drawn:?}");
    let good = ui.home.home.join("ctl-good.csv");
    std::fs::write(&good, format!("{header}1;5;1;2\n")).unwrap();
    read_file(&mut ui, &good);
    ui.click("import-same-key-update");
    ui.frame();
    ui.click("import-run");
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    ui.frame();
    let said = ui.value("notice");
    assert!(
        said.as_str().is_some_and(|s| s.contains("\\n\\t\\u{202E}z") && !s.chars().any(acts)),
        "the notice names the table with its escapes: {said}"
    );
    nothing_acts(&ui, &long[..200], "the notice");
}

/// pg14's `made` locked against writes by a session of the test's, the page on it with UPDATE
/// chosen and IMPORT pressed: the import waits on the lock.
fn waiting_import(db: &dbee_testkit::TestDb, t: &TestTarget, made: &Made<'_>) -> (Ui, dbee_testkit::Held) {
    let mut ui = page_into(db, t, made, PRICES);
    let held = dbee_testkit::hold(t.server().unwrap(), &format!("LOCK TABLE {} IN SHARE MODE", made.qualified())).unwrap();
    ui.click("import-same-key-update");
    ui.frame();
    ui.click("import-run");
    ui.until("running", |ui| ui.value("import-run")["state"] == json!("running"));
    for _ in 0..20 {
        ui.frame();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(ui.value("import-run")["state"], json!("running"), "it waits on the lock");
    (ui, held)
}

/// CANCEL while the import runs: it stops, the page is back with IMPORT, nothing is said as a
/// failure, and the table is as it was.
#[test]
fn cancel_while_it_runs_leaves_the_table_as_it_was() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let before = rows_of(&t, &made);
    let (mut ui, held) = waiting_import(db, &t, &made);
    ui.click("import-cancel");
    ui.until("stopped", |ui| ui.value("import-run")["state"] == json!("ready") && ui.document()["import"]["running"].is_null());
    ui.frame();
    assert_eq!(import_tabs(&mut ui).len(), 1, "the page stays");
    assert!(ui.tag("import-band").is_none(), "a cancel is no failure: {:?}", ui.tag("import-band"));
    drop(held);
    assert_eq!(rows_of(&t, &made), before, "the table as it was");
}

/// The page's tab closed while its import runs: one question that names the import and says
/// closing the tab stops it; CLOSE ANYWAY closes the page, stops the import, asks nothing more,
/// and the table is as it was.
#[test]
fn closing_the_page_while_it_imports_asks_once() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let before = rows_of(&t, &made);
    let (mut ui, held) = waiting_import(db, &t, &made);
    let tab = import_tabs(&mut ui)[0]["id"].clone();
    ui.click(&format!("tab-close-{tab}"));
    ui.frame();
    ui.until("the question", |ui| !ui.inspect()["dialog"].is_null());
    let text = ui.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.contains("import")), "the import named: {text}");
    assert!(text.as_str().is_some_and(|t| t.contains("Closing the tab stops it")), "closing the tab is what was asked: {text}");
    assert_eq!(ui.value("dialog-ok"), json!("Close anyway"), "the button says what it does");
    assert_eq!(import_tabs(&mut ui).len(), 1, "nothing closed before the answer");
    ui.click("dialog-ok");
    ui.until("the page closed", |ui| {
        let d = ui.inspect()["dialog"].clone();
        assert!(d.is_null() || d == "confirm", "no second question: {d}");
        import_tabs(ui).is_empty()
    });
    ui.until("the import ended", |ui| ui.document()["transfers"].as_array().is_none_or(Vec::is_empty));
    for _ in 0..4 {
        ui.frame();
    }
    assert!(ui.inspect()["dialog"].is_null(), "asked once");
    drop(held);
    assert_eq!(rows_of(&t, &made), before, "the table as it was");
}

// ---- Import as a new table ------------------------------------------------------------------

/// The new-table file: `id` unique, a header with a space, a decimal point, year-first dates.
const PRODUCTS: &str = "id,Product Name,price,added\n1,Coffee,3.50,2026-03-01\n2,Tea,2.80,2026-03-15\n";

/// The new-table page in `t`'s scratch place with `text` read from `<made.name>.csv`.
fn new_table_page(db: &dbee_testkit::TestDb, t: &TestTarget, made: &Made<'_>, text: impl AsRef<[u8]>) -> Ui {
    let mut ui = window_on(db, t);
    ui.execute("schema.importNewTable", json!({ "schema": made.schema, "dialog": true }));
    ui.frame();
    ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join(format!("{}.csv", made.name));
    std::fs::write(&path, text).unwrap();
    read_file(&mut ui, &path);
    ui
}

/// `n`'s NAME typed as `name` and sent (Enter), then the preview read again.
fn rename(ui: &mut Ui, n: usize, name: &str) {
    let id = format!("newtable-col-name-{n}");
    ui.focus(&id);
    ui.ctrl("A");
    ui.text(name);
    ui.key("Enter");
    ui.until("the name read", |ui| {
        ui.document()["import"]["draft"]["newTable"]["columns"][n]["name"] == json!(name) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
}

/// The engine's names for `t`: its key's, its decimal's, its date's and its text's type.
fn types(t: &TestTarget) -> [&'static str; 4] {
    match t.kind() {
        Kind::Postgres => ["bigint", "numeric", "date", "text"],
        Kind::Sqlite => ["INTEGER", "NUMERIC", "DATE", "TEXT"],
        _ => ["BIGINT", "DECIMAL(65,30)", "DATE", "TEXT"],
    }
}

/// The real new-table import on one family: the engine's names and types; a column renamed;
/// a type changed; KEY off brings the added id, on again takes it away; a name the engine takes
/// as another's is said on its column with IMPORT off; the import; the table opened; its rows.
fn the_file_makes_a_new_table(t: &TestTarget) {
    let db = dbee_testkit::require_testdb!();
    let made = scratch_name(t, "imp_new");
    let mut ui = new_table_page(db, t, &made, PRODUCTS);
    let at = t.name();
    let [key_type, decimal_type, date_type, text_type] = types(t);
    // The engine's suggestion.
    assert_eq!(ui.value("newtable-name"), json!(made.name), "{at}: the file's name");
    assert_eq!(ui.value("newtable-columns"), json!({ "columns": 4, "addId": false }), "{at}");
    assert_eq!(ui.value("newtable-key-0"), json!(true), "{at}: `id` is the key");
    assert_eq!(ui.value("newtable-col-name-1"), json!("Product Name"), "{at}");
    assert_eq!(ui.value("newtable-col-type-0"), json!(key_type), "{at}");
    assert_eq!(ui.value("newtable-col-type-2"), json!(decimal_type), "{at}");
    assert_eq!(ui.value("newtable-col-type-3"), json!(date_type), "{at}");
    // A column renamed, a type changed.
    rename(&mut ui, 1, "product");
    ui.click("newtable-col-type-2");
    ui.frame();
    ui.click(&format!("newtable-col-type-2-{text_type}"));
    ui.until("the new type read", |ui| {
        ui.document()["import"]["draft"]["newTable"]["columns"][2]["type"] == json!(text_type) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    assert_eq!(ui.value("import-cell-0-2")["text"], json!("3.50"), "{at}: the price as text");
    // KEY off: dbee's added id; on again: gone.
    ui.click("newtable-key-0");
    ui.until("the added id", |ui| {
        ui.document()["import"]["draft"]["newTable"]["addId"] == json!(true) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    assert_eq!(ui.value("newtable-key-id"), json!(true), "{at}: the added column is the key");
    ui.click("newtable-key-0");
    ui.until("the key back", |ui| {
        ui.document()["import"]["draft"]["newTable"]["addId"] == json!(false) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    assert!(ui.tag("newtable-key-id").is_none(), "{at}: no added id");
    // A second `id`: said on its column, IMPORT off with the same words.
    rename(&mut ui, 3, "id");
    let problem = ui.tag("newtable-col-problem-3").map(|p| p["value"].clone());
    assert_eq!(problem.as_ref().map(|p| p["code"].clone()), Some(json!("nameTwice")), "{at}: {problem:?}");
    assert!(!enabled(&mut ui, "import-run"), "{at}: IMPORT off");
    let words = problem.and_then(|p| p["message"].as_str().map(str::to_owned)).unwrap_or_default();
    let run = ui.drawn("import-run").center();
    ui.rest(run);
    assert!(!words.is_empty() && ui.texts().iter().any(|(_, g)| g.text() == words), "{at}: IMPORT's hover says {words:?}");
    ui.hover_away();
    rename(&mut ui, 3, "added");
    assert!(ui.tag("newtable-col-problem-3").is_none(), "{at}: the problem gone");
    // The import: the page closes, the new table opens, the notice says what was made.
    assert!(enabled(&mut ui, "import-run"), "{at}");
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!(format!("Created {} with 2 rows.", made.qualified())), "{at}");
    ui.until("the table open", |ui| {
        let d = ui.document();
        let active = d["tabs"].as_array().and_then(|tabs| tabs.iter().find(|tab| tab["id"] == d["active"]).cloned());
        active.is_some_and(|tab| tab["kind"] == "table" && tab["title"].as_str().is_some_and(|s| s.ends_with(&made.name)))
    });
    let rows = t.sql(&format!("SELECT id, product, price, added FROM {} ORDER BY id", made.qualified())).unwrap();
    assert_eq!(rows, "1|Coffee|3.50|2026-03-01\n2|Tea|2.80|2026-03-15\n", "{at}: the new table holds the file");
}

#[test]
fn a_file_makes_a_new_postgres_table_through_the_page() {
    let db = dbee_testkit::require_testdb!();
    the_file_makes_a_new_table(&families(db).remove(0));
}

#[test]
fn a_file_makes_a_new_mysql_table_through_the_page() {
    let db = dbee_testkit::require_testdb!();
    the_file_makes_a_new_table(&families(db).remove(1));
}

#[test]
fn a_file_makes_a_new_sqlite_table_through_the_page() {
    let db = dbee_testkit::require_testdb!();
    the_file_makes_a_new_table(&families(db).remove(2));
}

/// KEY on a column whose values repeat: the engine's `keyNotUnique` is said on that column and
/// IMPORT is off; nothing is made.
#[test]
fn a_key_whose_values_repeat_is_said_on_its_column() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = scratch_name(&t, "imp_new");
    let mut ui = new_table_page(db, &t, &made, "id,code\n1,A\n2,A\n");
    ui.click("newtable-key-1");
    ui.until("the key on `code`", |ui| {
        ui.document()["import"]["draft"]["newTable"]["columns"][1]["key"] == json!(true) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    let problem = ui.tag("newtable-col-problem-1").map(|p| p["value"].clone());
    assert_eq!(problem.as_ref().map(|p| p["code"].clone()), Some(json!("keyNotUnique")), "{problem:?}");
    assert!(!enabled(&mut ui, "import-run"), "IMPORT off");
    let there = t.sql(&format!("SELECT count(*) FROM pg_tables WHERE schemaname = 'scratch' AND tablename = '{}'", made.name)).unwrap();
    assert_eq!(there.trim(), "0", "nothing made");
}

/// The `n`-th of DELIMITER's choices (Comma, Semicolon, Tab, Bar) picked, and frames until the
/// page's read of it has ended, whatever its answer.
fn choose_delimiter(ui: &mut Ui, n: usize) {
    ui.click("import-delimiter");
    ui.frame();
    ui.click(&format!("import-delimiter-{n}"));
    for _ in 0..3 {
        ui.frame();
    }
    ui.until("the read ended", |ui| ui.document()["import"]["previewing"].is_null());
    ui.frame();
}

/// Unarmed on pg14: a new table from a file of semicolons, read again as commas, then as
/// semicolons: each read shows the columns that delimiter makes, and nothing is refused.
#[test]
fn a_new_tables_delimiter_changed_reads_the_file_again() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = scratch_name(&t, "imp_new");
    let mut ui = new_table_page(db, &t, &made, "a;b;c\n1;2;3\n");
    assert_eq!(ui.value("newtable-columns")["columns"], json!(3), "read as semicolons");
    for (n, delimiter, columns) in [(0, ",", 1), (1, ";", 3)] {
        choose_delimiter(&mut ui, n);
        let band = ui.tag("import-band").map(|b| b["value"].clone());
        assert_eq!(band, None, "`{delimiter}`: nothing refused");
        assert_eq!(ui.value("import-delimiter"), json!(delimiter), "read as `{delimiter}`");
        assert_eq!(ui.value("newtable-columns")["columns"], json!(columns), "`{delimiter}`: {columns} columns");
    }
}

/// Unarmed on pg14 and mysql80: a new table from a Windows-1257 file whose header has a letter
/// outside ASCII (`id,šokk`): read as UTF-8 its header is not read and IMPORT is off; Windows-1257
/// chosen, COLUMNS shows the file's two columns under their names, nothing is said wrong, IMPORT is
/// on, and the table made holds `žž` under `šokk`.
#[test]
fn a_new_tables_encoding_chosen_reads_its_header_again() {
    let db = dbee_testkit::require_testdb!();
    let all = families(db);
    for t in all.iter().take(2) {
        let at = t.name();
        let made = scratch_name(t, "imp_new");
        // `š` is F0 and `ž` FE in Windows-1257; neither byte is UTF-8.
        let mut ui = new_table_page(db, t, &made, b"id,\xF0okk\n1,\xFE\xFE\n");
        assert!(!enabled(&mut ui, "import-run"), "{at}: IMPORT off while the header is read as UTF-8");
        choose_encoding(&mut ui, "windows-1257", "windows1257");
        let columns = ui.value("newtable-columns")["columns"].clone();
        if columns != json!(2) {
            let draft = ui.document()["import"]["draft"].clone();
            let seen = json!({ "newTable": draft["newTable"], "columns": draft["columns"], "used": draft["used"], "rows": draft["rows"] });
            // The same file read by the engine alone, told only the encoding.
            let tab = import_tabs(&mut ui).first().map(|tab| tab["id"].clone()).unwrap_or_default();
            let path = ui.home.home.join(format!("{}.csv", made.name));
            ui.execute("import.preview", json!({ "tab": tab, "path": path, "encoding": "windows-1257" }));
            ui.until("the engine's read", |ui| ui.document()["import"]["previewing"].is_null());
            let alone = ui.document()["import"]["draft"]["newTable"]["columns"].clone();
            panic!("{at}: {columns} columns after Windows-1257 was chosen; the page's draft {seen}; read with only the encoding: {alone}");
        }
        assert_eq!((ui.value("newtable-col-name-0"), ui.value("newtable-col-name-1")), (json!("id"), json!("šokk")), "{at}");
        assert!(ui.tag("import-band").is_none() && ui.tag("import-note").is_none(), "{at}: nothing said wrong");
        assert!(enabled(&mut ui, "import-run"), "{at}: IMPORT on");
        ui.click("import-run");
        ui.until("the page closed", |ui| import_tabs(ui).is_empty());
        ui.until("the notice", |ui| ui.tag("notice").is_some());
        assert_eq!(ui.value("notice"), json!(format!("Created {} with 1 row.", made.qualified())), "{at}");
        drop(ui);
        let rows = t.sql(&format!("SELECT * FROM {}", made.qualified())).unwrap();
        assert_eq!(rows, "1|žž\n", "{at}: the new table holds the file's letters");
    }
}

/// Unarmed on pg14: a new table's file (`id,name`) rewritten on disk after its preview with
/// another header and length (`id,title,price`), then IMPORT: the engine refuses the changed
/// file, the page reads it again and shows its three columns under their names, with nothing
/// said for developers, and IMPORT on; pressed again, the table is made from the new file.
#[test]
fn a_new_tables_file_changed_since_its_preview_is_read_and_matched_again() {
    let db = dbee_testkit::require_testdb!();
    let t = dbee_testkit::target(db.server("pg14").unwrap());
    let made = scratch_name(&t, "imp_changed");
    let mut ui = new_table_page(db, &t, &made, "id,name\n1,a\n");
    assert_eq!(ui.value("newtable-columns")["columns"], json!(2), "the first file's two columns");
    let path = ui.home.home.join(format!("{}.csv", made.name));
    std::fs::write(&path, "id,title,price\n1,Lamp,9.5\n2,Desk,120\n").unwrap();
    assert!(enabled(&mut ui, "import-run"), "IMPORT on for the file as previewed");
    ui.click("import-run");
    ui.until("the changed file read again", |ui| {
        ui.document()["import"]["previewing"].is_null() && ui.tag("newtable-columns").is_some_and(|c| c["value"]["columns"] == json!(3))
    });
    ui.frame();
    let names: Vec<Json> = (0..3).map(|n| ui.value(&format!("newtable-col-name-{n}"))).collect();
    assert_eq!(names, [json!("id"), json!("title"), json!("price")], "the new header's names");
    assert!(ui.tag("notice").is_none(), "no notice: {:?}", ui.tag("notice"));
    let band = ui.tag("import-band").map(|b| b["value"].to_string()).unwrap_or_default();
    assert!(!band.contains("newColumns") && !band.contains("addId"), "nothing said for developers: {band}");
    assert!(enabled(&mut ui, "import-run"), "IMPORT on for the file read again");
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    ui.until("the notice", |ui| ui.tag("notice").is_some());
    assert_eq!(ui.value("notice"), json!(format!("Created {} with 2 rows.", made.qualified())));
    drop(ui);
    let titles = t.sql(&format!("SELECT title FROM {} ORDER BY id", made.qualified())).unwrap();
    assert_eq!(titles, "Lamp\nDesk\n", "the new file's rows");
}

/// Unarmed on pg14: a new table's file rewritten on disk with other column names and read again
/// (Enter in FILE): each NAME is the engine's for the new header, not the old one's.
#[test]
fn a_file_read_again_with_other_names_takes_the_new_names() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = scratch_name(&t, "imp_new");
    let mut ui = new_table_page(db, &t, &made, "a,b\n1,2\n");
    assert_eq!((ui.value("newtable-col-name-0"), ui.value("newtable-col-name-1")), (json!("a"), json!("b")));
    let path = ui.home.home.join(format!("{}.csv", made.name));
    std::fs::write(&path, "x,y\n1,2\n").unwrap();
    ui.focus("import-file");
    ui.key("Enter");
    ui.until("the new header read", |ui| {
        ui.document()["import"]["draft"]["newTable"]["columns"][0]["from"] == json!("x") && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    assert_eq!((ui.value("newtable-col-name-0"), ui.value("newtable-col-name-1")), (json!("x"), json!("y")), "the new file's names");
}

/// The import page into `made` with `note` matched by hand to the file's `label`, UPDATE
/// chosen, then the file rewritten as `text` and IMPORT pressed: the engine refuses the changed
/// file and the page reads it again.
fn changed_after_a_hand_match(db: &'static dbee_testkit::TestDb, t: &TestTarget, made: &Made<'_>, text: &str) -> Ui {
    let mut ui = page_into(db, t, made, PRICES);
    let note = from(&mut ui, "note");
    ui.click(&note);
    ui.frame();
    ui.click(&format!("{note}-file-3"));
    ui.until("the draft with `label`", |ui| {
        ui.document()["import"]["draft"]["applied"][4]["from"] == json!(3) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    ui.click("import-same-key-update");
    ui.frame();
    std::fs::write(ui.home.home.join(format!("{}.csv", made.name)), text).unwrap();
    assert!(enabled(&mut ui, "import-run"), "IMPORT on for the file as previewed");
    ui.click("import-run");
    ui
}

/// Unarmed on pg14: an existing table's file rewritten after its preview with the same header and
/// another row, then IMPORT: the page reads it again and keeps `note` matched by hand to
/// `label`, and IMPORT pressed again stores `label`'s values, not NULL.
#[test]
fn a_file_changed_with_the_same_header_keeps_the_hand_made_matching() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let mut ui = changed_after_a_hand_match(db, &t, &made, &format!("{PRICES}20.03.2026;4,10;3;decaf;Cocoa\n"));
    ui.until("the changed file read again", |ui| {
        let d = ui.document();
        d["import"]["previewing"].is_null() && ui.tag("import-facts").is_some_and(|f| f["value"] == json!("3 rows  5 columns"))
    });
    for _ in 0..3 {
        ui.frame();
    }
    ui.until("the matching made by hand again", |ui| {
        ui.document()["import"]["previewing"].is_null() && ui.document()["import"]["draft"]["applied"][4]["from"] == json!(3)
    });
    ui.frame();
    let note = from(&mut ui, "note");
    assert_eq!(ui.value(&note)["from"], json!("label"), "`note` still from `label`");
    ui.click("import-same-key-update");
    ui.frame();
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    drop(ui);
    let notes = t.sql(&format!("SELECT id, note FROM {} ORDER BY id", made.qualified())).unwrap();
    assert_eq!(notes, "1|house blend\n2|green\n3|decaf\n", "`label`'s values in `note`");
}

/// Unarmed on pg14: an existing table's file rewritten after its preview with another header,
/// then IMPORT: the page reads it again, matches its columns afresh, and its band says so.
#[test]
fn a_file_changed_with_another_header_says_its_columns_were_matched_again() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let mut ui = changed_after_a_hand_match(db, &t, &made, "valid_from;price;id;remark;product\n01.03.2026;3,50;1;house blend;Coffee\n");
    ui.until("the changed file read again", |ui| {
        ui.document()["import"]["previewing"].is_null() && ui.document()["import"]["draft"]["fileColumns"][3]["name"] == json!("remark")
    });
    for _ in 0..3 {
        ui.frame();
    }
    assert_eq!(
        ui.value("import-band"),
        json!({ "heading": "Nothing was imported", "message": "The file changed since it was previewed: its columns were matched again. Check them, then import." }),
        "the band says the columns were matched again"
    );
}

/// The `index` of each column of the draft's new table.
fn indexes(ui: &mut Ui) -> Vec<Json> {
    let columns = ui.document()["import"]["draft"]["newTable"]["columns"].clone();
    columns.as_array().into_iter().flatten().map(|c| c["index"].clone()).collect()
}

/// A header that names `a` twice: the preview shows the third column's own values, also after a
/// TYPE changed in COLUMNS, each column of the draft keeps its `index`, and the table made holds
/// each column's own values.
#[test]
fn a_header_with_a_name_twice_makes_a_new_table_of_each_columns_own_values() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = scratch_name(&t, "imp_new");
    let mut ui = new_table_page(db, &t, &made, "a,b,a\nx1,1,y1\nx2,2,y2\nx3,3,y3\n");
    assert_eq!(indexes(&mut ui), [json!(0), json!(1), json!(2)], "the engine's places");
    assert_eq!(ui.value("import-cell-0-0")["text"], json!("x1"));
    assert_eq!(ui.value("import-cell-0-2")["text"], json!("y1"), "the third column's own value");
    let [_, _, _, text_type] = types(&t);
    ui.click("newtable-col-type-1");
    ui.frame();
    ui.click(&format!("newtable-col-type-1-{text_type}"));
    ui.until("the new type read", |ui| {
        ui.document()["import"]["draft"]["newTable"]["columns"][1]["type"] == json!(text_type) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
    assert_eq!(indexes(&mut ui), [json!(0), json!(1), json!(2)], "the places kept after the change");
    assert_eq!(ui.value("import-cell-0-2")["text"], json!("y1"), "the third column's own value after the change");
    assert_eq!(ui.value("import-cell-2-2")["text"], json!("y3"));
    let columns = ui.document()["import"]["draft"]["newTable"]["columns"].clone();
    let name = |n: usize| columns[n]["name"].as_str().map(str::to_owned).unwrap_or_default();
    let (first, third) = (name(0), name(2));
    assert!(enabled(&mut ui, "import-run"), "IMPORT on");
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    let rows = t.sql(&format!("SELECT \"{first}\", b, \"{third}\" FROM {} ORDER BY b", made.qualified())).unwrap();
    assert_eq!(rows, "x1|1|y1\nx2|2|y2\nx3|3|y3\n", "each column's own values");
}

/// Whether `made` is a table on `t`.
fn exists(t: &TestTarget, made: &Made<'_>) -> bool {
    let (schema, name) = (made.schema, &made.name);
    let sql = match t.kind() {
        Kind::Postgres => format!("SELECT count(*) FROM pg_tables WHERE schemaname = '{schema}' AND tablename = '{name}'"),
        Kind::Sqlite => format!("SELECT count(*) FROM sqlite_master WHERE name = '{name}'"),
        _ => format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{schema}' AND table_name = '{name}'"),
    };
    t.sql(&sql).unwrap().trim() != "0"
}

/// A new table whose key, `code`, has no value in row 18,000 when the import reads the file, past
/// what the import's own scan reads first (about 100 KB here): the import fails, the band names the row and the column in the engine's words,
/// says once that nothing was imported, the page stays, and no table is left, on each family.
#[test]
fn a_key_value_missing_far_into_the_file_names_its_row_and_leaves_no_table() {
    let db = dbee_testkit::require_testdb!();
    // Every key there in the part the preview's scan reads; the last row's key missing, past it.
    // (A file changed between the preview and IMPORT is refused as changed, not imported.)
    let mut text = String::from("code,name\n");
    for n in 1..18_000 {
        text.push_str(&format!("c{n},item {n}\n"));
    }
    text.push_str(",the last\n");
    for t in families(db) {
        let at = t.name();
        let made = scratch_name(&t, "imp_new");
        let mut config = config_of(&t);
        if matches!(t.kind(), Kind::MySql | Kind::MariaDb) {
            config.database = "scratch".into();
        }
        let make: common::MakeApp = Box::new(|mut session, rx| {
            session.set_scan_bytes(100_000);
            DbeeApp::new(session, Some(rx))
        });
        let mut ui = Ui::connected_with(db, Setup { size: SIZE, config: Some(config), app: Some(make), ..Setup::default() });
        ui.execute("schema.importNewTable", json!({ "schema": made.schema, "dialog": true }));
        ui.frame();
        ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
        let path = ui.home.home.join(format!("{}.csv", made.name));
        std::fs::write(&path, &text).unwrap();
        read_file(&mut ui, &path);
        ui.click("newtable-key-0");
        ui.until("the key on `code`", |ui| {
            ui.document()["import"]["draft"]["newTable"]["columns"][0]["key"] == json!(true) && ui.document()["import"]["previewing"].is_null()
        });
        ui.frame();
        // A file not read whole: `code` was suggested TEXT before it was the key, and MySQL and
        // MariaDB take a key only on a sized type, so it is given one from the list.
        if matches!(t.kind(), Kind::MySql | Kind::MariaDb) {
            ui.click("newtable-col-type-0");
            ui.frame();
            ui.click("newtable-col-type-0-VARCHAR(255)");
            ui.until("the key's sized type", |ui| {
                ui.document()["import"]["draft"]["newTable"]["columns"][0]["type"] == json!("VARCHAR(255)")
                    && ui.document()["import"]["previewing"].is_null()
            });
            ui.frame();
        }
        assert!(ui.tag("newtable-col-problem-0").is_none(), "{at}: every key there in the file read");
        ui.click("import-run");
        ui.until("the band", |ui| ui.tag("import-band").is_some_and(|t| t["value"]["heading"] == json!("Nothing was imported")));
        assert_eq!(ui.value("import-band")["message"], json!("Row 18000: code: has no value, and the table's key needs one in every row."), "{at}");
        assert_eq!(import_tabs(&mut ui).len(), 1, "{at}: the page stays");
        ui.until("IMPORT back", |ui| enabled(ui, "import-run"));
        assert!(!exists(&t, &made), "{at}: no table left");
    }
}

/// A file of fourteen columns and forty rows: `id` the key, the rest text.
fn wide_file() -> String {
    let mut text = String::from("id");
    for c in 1..14 {
        text.push_str(&format!(",field_{c}"));
    }
    text.push('\n');
    for r in 1..=40 {
        text.push_str(&r.to_string());
        for c in 1..14 {
            text.push_str(&format!(",r{r}c{c}"));
        }
        text.push('\n');
    }
    text
}

/// The wide file as a new table on SQLite in a window `size`: IMPORT stays in view at the page's
/// foot whatever the page above it holds; TYPE in COLUMNS keeps a width that shows its name; the
/// grid gets the room left, never less than its header and three rows, and a page too short for
/// that scrolls to it without the grid ever reaching the bottom bar; IMPORT pressed there makes
/// the table, and it holds the file.
fn the_wide_file_makes_a_new_table_in(size: egui::Vec2) {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(2);
    let made = scratch_name(&t, "imp_wide");
    let mut ui = connected_to_target(db, &t, None, size);
    ui.execute("schema.importNewTable", json!({ "schema": made.schema, "dialog": true }));
    ui.frame();
    ui.until("the new-table page", |ui| ui.tag("import-file").is_some());
    let path = ui.home.home.join(format!("{}.csv", made.name));
    let text = wide_file();
    std::fs::write(&path, &text).unwrap();
    read_file(&mut ui, &path);
    let at = format!("{} x {}", size.x, size.y);
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
    let whole = |ui: &Ui, id: &str| {
        let r = ui.drawn(id);
        assert!(window.contains_rect(r) && r.height() >= 24.0 && r.width() >= 60.0, "{at}: {id} whole in the window: {r:?}");
        r
    };
    whole(&ui, "import-run");
    // FILE, CHOOSE and the file's facts (when there is room for them) apart.
    let choose = ui.drawn("import-choose");
    assert!(!ui.drawn("import-file").intersects(choose), "{at}: FILE and CHOOSE apart");
    if ui.tag("import-facts").is_some() {
        let facts = ui.drawn("import-facts");
        assert!(facts.left() >= choose.right(), "{at}: the facts {facts:?} right of CHOOSE {choose:?}");
    }
    assert!(ui.drawn("newtable-col-type-0").width() >= 110.0, "{at}: TYPE wide enough for its name: {:?}", ui.drawn("newtable-col-type-0"));
    // Scrolled down from the file bar until the grid's least height is in view.
    let least = 30.0 + 3.0 * 26.0;
    let grid = common::scroll_to_grid(&mut ui, least, |ui| {
        whole(ui, "import-run");
    });
    assert!(grid.height() >= least, "{at}: the grid shows its header and three rows: {grid:?}");
    let foot = whole(&ui, "import-cancel").top().min(whole(&ui, "import-run").top());
    assert!(grid.bottom() <= foot, "{at}: the grid {grid:?} ends above the bottom bar at {foot}");
    // IMPORT from here makes the table, holding the file.
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    let columns: Vec<String> = std::iter::once("id".to_owned()).chain((1..14).map(|c| format!("field_{c}"))).collect();
    let rows = t.sql(&format!("SELECT {} FROM {} ORDER BY id", columns.join(", "), made.qualified())).unwrap();
    let file: String = text.lines().skip(1).map(|l| format!("{}\n", l.replace(',', "|"))).collect();
    assert_eq!(rows, file, "{at}: the new table holds the file");
}

#[test]
fn the_wide_file_makes_a_new_table_in_the_small_window() {
    the_wide_file_makes_a_new_table_in(egui::vec2(640.0, 420.0));
}

#[test]
fn the_wide_file_makes_a_new_table_in_the_large_window() {
    the_wide_file_makes_a_new_table_in(egui::vec2(1280.0, 800.0));
}

// ---- The file's encoding, unarmed --------------------------------------------------------------

/// `Kõrvits` and `äöü šž` in Windows-1257 (õ F5, ä E4, ö F6, ü FC, š F0, ž FE): not UTF-8.
const BALTIC: &[u8] = b"id,product,price,valid_from,note\n1,K\xF5rvits,3.50,2026-03-01,\xE4\xF6\xFC \xF0\xFE\n";

/// The rows `made` holds after [`BALTIC`]'s row went in beside the one it had.
fn baltic_rows(t: &TestTarget) -> String {
    format!("1|Kõrvits|{}|2026-03-01|äöü šž\n2|Old|{}|2020-01-01|old\n", decimal(t, "3.50"), decimal(t, "1.00").trim_end_matches('.'))
}

/// ENCODING opened and `encoding` (the engine's param value) chosen; the preview read again.
fn choose_encoding(ui: &mut Ui, encoding: &str, read_as: &str) {
    ui.click("import-encoding");
    ui.frame();
    ui.click(&format!("import-encoding-{encoding}"));
    ui.until("the file read again", |ui| {
        ui.document()["import"]["draft"]["encoding"] == json!(read_as) && ui.document()["import"]["previewing"].is_null()
    });
    ui.frame();
}

/// IMPORT pressed with UPDATE for a key the table holds; the page's notice waited for.
fn import_it(ui: &mut Ui, at: &str) {
    ui.click("import-same-key-update");
    ui.frame();
    assert!(enabled(ui, "import-run"), "{at}: IMPORT on");
    ui.click("import-run");
    ui.until("the notice", |ui| ui.tag("notice").is_some_and(|n| n["value"].as_str().is_some_and(|v| v.starts_with("Imported"))));
}

/// A Windows-1257 file on PostgreSQL and SQLite: read as UTF-8 the page names the file and its
/// line and IMPORT is off; Windows-1257 chosen, the cells show õ, ä, ö, ü, š and ž, and the table
/// holds them after IMPORT.
#[test]
fn a_windows_1257_file_imports_once_its_encoding_is_chosen() {
    let db = dbee_testkit::require_testdb!();
    let mut all = families(db);
    all.remove(1);
    for t in &all {
        let at = t.name();
        let made = prices_table(t);
        let mut ui = page_into(db, t, &made, BALTIC);
        assert_eq!(ui.value("import-note"), json!(format!("`{}.csv` isn't UTF-8 (line 2): choose its encoding.", made.name)), "{at}");
        assert_eq!(ui.value("import-encoding"), json!(null), "{at}: nothing chosen yet");
        assert!(!enabled(&mut ui, "import-run"), "{at}: IMPORT off");
        choose_encoding(&mut ui, "windows-1257", "windows1257");
        assert_eq!(ui.value("import-encoding"), json!("windows-1257"), "{at}");
        assert!(ui.tag("import-note").is_none(), "{at}: no note: {:?}", ui.tag("import-note"));
        assert_eq!(ui.value("import-cell-0-1")["text"], json!("Kõrvits"), "{at}");
        assert_eq!(ui.value("import-cell-0-4")["text"], json!("äöü šž"), "{at}");
        import_it(&mut ui, &at);
        drop(ui);
        assert_eq!(rows_of(t, &made), baltic_rows(t), "{at}: the table holds the file's letters");
    }
}

/// Files that end inside a character (UTF-8, UTF-16 with its mark) or inside a quoted field, on
/// SQLite: the page says the file is cut and on which line, and IMPORT stays off; the table is as
/// it was.
#[test]
#[ignore = "the engine does not yet say that a file ends inside a character or a quoted field (`cut`), so the page cannot tell a cut file from one in another encoding"]
fn a_file_cut_inside_a_character_or_a_quoted_field_is_said_and_keeps_import_off() {
    let db = dbee_testkit::require_testdb!();
    let t = dbee_testkit::targets_of(&[Kind::Sqlite]).remove(0);
    let text = "id,product,price,valid_from,note\n1,Kõrvits,3.50,2026-03-01,äöü\n";
    let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
    let cases: [(&str, Vec<u8>, &str); 3] = [
        ("UTF-8", text.as_bytes()[..text.len() - 2].to_vec(), "ends in the middle of a character on line 2: the file is cut."),
        ("UTF-16", utf16[..utf16.len() - 1].to_vec(), "ends in the middle of a character on line 2: the file is cut."),
        ("a quoted field", b"id,product\n1,Coffee\n2,\"Tea\n".to_vec(), "ends inside a quoted field on line 3: the file is cut."),
    ];
    for (at, bytes, says) in cases {
        let made = prices_table(&t);
        let before = rows_of(&t, &made);
        let mut ui = page_into(db, &t, &made, bytes);
        let file = format!("`{}.csv` {says}", made.name);
        let shown = [ui.tag("import-note"), ui.tag("import-band")];
        assert!(shown.iter().flatten().any(|s| s["value"] == json!(file) || s["value"]["message"] == json!(file)), "{at}: {file} in {shown:?}");
        assert!(!enabled(&mut ui, "import-run"), "{at}: IMPORT off");
        drop(ui);
        assert_eq!(rows_of(&t, &made), before, "{at}: the table as it was");
    }
}

/// A UTF-16 file without a byte order mark on PostgreSQL: dbee reads it as UTF-16 by itself,
/// ENCODING shows the order it found, and the table holds the file's letters after IMPORT.
#[test]
fn a_utf_16_file_is_read_as_such_and_imports() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(0);
    let made = prices_table(&t);
    let text = "id,product,price,valid_from,note\n1,Kõrvits,3.50,2026-03-01,äöü šž\n";
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut ui = page_into(db, &t, &made, bytes);
    assert_eq!(ui.document()["import"]["draft"]["encoding"], json!("utf16le"));
    assert_eq!(ui.value("import-encoding"), json!("utf-16le"), "ENCODING shows what was found");
    assert_eq!(ui.value("import-cell-0-4")["text"], json!("äöü šž"));
    import_it(&mut ui, "pg14");
    drop(ui);
    assert_eq!(rows_of(&t, &made), baltic_rows(&t), "the table holds the file's letters");
}

/// The file replaced after its preview: IMPORT writes nothing, the band says the file changed,
/// and the page reads the file again; IMPORT then imports what the file now holds.
#[test]
fn a_file_replaced_after_its_preview_is_read_again_not_imported() {
    let db = dbee_testkit::require_testdb!();
    let t = families(db).remove(2);
    let made = prices_table(&t);
    let before = rows_of(&t, &made);
    let mut ui = page_into(db, &t, &made, PRICES);
    ui.click("import-same-key-update");
    ui.frame();
    let path = ui.home.home.join(format!("{}.csv", made.name));
    let next = path.with_extension("next");
    std::fs::write(&next, format!("{PRICES}20.03.2026;4,10;3;dark;Cocoa\n")).unwrap();
    std::fs::rename(&next, &path).unwrap();
    ui.click("import-run");
    ui.until("the band", |ui| ui.tag("import-band").is_some_and(|t| t["value"]["heading"] == json!("Nothing was imported")));
    assert_eq!(ui.value("import-band")["message"], json!("The file changed since it was previewed. Look at it again."));
    assert_eq!(rows_of(&t, &made), before, "the table as it was");
    ui.until("the file read again", |ui| ui.value("import-facts") == json!("3 rows  5 columns"));
    ui.click("import-same-key-update");
    ui.frame();
    ui.click("import-run");
    ui.until("the page closed", |ui| import_tabs(ui).is_empty());
    assert!(rows_of(&t, &made).contains("Cocoa"), "the file as it is now");
}
