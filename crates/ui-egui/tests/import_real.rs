//! The import page on the real commands, unarmed: a file imported into a table and a file made
//! a new table, on a server of each family (PostgreSQL, MySQL, SQLite), each table made by the
//! test in `scratch` (SQLite: `main` of a copy of its own) and dropped at its end, also when an
//! assertion fails.

mod common;

use common::{Ui, connected_to_target};
use dbee_testkit::{DropAtEnd, Kind, TestTarget};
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
        Kind::Postgres => format!("CREATE TABLE {q} (id integer PRIMARY KEY, product text NOT NULL, price numeric(10,2), valid_from date, note text)"),
        Kind::Sqlite => format!("CREATE TABLE {q} (id INTEGER PRIMARY KEY, product TEXT NOT NULL, price NUMERIC, valid_from DATE, note TEXT)"),
        _ => format!(
            "CREATE TABLE {q} (id INT PRIMARY KEY, product VARCHAR(40) NOT NULL, price DECIMAL(10,2), valid_from DATE, note VARCHAR(40))"
        ),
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
fn page_into(db: &dbee_testkit::TestDb, t: &TestTarget, made: &Made<'_>, text: &str) -> Ui {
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
    ui.until("the draft with `label`", |ui| ui.document()["import"]["draft"]["applied"][4]["from"] == json!(3) && ui.document()["import"]["previewing"].is_null());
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
    ui.until("the draft with `label`", |ui| ui.document()["import"]["draft"]["applied"][4]["from"] == json!(3) && ui.document()["import"]["previewing"].is_null());
    ui.frame();
    ui.click("import-same-key-stop");
    ui.frame();
    ui.click("import-run");
    ui.until("the band", |ui| ui.tag("import-band").is_some_and(|t| t["value"]["heading"] == json!("Nothing was imported")));
    let message = ui.value("import-band")["message"].clone();
    assert!(message.as_str().is_some_and(|m| m.contains("Row 2")), "the row named: {message}");
    assert_eq!(import_tabs(&mut ui).len(), 1, "the page stays");
    assert_eq!(rows_of(&t, &made), before, "the table as it was");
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

/// The page's tab closed while its import runs: one question that names the import; CLOSE
/// closes the page, stops the import, asks nothing more, and the table is as it was.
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
