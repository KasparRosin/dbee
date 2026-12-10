//! CSV, JSON and JSON Lines both ways on one server of each engine and on SQLite: a table that
//! `table.export` wrote to a file comes back from `table.import` into an empty table of the same
//! definition, and from `schema.importNewTable` into a new table, cell for cell; each difference
//! is named in [`EXPECTED`] with the reason it is not a defect.

mod common;

use common::{Scratch, connected_to, kind_of, q, run, scratch_table};
use dbee_config::DbKind;
use dbee_testkit::{TestTarget, unique};
use serde_json::json;

/// The columns besides `id`, in table order.
const COLUMNS: [&str; 11] = ["name", "note", "raw", "doc", "amount", "at", "flag", "big", "dbl", "day", "words"];

/// The differences a round trip leaves, as `<target> <format> <copy|new> <column>: <ids>`, each a
/// limit of entry 90 of `docs/gaps.md`, grouped by its sentence there.
const EXPECTED: &[&str] = &[
    // "A JSON `null` in a JSON or JSON Lines file goes into a JSON column as SQL NULL. The export
    // writes SQL NULL and the JSON value `null` alike, so a JSON column holding the JSON value
    // `null` comes back from dbee's own export as NULL."
    "pgnew json copy doc: 5",
    "pgnew json new doc: 5",
    "pgnew jsonl copy doc: 5",
    "pgnew jsonl new doc: 5",
    "mysql80 json copy doc: 5",
    "mysql80 json new doc: 5",
    "mysql80 jsonl copy doc: 5",
    "mysql80 jsonl new doc: 5",
    "mariadbnew json copy doc: 5",
    "mariadbnew json new doc: 5",
    "mariadbnew jsonl copy doc: 5",
    "mariadbnew jsonl new doc: 5",
    "sqlite json copy doc: 5",
    "sqlite json new doc: 5",
    "sqlite jsonl copy doc: 5",
    "sqlite jsonl new doc: 5",
    // "In a new table, a column of bytes is text that holds them as the export wrote them:
    // `\x00ff` from PostgreSQL, `0x00FF` from MySQL and MariaDB, `X'00FF'` from SQLite." (On
    // PostgreSQL the comparison, by text, does not see it.)
    "mysql80 csv new raw: 1,3",
    "mysql80 json new raw: 1,3",
    "mysql80 jsonl new raw: 1,3",
    "mariadbnew csv new raw: 1,3",
    "mariadbnew json new raw: 1,3",
    "mariadbnew jsonl new raw: 1,3",
    "sqlite csv new raw: 1,3",
    "sqlite json new raw: 1,3",
    "sqlite jsonl new raw: 1,3",
    // "In a new table from CSV, a PostgreSQL `boolean` is text: the export writes it `t` / `f`,
    // and a new table's true/false column takes only `true` and `false`."
    "pgnew csv new flag: 1,2,4",
    // "In a new table from CSV, a JSON column is text that holds the JSON as written (from a JSON
    // or JSON Lines file it is a JSON column)." MySQL compares its JSON with text as a JSON string.
    "mysql80 csv new doc: 1,3,4,5",
];

/// The servers and the file of this test: one Postgres, MySQL, MariaDB and SQLite each.
fn one_per_engine() -> Vec<TestTarget> {
    common::engine_targets().into_iter().filter(|t| ["pgnew", "mysql80", "mariadbnew", "sqlite"].contains(&t.name().as_str())).collect()
}

/// The source table's column list: the export tests' awkward table (text, bytes, JSON, a decimal,
/// a time, a boolean) and a whole number, a double, a date and a text with the delimiter, quotes,
/// a tab and line ends; and its rows: NULL beside the empty string and a blank, empty bytes, the
/// numbers at their limits, a JSON string and the JSON value `null`.
fn source(t: &TestTarget) -> (&'static str, &'static str) {
    match kind_of(t) {
        DbKind::Postgres => (
            "id int PRIMARY KEY, name text, note varchar(20), raw bytea, doc jsonb, amount numeric(12,3), at timestamptz, flag boolean, \
             big bigint, dbl double precision, day date, words text",
            r#"(1, 'it''s', NULL, '\x00ff', '{"a": [1, "x\\y"], "b": {"c": null}}', 12.5, '2025-01-02 03:04:05+00', true, 9223372036854775807, 1.7976931348623157e308, '2025-01-02', 'a,b;c|d'),
               (2, '', 'back\slash', NULL, NULL, -0.001, NULL, false, -9223372036854775808, -2.2250738585072014e-308, '1000-01-01', E'line1\nline2'),
               (3, NULL, 'ünï "q"', '\x', '[]', NULL, NULL, NULL, NULL, NULL, NULL, '"quoted", and '' single'),
               (4, ' ', '', NULL, '"text"', 999999999.999, '1999-12-31 23:59:59.999+02', true, 0, 0.1, '9999-12-31', E'tab\there\r\nCRLF'),
               (5, NULL, NULL, NULL, 'null', NULL, NULL, NULL, NULL, NULL, NULL, NULL)"#,
        ),
        DbKind::MySql | DbKind::MariaDb => (
            "id INT PRIMARY KEY, name TEXT, note VARCHAR(20), raw VARBINARY(16), doc JSON, amount DECIMAL(12,3), at DATETIME(3), flag TINYINT(1), \
             big BIGINT, dbl DOUBLE, day DATE, words TEXT",
            r#"(1, 'it''s', NULL, 0x00FF, '{"a": [1, "x\\\\y"], "b": {"c": null}}', 12.5, '2025-01-02 03:04:05', 1, 9223372036854775807, 1.7976931348623157e308, '2025-01-02', 'a,b;c|d'),
               (2, '', 'back\\slash', NULL, NULL, -0.001, NULL, 0, -9223372036854775808, -2.2250738585072014e-308, '1000-01-01', 'line1\nline2'),
               (3, NULL, 'ünï "q"', X'', '[]', NULL, NULL, NULL, NULL, NULL, NULL, '"quoted", and '' single'),
               (4, ' ', '', NULL, '"text"', 999999999.999, '1999-12-31 23:59:59.999', 1, 0, 0.1, '9999-12-31', 'tab\there\r\nCRLF'),
               (5, NULL, NULL, NULL, 'null', NULL, NULL, NULL, NULL, NULL, NULL, NULL)"#,
        ),
        DbKind::Sqlite => (
            "id INTEGER PRIMARY KEY, name TEXT, note VARCHAR(20), raw BLOB, doc JSON, amount NUMERIC, at TEXT, flag INTEGER, \
             big INTEGER, dbl REAL, day DATE, words TEXT",
            r#"(1, 'it''s', NULL, X'00FF', '{"a": [1, "x\\y"], "b": {"c": null}}', 12.5, '2025-01-02 03:04:05', 1, 9223372036854775807, 1.7976931348623157e308, '2025-01-02', 'a,b;c|d'),
               (2, '', 'back\slash', NULL, NULL, -0.001, NULL, 0, -9223372036854775808, -2.2250738585072014e-308, '1000-01-01', 'line1' || char(10) || 'line2'),
               (3, NULL, 'ünï "q"', X'', '[]', NULL, NULL, NULL, NULL, NULL, NULL, '"quoted", and '' single'),
               (4, ' ', '', NULL, '"text"', 999999999.999, '1999-12-31 23:59:59.999', 1, 0, 0.1, '9999-12-31', 'tab' || char(9) || 'here' || char(13) || char(10) || 'CRLF'),
               (5, NULL, NULL, NULL, 'null', NULL, NULL, NULL, NULL, NULL, NULL, NULL)"#,
        ),
    }
}

/// SQL that is true when column `c` holds the same value in `s` (the source) and `d`: of the same
/// type in a table of the same definition (`same_type`), else as the engine compares the two
/// types (on PostgreSQL, which compares no two types, their text; on MySQL and MariaDB the bytes
/// of `raw`, which they will not compare with text). NULL equals NULL only.
fn same(t: &TestTarget, c: &str, same_type: bool) -> String {
    match kind_of(t) {
        DbKind::Postgres if same_type => format!("s.{c} IS NOT DISTINCT FROM d.{c}"),
        DbKind::Postgres => format!("CAST(s.{c} AS text) IS NOT DISTINCT FROM CAST(d.{c} AS text)"),
        DbKind::MySql | DbKind::MariaDb if c == "raw" => format!("HEX(s.{c}) <=> HEX(d.{c})"),
        DbKind::MySql | DbKind::MariaDb => format!("s.{c} <=> d.{c}"),
        DbKind::Sqlite => format!("s.{c} IS d.{c}"),
    }
}

/// SQL that shows the value `x` with its quotes, NULL as `NULL` (on MySQL and MariaDB also its
/// bytes in hex, and `raw`'s in hex only: the client will not print them as text).
fn shown(t: &TestTarget, x: &str) -> String {
    match kind_of(t) {
        DbKind::Postgres => format!("quote_nullable(CAST({x} AS text))"),
        DbKind::MySql | DbKind::MariaDb if x.ends_with(".raw") => format!("IF({x} IS NULL, 'NULL', CONCAT('0x', HEX({x})))"),
        DbKind::MySql | DbKind::MariaDb => format!("IF({x} IS NULL, 'NULL', CONCAT(QUOTE({x}), ' 0x', HEX({x})))"),
        DbKind::Sqlite => format!("quote({x})"),
    }
}

/// The cells of `table` that differ from the source's, as `<label> <column>: <ids>`, and what
/// each holds on both sides.
fn differences(t: &TestTarget, schema: &str, src: &str, table: &str, same_type: bool, label: &str) -> (Vec<String>, String) {
    let rows = q(t, &format!("SELECT count(*) FROM {schema}.{table}"));
    let mut found = Vec::new();
    if rows != "5" {
        found.push(format!("{label} rows: {rows}"));
    }
    let from = format!("FROM {schema}.{src} s LEFT JOIN {schema}.{table} d ON d.id = s.id");
    let ids: Vec<String> = COLUMNS.iter().map(|c| format!("SELECT '{c}', s.id {from} WHERE NOT ({})", same(t, c, same_type))).collect();
    let ids = q(t, &format!("{} ORDER BY 1, 2", ids.join(" UNION ALL ")));
    let mut shown_all = String::new();
    for c in COLUMNS {
        let of: Vec<&str> = ids.lines().filter_map(|l| l.split_once('|')).filter(|(col, _)| *col == c).map(|(_, id)| id).collect();
        if of.is_empty() {
            continue;
        }
        found.push(format!("{label} {c}: {}", of.join(",")));
        let values = q(
            t,
            &format!(
                "SELECT s.id, {}, {} {from} WHERE NOT ({}) ORDER BY s.id",
                shown(t, &format!("s.{c}")),
                shown(t, &format!("d.{c}")),
                same(t, c, same_type)
            ),
        );
        shown_all.push_str(&format!("\n{label} {c} (id|source|imported):\n{values}"));
    }
    (found, shown_all)
}

/// Each format exported from the source table and imported back into an empty table of its
/// definition (`table.import`) and into a new table (`schema.importNewTable`): every cell is the
/// source's, except the differences [`EXPECTED`] names.
#[test]
fn csv_json_and_json_lines_go_both_ways_on_each_engine() {
    dbee_testkit::require_testdb!();
    let (mut found, mut shown_all) = (Vec::new(), String::new());
    for t in one_per_engine() {
        let name = t.name();
        let schema = t.schema("scratch");
        let (ddl, rows) = source(&t);
        let src = unique("rt_src");
        let _src = scratch_table(&t, &src, &format!("CREATE TABLE {{t}} ({ddl})"));
        q(&t, &format!("INSERT INTO {schema}.{src} VALUES {rows}"));
        // The empty tables, made before the session connects so its catalog has them.
        let formats = ["csv", "json", "jsonl"];
        let copies: Vec<String> = formats.iter().map(|f| unique(&format!("rt_{f}"))).collect();
        let _copies: Vec<Scratch<'_>> = copies.iter().map(|c| scratch_table(&t, c, &format!("CREATE TABLE {{t}} ({ddl})"))).collect();
        let mut s = connected_to(&t);
        let dir = dbee_testkit::temp_home(None, None);
        for (format, copy) in formats.iter().zip(&copies) {
            let path = dir.home.join(format!("rows.{format}"));
            let done = run(&mut s, "table.export", json!({ "schema": schema, "table": src, "path": path, "format": format }));
            assert_eq!(done["rows"], json!(5), "{name} {format}: {done}");
            // An import the engine refuses is listed with its code and message, its table not compared.
            let into = [
                ("copy", copy.clone(), "table.import", json!({ "schema": schema, "table": copy, "path": path, "sameKey": "stop" })),
                ("new", unique(&format!("rt_new_{format}")), "schema.importNewTable", json!({ "schema": schema, "path": path })),
            ];
            for (kind, table, command, mut params) in into {
                let label = format!("{name} {format} {kind}");
                let _new = (kind == "new").then(|| Scratch(&t, vec![format!("TABLE IF EXISTS {schema}.{table}")]));
                if kind == "new" {
                    params["table"] = json!(table);
                }
                match s.run_blocking(command, params, common::T) {
                    Ok(done) if done["inserted"] == json!(5) => {
                        let (f, v) = differences(&t, schema, &src, &table, kind == "copy", &label);
                        found.extend(f);
                        shown_all.push_str(&v);
                    }
                    Ok(done) => found.push(format!("{label}: {done}")),
                    Err(e) => found.push(format!("{label}: refused: {} {e}", e.code())),
                }
            }
        }
    }
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    assert_eq!(
        sorted(found.clone()),
        sorted(EXPECTED.iter().map(|e| (*e).to_owned()).collect()),
        "the differences:\n{}\n{shown_all}",
        found.join("\n")
    );
}
