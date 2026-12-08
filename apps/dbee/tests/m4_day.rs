//! The M4 day end to end in the real window: the exports of the product's import-and-export day,
//! each through the window's own buttons and dialogs and each file checked against the database
//! it came from. It drives `dbee --control <port>` on a throwaway home with the environment of
//! `cargo xtask run-isolated` (the database tools looked for in `DBEE_TOOLS_PATH` only), through
//! the control channel alone (`docs/control-protocol.md`), and saves a screenshot of each step as
//! `target/m4-day/<n>-<step>.png`, to look at.
//!
//! The day, in one window:
//! 1. On PostgreSQL 14 (`pg14`): EXPORT in `shop.customers`' table bar writes every row.
//! 2. `shop.orders` filtered to `id <= 30` and sorted by `id` descending: its EXPORT writes the
//!    tab's rows in the tab's order.
//! 3. The tree's Export Tables… on `shop`: two tables ticked, one file each in a new folder, each
//!    with every row of its table (its first column's values, as the database holds them).
//! 4. A query whose result is cut (25,000 rows, 10,000 held): its EXPORT runs the query again and
//!    writes all of them.
//! 5. File ▸ Export Database… as SQL: `pg_dump` writes the whole database; its `shop.customers`
//!    holds every customer's id.
//! 6. The same query exported again while the server holds it back: File ▸ Disconnect asks once,
//!    DISCONNECT ANYWAY stops the export, closes the connection and leaves no file, nor a part of one.
//! 7. On MySQL 8.0 (`mysql80`, database `shop`): File ▸ Export Database… with `mysqldump` writes
//!    the tables and every customer's address.
//! 8. On MariaDB (`mariadbnew`, database `shop`): the same with `mariadb-dump`.
//! 9. Back on `pg14`: File ▸ Import Database… of a plain dump into a new database; OPEN goes there,
//!    and its table holds the file's rows. The new database is dropped at the end.
//! 10. A SQLite file (a copy of the seed): File ▸ Export Database… offers nothing to choose but the
//!     file and writes a copy of the database file, with every customer.
//! 11. The tree's Import as new table… on its `main`: a CSV file becomes the table `products`, which
//!     holds the file's rows.
//! 12. The tree's Import… on `products`: a second file (its own delimiter, decimal comma, columns in
//!     another order) with UPDATE for a key already there: one row added, one updated, the table
//!     as the two files say.
//! 13. On MariaDB (`mariadbnew`): a small database of the day's own, whose key takes its values
//!     from a sequence, exported with `mariadb-dump`, then File ▸ Import Database… into a new
//!     database: the notice says the column's default now reads the new database's sequence, the
//!     tree shows the new database, and it holds the rows. Both databases are dropped at the end.
//!
//! It opens a window on the desktop, so `cargo xtask ci` skips it: it runs on a virtual screen,
//! with the test servers up and the tools installed (the dev image has them):
//!
//! ```sh
//! xvfb-run -a -s "-screen 0 1920x1080x24" cargo test --workspace --test m4_day -- --ignored --nocapture
//! ```
//!
//! It prints `SKIPPED` without the test servers (with `DBEE_REQUIRE_ORACLES=1` it fails instead)
//! or without a display (`DISPLAY` or `WAYLAND_DISPLAY`).
//!
//! Safety: the app gets an isolated run's environment (`common`): a throwaway home, in-memory
//! secrets and clipboard, the test servers as its only targets and the home and `target/` as its
//! only folders. Every file the day writes is in the throwaway home. The day reads the seed and
//! changes nothing in it (steps 11 and 12 write to the SQLite copy in the throwaway home); the
//! databases it makes (steps 9 and 13) are dropped when the test ends, also when it fails; the lock that holds the query back is a session of the test's
//! own, released when the test ends, also when it fails.

mod common;

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use common::App;
use dbee_testkit::{Server, TestDb, TestTarget, temp_home, unique};
use serde_json::{Value as Json, json};

/// Where the screenshots go, from the repository root (the app's working directory).
const SHOTS: &str = "target/m4-day";

/// Where the dev image keeps the database tools: PostgreSQL 18's `pg_dump` (it reads 14 too),
/// MySQL's `mysqldump` and MariaDB's `mariadb-dump`.
const TOOLS: [&str; 3] = ["/usr/lib/postgresql/18/bin", "/usr/local/mysql/bin", "/usr/bin"];

/// The head and the last lines pg_dump writes in a plain file.
const PG_HEAD: &str = "--\n-- PostgreSQL database dump\n--\n\n-- Dumped from database version 14.0\n-- Dumped by pg_dump version 14.0\n\n";
const PG_END: &str = "\n--\n-- PostgreSQL database dump complete\n--\n\n";

/// The longest a whole-database dump may take.
const DUMP_WAIT: Duration = Duration::from_secs(300);

/// The query whose result is cut: more rows than a result holds (10,000), each its own number.
const CUT_ROWS: u64 = 25_000;

/// `n` with a comma between thousands, as the app writes counts.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The first field of each line of a CSV file after its header.
fn first_fields(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines().skip(1).map(|l| l.split(',').next().unwrap_or_default().to_owned()).collect()
}

/// The lines of `sql`'s answer on `server`.
fn rows(server: &Server, sql: &str) -> Vec<String> {
    dbee_testkit::sql(server, sql).unwrap_or_else(|e| panic!("{}: {e}", server.name)).lines().map(str::to_owned).collect()
}

fn count(server: &Server, table: &str) -> u64 {
    rows(server, &format!("SELECT count(*) FROM {table}")).first().and_then(|n| n.trim().parse().ok()).unwrap_or_else(|| panic!("a count of {table}"))
}

/// `values` sorted as numbers where they are numbers, as text after them.
fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort_by(|a, b| match (a.parse::<i64>(), b.parse::<i64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        _ => a.cmp(b),
    });
    values
}

/// The header's first field of a CSV file.
fn first_column(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines().next().and_then(|l| l.split(',').next()).unwrap_or_default().trim_matches('"').to_owned()
}

/// The cells of row `row` of the result the query tab shows, `columns` of them, as drawn.
fn cells(app: &mut App, row: usize, columns: usize) -> Vec<String> {
    (0..columns).map(|c| app.value(&format!("grid-cell-{row}-{c}"))["text"].as_str().unwrap_or_default().to_owned()).collect()
}

/// Every connection closed (one window holds one at a time), whatever it would lose.
fn close_all(app: &mut App) {
    for _ in 0..3 {
        if app.document()["screen"] == "connections" {
            break;
        }
        app.execute("connection.close", json!({ "force": true }));
    }
    app.until("every connection closed", |app| app.document()["screen"] == "connections");
}

/// A connection to `server`, opened through the engine's `connection.open`.
fn open(app: &mut App, db: &TestDb, server: &Server, database: &str) {
    let kind = if server.name.starts_with("pg") {
        "postgres"
    } else if server.name.starts_with("mariadb") {
        "mariadb"
    } else {
        "mysql"
    };
    let config = json!({
        "name": server.name, "kind": kind, "host": "127.0.0.1", "port": server.port,
        "user": if kind == "postgres" { "postgres" } else { "root" }, "database": database, "sslMode": "prefer",
    });
    app.execute("connection.open", json!({ "config": config, "password": db.password }));
    app.until("the workspace", |app| app.document()["screen"] == "workspace");
}

/// File (or another top menu) ▸ `id`.
fn menu(app: &mut App, top: &str, id: &str) {
    app.click(&format!("menu-{top}"));
    app.inspect();
    app.click(&format!("menu-{id}"));
    app.inspect();
}

/// The notice that ends a transfer, waited for up to `wait`: its words.
fn notice(app: &mut App, wait: Duration) -> String {
    let start = Instant::now();
    loop {
        if let Some(t) = app.tag("notice") {
            return t["value"].as_str().unwrap_or_default().to_owned();
        }
        assert!(start.elapsed() < wait, "gave up waiting for the notice");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Closes every notice in view.
fn close_notices(app: &mut App) {
    while app.tag("notice-close").is_some() {
        app.click("notice-close");
        app.inspect();
    }
}

/// FILE (or FOLDER) `id` set to `path`, then EXPORT.
fn export_to(app: &mut App, id: &str, path: &Path) {
    app.replace(id, &path.display().to_string());
    app.inspect();
    app.click("dialog-ok");
    app.inspect();
    assert_eq!(app.inspect()["dialog"], Json::Null, "EXPORT started it");
}

/// The import page's FILE set to `path` and read: the engine's draft of it, no read pending.
fn read_file(app: &mut App, path: &Path) {
    app.replace("import-file", &path.display().to_string());
    app.key("Enter");
    app.until("the file read", |app| {
        let d = app.document();
        d["import"]["draft"]["path"] == json!(path) && d["import"]["previewing"].is_null()
    });
    app.inspect();
}

/// The query tab's result held, after `sql` ran from its own tab.
fn run_query(app: &mut App, sql: &str) {
    app.execute("tab.newQuery", json!({ "text": sql }));
    app.execute("query.run", json!({}));
    app.until("the result", |app| {
        let q = app.document()["query"].clone();
        q["running"].is_null() && q["results"].as_array().is_some_and(|r| !r.is_empty())
    });
}

#[test]
#[ignore = "opens a window on the desktop; run by hand: cargo test --workspace --test m4_day -- --ignored --nocapture"]
fn m4_day_end_to_end() {
    let db = dbee_testkit::require_testdb!();
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        dbee_testkit::skipped("m4_day: no display (DISPLAY or WAYLAND_DISPLAY) to open the window on");
        return;
    }
    let root = dbee_testkit::repo_root();
    let _ = std::fs::remove_dir_all(root.join(SHOTS));
    let (pg, my) = (db.server("pg14").unwrap(), db.server("mysql80").unwrap());
    let pg_target: TestTarget = dbee_testkit::target(pg);
    let home = temp_home(None, None);
    let tools: OsString = std::env::join_paths(TOOLS).unwrap();
    let mut app = App::start_with_tools(&root, &home.home, db, SHOTS, &tools);
    let out = |name: &str| home.home.join(name);
    open(&mut app, db, pg, "dbee");

    // 1. A table: EXPORT in its table bar, every row.
    app.execute("table.open", json!({ "schema": "shop", "table": "customers" }));
    app.settled("the customers' page");
    app.click("table-export");
    app.until("the export dialog", |app| app.tag("dialog-file").is_some());
    assert_eq!(app.value("dialog-text"), json!("All rows of shop.customers."));
    app.shot(&root, "1-table-dialog");
    export_to(&mut app, "dialog-file", &out("customers.csv"));
    let n = count(pg, "shop.customers");
    assert_eq!(notice(&mut app, common::WAIT), format!("Exported {} rows to customers.csv.", thousands(n)));
    app.shot(&root, "1-table-done");
    let mut written = first_fields(&out("customers.csv"));
    written.sort_by_key(|id| id.parse::<u64>().unwrap_or(u64::MAX));
    assert_eq!(written, rows(pg, "SELECT id FROM shop.customers ORDER BY id"), "every customer, once");
    close_notices(&mut app);

    // 2. A filtered, sorted tab: its rows, in its order.
    app.execute("table.open", json!({ "schema": "shop", "table": "orders" }));
    app.settled("the orders' page");
    app.execute("table.setFilters", json!({ "filters": [{ "column": "id", "op": "le", "value": "30" }] }));
    app.settled("the filtered page");
    app.click("grid-header-0");
    app.until("ascending", |app| app.table()["sort"] == json!({ "column": "id", "dir": "asc" }) && app.table()["loading"].is_null());
    app.click("grid-header-0");
    app.until("descending", |app| app.table()["sort"] == json!({ "column": "id", "dir": "desc" }) && app.table()["loading"].is_null());
    app.click("table-export");
    app.until("the export dialog", |app| app.tag("dialog-file").is_some());
    let text = app.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.ends_with("matching the filters.")), "{text}");
    app.shot(&root, "2-filtered-dialog");
    export_to(&mut app, "dialog-file", &out("orders-30.csv"));
    notice(&mut app, common::WAIT);
    assert_eq!(
        first_fields(&out("orders-30.csv")),
        rows(pg, "SELECT id FROM shop.orders WHERE id <= 30 ORDER BY id DESC"),
        "the tab's rows in its order"
    );
    close_notices(&mut app);

    // 3. Several tables: the tree's Export Tables… on `shop`, two ticked, a file each.
    app.right_click("tree-schema-shop");
    app.inspect();
    app.click("tree-menu-export-tables");
    app.until("the several tables' dialog", |app| app.tag("dialog-folder").is_some());
    app.click("dialog-tables-all");
    app.inspect();
    let mut drawn: Vec<(f64, String)> = app
        .tags_with("dialog-tables-row-")
        .iter()
        .filter_map(|w| Some((w["rect"][1].as_f64()?, w["id"].as_str()?.strip_prefix("dialog-tables-row-")?.to_owned())))
        .collect();
    drawn.sort_by(|a, b| a.0.total_cmp(&b.0));
    let picked: Vec<String> = drawn.into_iter().take(2).map(|(_, t)| t).collect();
    assert_eq!(picked.len(), 2, "two tables in view to tick");
    for t in &picked {
        app.click(&format!("dialog-tables-row-{t}"));
        app.inspect();
    }
    app.shot(&root, "3-tables-dialog");
    let folder = out(&unique("shop-tables"));
    export_to(&mut app, "dialog-folder", &folder);
    let said = notice(&mut app, common::WAIT);
    assert!(said.starts_with("Exported 2 tables, "), "{said}");
    app.shot(&root, "3-tables-done");
    for t in &picked {
        let file = folder.join(format!("shop.{t}.csv"));
        let column = first_column(&file);
        let held = rows(pg, &format!("SELECT \"{column}\"::text FROM shop.{t}"));
        assert_eq!(sorted(first_fields(&file)), sorted(held), "{t}: every row's {column}, as the database holds it");
    }
    close_notices(&mut app);

    // 4. A cut query result: EXPORT runs the query again and writes every row.
    let cut = format!("SELECT g FROM generate_series(1, {CUT_ROWS}) AS g ORDER BY g");
    run_query(&mut app, &cut);
    app.click("query-export");
    app.until("the query export dialog", |app| app.tag("dialog-file").is_some());
    let text = app.value("dialog-text");
    assert!(text.as_str().is_some_and(|t| t.ends_with("The query runs again to write them.")), "a cut result runs again: {text}");
    app.shot(&root, "4-query-dialog");
    export_to(&mut app, "dialog-file", &out("series.csv"));
    assert_eq!(notice(&mut app, common::WAIT), format!("Exported {} rows to series.csv.", thousands(CUT_ROWS)));
    let want: Vec<String> = (1..=CUT_ROWS).map(|n| n.to_string()).collect();
    assert_eq!(first_fields(&out("series.csv")), want, "every row of the query, not the 10,000 held");
    close_notices(&mut app);

    // 5. The whole database as SQL, through pg_dump.
    menu(&mut app, "File", "database.export");
    app.until("the database export's dialog", |app| app.tag("dialog-file").is_some());
    app.until("the tool found", |app| app.tag("dialog-tool").is_some_and(|t| t["value"]["state"] != "asking"));
    assert_eq!(app.value("dialog-tool")["state"], json!("found"), "{}", app.value("dialog-tool"));
    app.click("dialog-format-sql");
    app.inspect();
    app.shot(&root, "5-database-dialog");
    export_to(&mut app, "dialog-file", &out("dbee.sql"));
    assert_eq!(notice(&mut app, DUMP_WAIT), "Exported dbee to dbee.sql.");
    app.shot(&root, "5-database-done");
    let dump = std::fs::read_to_string(out("dbee.sql")).unwrap();
    assert!(dump.contains("CREATE TABLE shop.customers"), "the table");
    let copied = dump
        .split_once("COPY shop.customers ")
        .and_then(|(_, rest)| rest.split_once("\n\\.\n"))
        .map(|(block, _)| block.lines().skip(1).map(|l| l.split('\t').next().unwrap_or_default().to_owned()).collect::<Vec<_>>());
    assert_eq!(copied.map(sorted), Some(rows(pg, "SELECT id FROM shop.customers ORDER BY id")), "every customer's id in its COPY");
    close_notices(&mut app);

    // 6. The query exported again, held back by the server; Disconnect asks once and stops it.
    let key = unique("m4day");
    let held_query = format!("SELECT g FROM generate_series(1, {CUT_ROWS}) AS g WHERE {} ORDER BY g", pg_target.waits_for_lock_sql(&key));
    run_query(&mut app, &held_query);
    let held = pg_target.hold_lock(&key).unwrap();
    app.click("query-export");
    app.until("the query export dialog", |app| app.tag("dialog-file").is_some());
    let stopped = out("stopped.csv");
    export_to(&mut app, "dialog-file", &stopped);
    app.until("the export running", |app| app.document()["transfers"].as_array().is_some_and(|t| !t.is_empty()));
    menu(&mut app, "File", "connection.close");
    assert_eq!(app.inspect()["dialog"], json!("confirm"));
    let asked = app.value("dialog-text");
    assert!(asked.as_str().is_some_and(|t| t.contains("still running") && t.contains("stopped.csv")), "the export named: {asked}");
    app.shot(&root, "6-disconnect-question");
    app.click("dialog-ok");
    app.until("the connection closed", |app| {
        assert_ne!(app.inspect()["dialog"], json!("confirm"), "answered once: no second question");
        app.document()["screen"] == "connections"
    });
    assert!(app.document()["transfers"].as_array().is_none_or(Vec::is_empty), "the export stopped");
    assert!(!stopped.exists(), "and left no file");
    let parts: Vec<String> =
        std::fs::read_dir(&home.home).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.contains("stopped")).collect();
    assert!(parts.is_empty(), "nor a part of one: {parts:?}");
    drop(held);
    close_notices(&mut app);

    // 7. MySQL 8.0: the database through mysqldump.
    open(&mut app, db, my, "shop");
    menu(&mut app, "File", "database.export");
    app.until("the database export's dialog", |app| app.tag("dialog-file").is_some());
    app.until("the tool found", |app| app.tag("dialog-tool").is_some_and(|t| t["value"]["state"] != "asking"));
    assert_eq!(app.value("dialog-tool")["state"], json!("found"), "{}", app.value("dialog-tool"));
    app.shot(&root, "7-mysql-dialog");
    export_to(&mut app, "dialog-file", &out("shop-mysql.sql"));
    assert_eq!(notice(&mut app, DUMP_WAIT), "Exported shop to shop-mysql.sql.");
    let dump = std::fs::read_to_string(out("shop-mysql.sql")).unwrap();
    assert!(dump.contains("CREATE TABLE `customers`") && dump.contains("CREATE TABLE `orders`"), "the tables");
    let missing: Vec<String> = rows(my, "SELECT email FROM shop.customers").into_iter().filter(|e| !dump.contains(&format!("'{e}'"))).collect();
    assert!(missing.is_empty(), "every customer's address: {} missing, {:?}…", missing.len(), missing.first());
    app.shot(&root, "7-mysql-done");
    close_notices(&mut app);

    // 8. MariaDB: the database through mariadb-dump.
    let maria = db.server("mariadbnew").unwrap();
    close_all(&mut app);
    open(&mut app, db, maria, "shop");
    menu(&mut app, "File", "database.export");
    app.until("the database export's dialog", |app| app.tag("dialog-file").is_some());
    app.until("the tool found", |app| app.tag("dialog-tool").is_some_and(|t| t["value"]["state"] != "asking"));
    assert_eq!(app.value("dialog-tool")["state"], json!("found"), "{}", app.value("dialog-tool"));
    app.shot(&root, "8-mariadb-dialog");
    export_to(&mut app, "dialog-file", &out("shop-mariadb.sql"));
    assert_eq!(notice(&mut app, DUMP_WAIT), "Exported shop to shop-mariadb.sql.");
    let dump = std::fs::read_to_string(out("shop-mariadb.sql")).unwrap();
    assert!(dump.contains("CREATE TABLE `customers`") && dump.contains("CREATE TABLE `orders`"), "the tables");
    let missing: Vec<String> = rows(maria, "SELECT email FROM shop.customers").into_iter().filter(|e| !dump.contains(&format!("'{e}'"))).collect();
    assert!(missing.is_empty(), "every customer's address: {} missing, {:?}…", missing.len(), missing.first());
    app.shot(&root, "8-mariadb-done");
    close_notices(&mut app);

    // 9. A plain dump into a new PostgreSQL database, and OPEN there.
    let name = unique("m4day");
    let _new = dbee_testkit::DropAtEnd::new(pg, [format!("DATABASE IF EXISTS \"{name}\" WITH (FORCE)")]);
    close_all(&mut app);
    open(&mut app, db, pg, "dbee");
    let file = out(&format!("{name}.sql"));
    let copy = "COPY public.parts (id, label) FROM stdin;\n1\tbolt\n2\tnut é\n3\t\\N\n\\.\n";
    std::fs::write(&file, format!("{PG_HEAD}CREATE TABLE public.parts (id integer, label text);\n{copy}{PG_END}")).unwrap();
    menu(&mut app, "File", "database.import");
    app.until("the import dialog", |app| app.tag("dialog-file").is_some());
    app.replace("dialog-file", &file.display().to_string());
    app.until("the file read", |app| app.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading"));
    app.click("dialog-into-new");
    app.until("NAME", |app| app.tag("dialog-name").is_some());
    assert_eq!(app.value("dialog-name"), json!(name), "the engine's name: the file's");
    app.until("IMPORT on", |app| app.tag("dialog-ok").is_some_and(|t| t.get("enabled").is_none()));
    app.shot(&root, "9-import-dialog");
    app.click("dialog-ok");
    assert_eq!(notice(&mut app, common::WAIT), format!("Imported into the new database {name}."));
    app.shot(&root, "9-import-done");
    app.click("notice-action");
    app.until("the new database open", |app| app.tag("tree-table-public.parts").is_some());
    run_query(&mut app, "SELECT id, label FROM public.parts ORDER BY id");
    let got: Vec<Vec<String>> = (0..3).map(|r| cells(&mut app, r, 2)).collect();
    assert_eq!(got, [["1", "bolt"], ["2", "nut é"], ["3", "NULL"]], "the file's rows, there");
    close_notices(&mut app);

    // 10. SQLite: Export Database… writes a copy of the seed's database file, made by SQLite.
    let seed = dbee_testkit::sqlite_seeded(&home.home.join("files"));
    close_all(&mut app);
    app.execute("connection.openFile", json!({ "path": seed }));
    app.until("the SQLite file open", |app| app.document()["screen"] == "workspace" && app.tag("tree-table-main.customers").is_some());
    run_query(&mut app, "SELECT count(*) FROM customers");
    let customers: u64 = cells(&mut app, 0, 1)[0].replace(',', "").parse().unwrap();
    menu(&mut app, "File", "database.export");
    app.until("the database export's dialog", |app| app.tag("dialog-file").is_some());
    assert!(app.tag("dialog-what").is_none() && app.tag("dialog-format").is_none(), "nothing to choose but the file");
    app.shot(&root, "10-sqlite-dialog");
    export_to(&mut app, "dialog-file", &out("seed.sqlite"));
    let said = notice(&mut app, DUMP_WAIT);
    assert!(said.starts_with("Exported ") && said.ends_with(" to seed.sqlite."), "{said}");
    let sqlite3 = dbee_testkit::on_path("sqlite3").expect("the sqlite3 shell");
    let counted = std::process::Command::new(sqlite3).arg(out("seed.sqlite")).arg("SELECT count(*) FROM customers").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&counted.stdout).trim(), customers.to_string(), "every customer, in a database file");
    app.shot(&root, "10-sqlite-done");
    close_notices(&mut app);

    // 11. A CSV file as a new table, through the tree's Import as new table….
    let products = out("products.csv");
    std::fs::write(&products, "id,product,price\n1,Coffee,3.25\n2,Tea,2.75\n3,Cocoa,4.5\n").unwrap();
    app.right_click("tree-schema-main");
    app.inspect();
    app.click("tree-menu-import-new-table");
    app.until("the new-table page", |app| app.tag("import-file").is_some());
    read_file(&mut app, &products);
    assert_eq!(app.value("newtable-name"), json!("products"), "the file's name");
    app.shot(&root, "11-new-table-page");
    app.click("import-run");
    assert_eq!(notice(&mut app, common::WAIT), "Created main.products with 3 rows.");
    app.shot(&root, "11-new-table-done");
    run_query(&mut app, "SELECT id, product, price FROM products ORDER BY id");
    let got: Vec<Vec<String>> = (0..3).map(|r| cells(&mut app, r, 3)).collect();
    assert_eq!(got, [["1", "Coffee", "3.25"], ["2", "Tea", "2.75"], ["3", "Cocoa", "4.5"]], "the table holds the file");
    close_notices(&mut app);

    // 12. A second file into that table, through the tree's Import…: UPDATE for a key already there.
    let more = out("products-more.csv");
    std::fs::write(&more, "price;id;product\n5,5;3;Cocoa dark\n1,25;4;Water\n").unwrap();
    app.until("products in the tree", |app| app.tag("tree-table-main.products").is_some());
    app.right_click("tree-table-main.products");
    app.inspect();
    app.click("tree-menu-import");
    app.until("the import page", |app| app.tag("import-file").is_some());
    read_file(&mut app, &more);
    assert_eq!(app.value("import-decimal"), json!("comma"), "the engine read the decimal comma");
    app.click("import-same-key-update");
    app.inspect();
    app.shot(&root, "12-import-page");
    app.click("import-run");
    assert_eq!(notice(&mut app, common::WAIT), "Imported 2 rows into products: 1 added, 1 updated.");
    app.shot(&root, "12-import-done");
    run_query(&mut app, "SELECT id, product, price FROM products ORDER BY id");
    let got: Vec<Vec<String>> = (0..4).map(|r| cells(&mut app, r, 3)).collect();
    assert_eq!(
        got,
        [["1", "Coffee", "3.25"], ["2", "Tea", "2.75"], ["3", "Cocoa dark", "5.5"], ["4", "Water", "1.25"]],
        "the table as the two files say"
    );
    close_notices(&mut app);

    // 13. MariaDB: a small database of the day's own, whose key comes from a sequence, exported
    // with mariadb-dump and imported into a new database through Import Database….
    let maria = db.server("mariadbnew").unwrap();
    let (source, made) = (unique("m4day_seq"), unique("m4day_new"));
    let _made = dbee_testkit::DropAtEnd::new(maria, [format!("DATABASE IF EXISTS `{source}`"), format!("DATABASE IF EXISTS `{made}`")]);
    dbee_testkit::mysql(
        maria,
        &format!(
            "CREATE DATABASE `{source}`; CREATE SEQUENCE `{source}`.seq START WITH 100; \
             CREATE TABLE `{source}`.numbered (id INT NOT NULL DEFAULT nextval(`{source}`.seq) PRIMARY KEY, v VARCHAR(8)); \
             INSERT INTO `{source}`.numbered (v) VALUES ('a'), ('b');"
        ),
    )
    .unwrap();
    // Without a database, so that the tree lists every database of the server.
    close_all(&mut app);
    open(&mut app, db, maria, "");
    menu(&mut app, "File", "database.export");
    app.until("the database export's dialog", |app| app.tag("dialog-file").is_some());
    app.click("dialog-database");
    app.until("DATABASE's list", |app| app.tag("dialog-database-0").is_some());
    let mine = (0..512).find(|i| app.tag(&format!("dialog-database-{i}")).is_some_and(|t| t["value"] == json!(source))).expect("the source listed");
    app.click(&format!("dialog-database-{mine}"));
    app.until("the tool found", |app| app.tag("dialog-tool").is_some_and(|t| t["value"]["state"] == "found"));
    export_to(&mut app, "dialog-file", &out("numbered.sql"));
    assert_eq!(notice(&mut app, DUMP_WAIT), format!("Exported {source} to numbered.sql."));
    close_notices(&mut app);
    menu(&mut app, "File", "database.import");
    app.until("the import dialog", |app| app.tag("dialog-file").is_some());
    app.replace("dialog-file", &out("numbered.sql").display().to_string());
    app.until("the file read", |app| app.tag("dialog-file-facts").is_some_and(|t| t["value"] != "reading"));
    app.click("dialog-into-new");
    app.until("NAME", |app| app.tag("dialog-name").is_some());
    app.replace("dialog-name", &made);
    app.until("IMPORT on", |app| app.tag("dialog-ok").is_some_and(|t| t.get("enabled").is_none()));
    app.shot(&root, "13-mariadb-import-dialog");
    app.click("dialog-ok");
    assert_eq!(notice(&mut app, DUMP_WAIT), format!("Imported into the new database {made}."));
    assert_eq!(app.value("notice-warnings"), json!(["defaultsRepointed"]), "the default now reads the new database's sequence");
    app.until("the new database in the tree", |app| app.tag(&format!("tree-schema-{made}")).is_some());
    app.shot(&root, "13-mariadb-import-done");
    run_query(&mut app, &format!("SELECT id, v FROM `{made}`.numbered ORDER BY id"));
    let got: Vec<Vec<String>> = (0..2).map(|r| cells(&mut app, r, 2)).collect();
    assert_eq!(got, [["100", "a"], ["101", "b"]], "the file's rows, there");
}
