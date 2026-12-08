//! The statements a file import runs, per dialect: what they say, and that no value or name
//! reaches them but as one literal or one quoted name.

use dbee_core::formats::convert::ReadAs;
use dbee_core::formats::infer::{ColumnGuess, Infer, Kind};
use dbee_core::formats::read::RawValue;
use dbee_core::{ColumnInfo, Generated, TableRef, TypeClass};
use dbee_sql::ddl::{NewColumn, column_info, create_table, is_choice, key_fits, name_key, preview_create_new, suggest, type_choices};
use dbee_sql::insert::{
    ImportSqlError, PREVIEW_SEQ, insert_rows, preselect_keys, preview_create, preview_drop, preview_insert, preview_select, seq_name,
    sequence_catch_up, update_rows,
};
use dbee_sql::lexer::tokenize;
use dbee_sql::{Dialect, SqlError, TokenKind};
use proptest::prelude::*;

fn col(name: &str, type_sql: &str, class: TypeClass) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        type_sql: type_sql.into(),
        base_type: type_sql.into(),
        class,
        not_null: false,
        has_default: false,
        generated: Generated::No,
        hidden: false,
        type_label: String::new(),
        operators: dbee_core::Operators::Unnamed,
    }
}

fn id() -> ColumnInfo {
    col("id", "integer", TypeClass::Number)
}

fn note() -> ColumnInfo {
    col("note", "text", TypeClass::Text)
}

fn t() -> TableRef {
    TableRef { schema: "shop".into(), name: "prices".into() }
}

fn row(values: &[Option<&str>]) -> Vec<Option<String>> {
    values.iter().map(|v| v.map(str::to_owned)).collect()
}

#[test]
fn insert_batch_per_dialect() {
    let (i, n) = (id(), note());
    let rows = vec![row(&[Some("1"), Some("it's")]), row(&[Some("2"), None])];
    let got = |d| insert_rows(d, &t(), &[&i, &n], &rows).unwrap();
    assert_eq!(
        got(Dialect::Postgres),
        r#"INSERT INTO "shop"."prices" ("id", "note") VALUES (CAST('1' AS integer), CAST('it''s' AS text)), (CAST('2' AS integer), CAST(NULL AS text))"#
    );
    assert_eq!(got(Dialect::MySql), "INSERT INTO `shop`.`prices` (`id`, `note`) VALUES ('1', 'it''s'), ('2', NULL)");
    assert_eq!(got(Dialect::Sqlite), r#"INSERT INTO "shop"."prices" ("id", "note") VALUES (1, 'it''s'), (2, NULL)"#);
    assert_eq!(insert_rows(Dialect::Sqlite, &t(), &[&i, &n], &[]), Err(ImportSqlError::Empty));
    assert_eq!(insert_rows(Dialect::Sqlite, &t(), &[&i, &n], &[row(&[Some("1")])]), Err(ImportSqlError::Width { row: 0 }));
    let computed = ColumnInfo { generated: Generated::Expression, ..note() };
    assert_eq!(insert_rows(Dialect::MySql, &t(), &[&i, &computed], &rows), Err(ImportSqlError::Generated("note".into())));
}

#[test]
fn insert_overriding_system_value_for_identity_always() {
    let always = ColumnInfo { generated: Generated::Identity, ..id() };
    let n = note();
    let rows = vec![row(&[Some("7"), Some("x")])];
    let pg = insert_rows(Dialect::Postgres, &t(), &[&always, &n], &rows).unwrap();
    assert!(pg.starts_with(r#"INSERT INTO "shop"."prices" ("id", "note") OVERRIDING SYSTEM VALUE VALUES ("#), "{pg}");
    let plain = insert_rows(Dialect::Postgres, &t(), &[&id(), &n], &rows).unwrap();
    assert!(!plain.contains("OVERRIDING"), "{plain}");
}

#[test]
fn preselect_keys_per_dialect() {
    let i = id();
    let keys = vec![row(&[Some("1")]), row(&[Some("5")])];
    let got = |d| preselect_keys(d, &t(), &[&i], &keys).unwrap();
    assert_eq!(
        got(Dialect::Postgres),
        r#"SELECT dbee_v."dbee_n", dbee_t."id" FROM (VALUES (0, CAST('1' AS integer)), (1, CAST('5' AS integer))) AS dbee_v ("dbee_n", "id") JOIN "shop"."prices" AS dbee_t ON dbee_t."id" = dbee_v."id" ORDER BY dbee_v."dbee_n" FOR UPDATE OF dbee_t"#
    );
    assert_eq!(
        got(Dialect::MySql),
        "SELECT dbee_v.`dbee_n`, dbee_t.`id` FROM (SELECT 0 AS `dbee_n`, 1 AS `id` UNION ALL SELECT 1, 5) AS dbee_v JOIN `shop`.`prices` AS dbee_t ON dbee_t.`id` = dbee_v.`id` ORDER BY dbee_v.`dbee_n` FOR UPDATE"
    );
    assert_eq!(
        got(Dialect::Sqlite),
        r#"SELECT dbee_v."dbee_n", dbee_t."id" FROM (SELECT column1 AS "dbee_n", column2 AS "id" FROM (VALUES (0, 1), (1, 5))) AS dbee_v JOIN "shop"."prices" AS dbee_t ON dbee_t."id" = dbee_v."id" ORDER BY dbee_v."dbee_n""#
    );
}

#[test]
fn update_from_values_postgres_sqlite() {
    let (i, n) = (id(), note());
    let rows = vec![row(&[Some("1"), Some("a")]), row(&[Some("2"), None])];
    assert_eq!(
        update_rows(Dialect::Postgres, &t(), &[&i], &[&n], &rows).unwrap().unwrap(),
        r#"UPDATE "shop"."prices" AS dbee_t SET "note" = dbee_v."note" FROM (VALUES (CAST('1' AS integer), CAST('a' AS text)), (CAST('2' AS integer), CAST(NULL AS text))) AS dbee_v ("id", "note") WHERE dbee_t."id" = dbee_v."id""#
    );
    assert_eq!(
        update_rows(Dialect::Sqlite, &t(), &[&i], &[&n], &rows).unwrap().unwrap(),
        r#"UPDATE "shop"."prices" AS dbee_t SET "note" = dbee_v."note" FROM (SELECT column1 AS "id", column2 AS "note" FROM (VALUES (1, 'a'), (2, NULL))) AS dbee_v WHERE dbee_t."id" = dbee_v."id""#
    );
    // Only the key has a source: nothing to update.
    assert_eq!(update_rows(Dialect::Postgres, &t(), &[&i], &[], &[row(&[Some("1")])]), Ok(None));
}

#[test]
fn update_join_union_mysql() {
    let (i, n) = (id(), note());
    let rows = vec![row(&[Some("1"), Some("a")]), row(&[Some("2"), None])];
    assert_eq!(
        update_rows(Dialect::MySql, &t(), &[&i], &[&n], &rows).unwrap().unwrap(),
        "UPDATE `shop`.`prices` AS dbee_t JOIN (SELECT 1 AS `id`, 'a' AS `note` UNION ALL SELECT 2, NULL) AS dbee_v ON dbee_t.`id` = dbee_v.`id` SET dbee_t.`note` = dbee_v.`note`"
    );
}

/// On MySQL and MariaDB a number column compared with a string compares both as doubles, which
/// calls 1400000000000000001 and 1400000000000000002 equal: a number key goes into the batch's
/// rows as an exact number (an exponent written out), on an exact type a value that is not a
/// number is refused, and a float column's key stays a literal (it is compared as a double anyway).
#[test]
fn mysql_number_keys_are_exact_numbers() {
    let big = col("id", "bigint", TypeClass::Number);
    let wide = col("id", "decimal(30,0)", TypeClass::Number);
    let float = col("id", "double", TypeClass::Number);
    let keys = |v: &[&str]| v.iter().map(|k| row(&[Some(k)])).collect::<Vec<_>>();
    let got = |c: &ColumnInfo, v: &[&str]| preselect_keys(Dialect::MySql, &t(), &[c], &keys(v));
    let sql = got(&big, &["1400000000000000002", "+7", "-12", "1.5e3", "25e-1", "007"]).unwrap();
    assert!(sql.contains("SELECT 0 AS `dbee_n`, 1400000000000000002 AS `id` UNION ALL SELECT 1, 7 UNION ALL SELECT 2, -12 UNION ALL SELECT 3, 1500 UNION ALL SELECT 4, 2.5 UNION ALL SELECT 5, 7)"), "{sql}");
    let sql = got(&wide, &["123456789012345678901234567891"]).unwrap();
    assert!(sql.contains("123456789012345678901234567891 AS `id`"), "{sql}");
    for bad in ["NaN", "inf", "1e999", "x"] {
        assert!(matches!(got(&big, &[bad]), Err(ImportSqlError::Cell { row: 0, .. })), "{bad}: {:?}", got(&big, &[bad]));
    }
    let sql = got(&float, &["1e300"]).unwrap();
    assert!(sql.contains("'1e300' AS `id`"), "{sql}");
    let update = update_rows(Dialect::MySql, &t(), &[&big], &[&note()], &[row(&[Some("1400000000000000002"), Some("a")])]).unwrap().unwrap();
    assert!(update.contains("SELECT 1400000000000000002 AS `id`, 'a' AS `note`"), "{update}");
}

#[test]
fn temp_table_forms() {
    let (i, n) = (id(), note());
    assert_eq!(
        preview_create(Dialect::Postgres, &t(), &[&i, &n], PREVIEW_SEQ).unwrap(),
        vec![
            r#"DROP TABLE IF EXISTS pg_temp."dbee_preview""#.to_string(),
            r#"CREATE TEMPORARY TABLE "dbee_preview" AS SELECT 0 AS "dbee_seq", dbee_t."id", dbee_t."note" FROM "shop"."prices" AS dbee_t WHERE 1 = 0"#.to_string(),
        ]
    );
    assert_eq!(
        preview_create(Dialect::MySql, &t(), &[&i, &n], PREVIEW_SEQ).unwrap(),
        vec![
            "DROP TEMPORARY TABLE IF EXISTS `shop`.`dbee_preview`".to_string(),
            "CREATE TEMPORARY TABLE `shop`.`dbee_preview` AS SELECT 0 AS `dbee_seq`, dbee_t.`id`, dbee_t.`note` FROM `shop`.`prices` AS dbee_t WHERE 1 = 0 UNION ALL SELECT NULL, NULL, NULL FROM DUAL WHERE 1 = 0".to_string(),
        ]
    );
    assert_eq!(
        preview_create(Dialect::Sqlite, &t(), &[&i], PREVIEW_SEQ).unwrap()[1],
        r#"CREATE TEMP TABLE "dbee_preview" AS SELECT 0 AS "dbee_seq", dbee_t."id" FROM "shop"."prices" AS dbee_t WHERE 1 = 0"#
    );
    assert_eq!(
        preview_insert(Dialect::Sqlite, "main", PREVIEW_SEQ, 3, &[&i, &n], &row(&[Some("1"), None])).unwrap(),
        r#"INSERT INTO temp."dbee_preview" ("dbee_seq", "id", "note") VALUES (3, 1, NULL)"#
    );
    assert_eq!(
        preview_insert(Dialect::Postgres, "shop", PREVIEW_SEQ, 0, &[&n], &row(&[Some("x")])).unwrap(),
        r#"INSERT INTO pg_temp."dbee_preview" ("dbee_seq", "note") VALUES (0, CAST('x' AS text))"#
    );
    assert_eq!(
        preview_select(Dialect::MySql, "shop", PREVIEW_SEQ, &[&i, &n]).unwrap(),
        "SELECT `id`, `note` FROM `shop`.`dbee_preview` ORDER BY `dbee_seq`"
    );
    assert_eq!(preview_drop(Dialect::Sqlite, "main").unwrap(), r#"DROP TABLE IF EXISTS temp."dbee_preview""#);
}

#[test]
fn sequences_catch_up_only_on_postgres() {
    let i = id();
    let pg = sequence_catch_up(Dialect::Postgres, &t(), &i).unwrap().unwrap();
    assert!(pg.contains(r#"pg_catalog.pg_get_serial_sequence('"shop"."prices"', 'id')"#), "{pg}");
    assert!(pg.contains(r#"pg_catalog.max("id")"#), "{pg}");
    assert_eq!(sequence_catch_up(Dialect::MySql, &t(), &i), Ok(None));
    assert_eq!(sequence_catch_up(Dialect::Sqlite, &t(), &i), Ok(None));
}

fn nc(name: &str, type_sql: &str, key: bool) -> NewColumn {
    NewColumn { name: name.into(), type_sql: type_sql.into(), key }
}

#[test]
fn create_table_with_added_id_per_dialect() {
    let cols = [nc("product", "text", false)];
    assert_eq!(
        create_table(Dialect::Postgres, &t(), &cols, Some("id")).unwrap(),
        r#"CREATE TABLE "shop"."prices" ("id" bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, "product" text)"#
    );
    assert_eq!(
        create_table(Dialect::MySql, &t(), &[nc("product", "VARCHAR(40)", false)], Some("id")).unwrap(),
        "CREATE TABLE `shop`.`prices` (`id` BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, `product` VARCHAR(40))"
    );
    assert_eq!(
        create_table(Dialect::Sqlite, &t(), &[nc("product", "TEXT", false)], Some("id")).unwrap(),
        r#"CREATE TABLE "shop"."prices" ("id" INTEGER PRIMARY KEY, "product" TEXT)"#
    );
    assert_eq!(
        create_table(Dialect::Sqlite, &t(), &[nc("code", "TEXT", true), nc("n", "INTEGER", false)], None).unwrap(),
        r#"CREATE TABLE "shop"."prices" ("code" TEXT NOT NULL, "n" INTEGER, PRIMARY KEY ("code"))"#
    );
    // A type is one of the choices, never text written into the statement as it came.
    assert_eq!(
        create_table(Dialect::Postgres, &t(), &[nc("x", "text); DROP TABLE t; --", false)], None),
        Err(ImportSqlError::Type("text); DROP TABLE t; --".into()))
    );
    assert!(is_choice(Dialect::MySql, "VARCHAR(768)") && is_choice(Dialect::MySql, "decimal(12,2)"));
    assert!(!is_choice(Dialect::MySql, "VARCHAR(0)") && !is_choice(Dialect::MySql, "DECIMAL(66,2)") && !is_choice(Dialect::MySql, "VARCHAR(+5)"));
    assert!(!is_choice(Dialect::Postgres, "VARCHAR(5)"));
}

#[test]
fn hostile_names_quoted_nul_refused() {
    let evil = col("a\"b`c; DROP TABLE x; --", "text", TypeClass::Text);
    let table = TableRef { schema: "s\"`".into(), name: "t\"`".into() };
    let rows = vec![row(&[Some("v")])];
    assert_eq!(
        insert_rows(Dialect::Postgres, &table, &[&evil], &rows).unwrap(),
        r#"INSERT INTO "s""`"."t""`" ("a""b`c; DROP TABLE x; --") VALUES (CAST('v' AS text))"#
    );
    assert_eq!(
        insert_rows(Dialect::MySql, &table, &[&evil], &rows).unwrap(),
        "INSERT INTO `s\"```.`t\"``` (`a\"b``c; DROP TABLE x; --`) VALUES ('v')"
    );
    let nul = col("a\0b", "text", TypeClass::Text);
    for d in Dialect::ALL {
        assert_eq!(insert_rows(d, &t(), &[&nul], &rows), Err(ImportSqlError::Name(SqlError::Nul)), "{d:?}");
        assert_eq!(create_table(d, &t(), &[nc("a\0", "TEXT", false)], None).map(|_| ()).unwrap_err(), ImportSqlError::Name(SqlError::Nul));
    }
    // A NUL in a value: Postgres cannot hold it, so the cell is named.
    assert_eq!(
        insert_rows(Dialect::Postgres, &t(), &[&note()], &[row(&[Some("ok")]), row(&[Some("a\0")])]),
        Err(ImportSqlError::Cell { row: 1, column: "note".into(), error: SqlError::Nul })
    );
}

fn guess(kind: Kind, max_chars: usize) -> ColumnGuess {
    ColumnGuess { kind, max_chars, values: 1, nulls: 0, digits: Default::default() }
}

/// Times with a zone: PostgreSQL keeps the instant in `timestamptz` (`timestamp` drops the zone);
/// MySQL's DATETIME and SQLite's DATETIME take them as before.
#[test]
fn times_with_a_zone_are_suggested_a_type_that_keeps_it() {
    let cols = [(guess(Kind::TimestampZone, 25), false)];
    assert_eq!(suggest(Dialect::Postgres, &cols, true), ["timestamptz"]);
    assert_eq!(suggest(Dialect::MySql, &cols, true), ["DATETIME(6)"]);
    assert_eq!(suggest(Dialect::Sqlite, &cols, true), ["DATETIME"]);
}

#[test]
fn suggested_types_per_engine() {
    let cols = [
        (guess(Kind::Integer, 3), false),
        (guess(Kind::Decimal, 5), false),
        (guess(Kind::Bool, 4), false),
        (guess(Kind::Timestamp, 19), false),
        (guess(Kind::Json, 9), false),
        (guess(Kind::Text, 12), false),
    ];
    assert_eq!(suggest(Dialect::Postgres, &cols, true), ["bigint", "numeric", "boolean", "timestamp", "jsonb", "text"]);
    assert_eq!(suggest(Dialect::MySql, &cols, true), ["BIGINT", "DECIMAL(65,30)", "TINYINT(1)", "DATETIME(6)", "JSON", "VARCHAR(12)"]);
    // SQLite's JSON_TEXT: TEXT affinity, and its driver reads a column declared so as JSON, so a
    // JSON file's strings go into it as JSON strings.
    assert_eq!(suggest(Dialect::Sqlite, &cols, true), ["INTEGER", "NUMERIC", "BOOLEAN", "DATETIME", "JSON_TEXT", "TEXT"]);
    assert_eq!(column_info(Dialect::Sqlite, &nc("doc", "JSON_TEXT", false)).class, TypeClass::Json);
    for (d, types) in [
        (Dialect::Postgres, suggest(Dialect::Postgres, &cols, true)),
        (Dialect::MySql, suggest(Dialect::MySql, &cols, true)),
        (Dialect::Sqlite, suggest(Dialect::Sqlite, &cols, true)),
    ] {
        assert!(types.iter().all(|t| is_choice(d, t)), "{d:?} {types:?}");
    }
}

/// The types suggested on PostgreSQL, MySQL and SQLite for a CSV column of `values`.
fn suggested_for(values: &[&str]) -> [String; 3] {
    let mut infer = Infer::new(ReadAs::default());
    for v in values {
        infer.add(&RawValue::Text((*v).to_owned()));
    }
    let cols = [(infer.guess(), false)];
    [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite].map(|d| suggest(d, &cols, true).concat())
}

/// A number column gets the engine's exact type only when no value is written with an exponent
/// and the type holds every value as written; else the engine's double when a double holds them;
/// else text. MySQL's `DECIMAL(65,30)` would refuse `1.7976931348623157e308` and round
/// `1.5e-35` to 0; SQLite's `NUMERIC` keeps what a double keeps. MySQL's and MariaDB's `DOUBLE`
/// refuses `NaN` and `Infinity`, which PostgreSQL's double takes and SQLite keeps as text.
#[test]
fn numbers_the_exact_type_would_not_keep_are_suggested_a_double_or_text() {
    for (values, want) in [
        (&["1.5", "NaN"][..], ["double precision", "VARCHAR(3)", "REAL"]),
        (&["Infinity", "-Infinity", "2"], ["double precision", "VARCHAR(9)", "REAL"]),
        (&["12.5", "-0.001"][..], ["numeric", "DECIMAL(65,30)", "NUMERIC"]),
        (&["1.7976931348623157e308", "-2.2250738585072014e-308", "0.1"], ["double precision", "DOUBLE", "REAL"]),
        (&["1.5e-35"], ["double precision", "DOUBLE", "REAL"]),
        (&["0.000000000000000000000000000000000015"], ["numeric", "DOUBLE", "NUMERIC"]),
        (&["99999999999999999999"], ["numeric", "DECIMAL(65,30)", "TEXT"]),
        (&["123456789012345678901234567890123456"], ["numeric", "VARCHAR(36)", "TEXT"]),
        (&["1.2345678901234567890e5"], ["text", "VARCHAR(23)", "TEXT"]),
        (&["1e400"], ["text", "VARCHAR(5)", "TEXT"]),
    ] {
        assert_eq!(suggested_for(values), want, "{values:?}");
    }
}

#[test]
fn mysql_row_budget_turns_widest_varchar_to_text() {
    // 4·n + 2 each: 3 × 6,002 + 16,002 + 40,002 = 74,010 > 65,000; the widest goes first.
    let cols = [
        (guess(Kind::Text, 1500), false),
        (guess(Kind::Text, 4000), false),
        (guess(Kind::Text, 1500), false),
        (guess(Kind::Text, 10_000), false),
        (guess(Kind::Text, 1500), false),
    ];
    assert_eq!(suggest(Dialect::MySql, &cols, true), ["VARCHAR(1500)", "VARCHAR(4000)", "VARCHAR(1500)", "TEXT", "VARCHAR(1500)"]);
    // Many columns: as many as needed, widest first, a key never.
    let many: Vec<(ColumnGuess, bool)> = (0..40).map(|i| (guess(Kind::Text, 500 + i), i == 39)).collect();
    let types = suggest(Dialect::MySql, &many, true);
    assert_eq!(types[39], "VARCHAR(539)");
    let total: usize =
        types.iter().map(|t| t.strip_prefix("VARCHAR(").and_then(|n| n.strip_suffix(')')).map_or(12, |n| n.parse::<usize>().unwrap() * 4 + 2)).sum();
    assert!(total <= 65_000, "{total}");
    let first_text = types.iter().position(|t| t == "TEXT").unwrap();
    assert!(types[..first_text].iter().all(|t| t.starts_with("VARCHAR")), "the narrowest stay: {types:?}");
}

#[test]
fn mysql_key_varchar_capped_at_768() {
    assert_eq!(suggest(Dialect::MySql, &[(guess(Kind::Text, 300), true)], true), ["VARCHAR(300)"]);
    assert_eq!(suggest(Dialect::MySql, &[(guess(Kind::Text, 2000), true)], true), ["VARCHAR(768)"]);
    // Values of only the part of the file a scan read: no text column is sized from them.
    assert_eq!(suggest(Dialect::MySql, &[(guess(Kind::Text, 5), true), (guess(Kind::Text, 5), false)], false), ["VARCHAR(768)", "TEXT"]);
    assert_eq!(suggest(Dialect::Postgres, &[(guess(Kind::Text, 5), false)], false), ["text"]);
    assert!(key_fits(Dialect::MySql, &guess(Kind::Text, 768)));
    assert!(!key_fits(Dialect::MySql, &guess(Kind::Text, 769)), "longer key values suggest the added id");
    assert!(key_fits(Dialect::Postgres, &guess(Kind::Text, 5000)) && key_fits(Dialect::MySql, &guess(Kind::Integer, 5000)));
}

/// Every string token of `sql` that is not a name, in order.
fn literals(d: Dialect, sql: &str) -> Vec<String> {
    tokenize(d, sql).iter().filter(|t| t.kind == TokenKind::String).map(|t| sql[t.range.clone()].to_owned()).collect()
}

proptest! {
    /// Whatever a file holds, each value is one literal of the statement, the statement is one
    /// statement, and a NUL is refused where the engine cannot hold it.
    #[test]
    fn hostile_values_stay_one_literal_each(values in proptest::collection::vec(".*", 1..6), key in ".*") {
        let (i, n) = (col("k", "text", TypeClass::Text), note());
        let rows: Vec<Vec<Option<String>>> = values.iter().map(|v| vec![Some(key.clone()), Some(v.clone())]).collect();
        for d in Dialect::ALL {
            let has_nul = values.iter().any(|v| v.contains('\0')) || key.contains('\0');
            for sql in [insert_rows(d, &t(), &[&i, &n], &rows).map(Some), update_rows(d, &t(), &[&i], &[&n], &rows)] {
                match sql {
                    Err(e) => prop_assert!(has_nul && !d.statement_may_hold_nul() && matches!(e, ImportSqlError::Cell { error: SqlError::Nul, .. }), "{d:?} {e:?}"),
                    Ok(None) => prop_assert!(false, "no statement"),
                    Ok(Some(sql)) => {
                        prop_assert_eq!(d.misplaced_nul(&sql), None);
                        prop_assert_eq!(literals(d, &sql).len(), 2 * rows.len(), "{:?}: {}", d, sql);
                        prop_assert!(!tokenize(d, &sql).iter().any(|t| t.kind == TokenKind::Semicolon), "{:?}: {}", d, sql);
                    }
                }
            }
        }
    }
}

/// The quoted names of `sql`, unquoted, in order.
fn quoted_names(d: Dialect, sql: &str) -> Vec<String> {
    tokenize(d, sql)
        .iter()
        .filter(|t| t.kind == TokenKind::QuotedIdent)
        .map(|t| {
            let q = &sql[t.range.clone()];
            let quote = if d == Dialect::MySql { "`" } else { "\"" };
            q[1..q.len() - 1].replace(&quote.repeat(2), quote)
        })
        .collect()
}

#[test]
fn the_preview_order_column_meets_no_column_name() {
    assert_eq!(seq_name(Dialect::Postgres, &["a", "b"]), PREVIEW_SEQ);
    assert_eq!(seq_name(Dialect::Postgres, &["dbee_seq"]), "dbee_seq_1");
    assert_eq!(seq_name(Dialect::Postgres, &["DBEE_SEQ"]), PREVIEW_SEQ, "Postgres keeps case");
    assert_eq!(seq_name(Dialect::MySql, &["DBEE_SEQ", "dbee_seq_1"]), "dbee_seq_2");
    let c = col("dbee_seq", "text", TypeClass::Text);
    let seq = seq_name(Dialect::Sqlite, &["dbee_seq"]);
    let made = preview_create(Dialect::Sqlite, &t(), &[&c], &seq).unwrap();
    assert!(made[1].starts_with(r#"CREATE TEMP TABLE "dbee_preview" AS SELECT 0 AS "dbee_seq_1", dbee_t."dbee_seq""#), "{made:?}");
    assert_eq!(
        preview_insert(Dialect::Sqlite, "main", &seq, 4, &[&c], &[Some("v".into())]).unwrap(),
        r#"INSERT INTO temp."dbee_preview" ("dbee_seq_1", "dbee_seq") VALUES (4, 'v')"#
    );
    assert_eq!(preview_select(Dialect::Sqlite, "main", &seq, &[&c]).unwrap(), r#"SELECT "dbee_seq" FROM temp."dbee_preview" ORDER BY "dbee_seq_1""#);
}

#[test]
fn a_new_preview_table_has_the_chosen_types_and_no_key() {
    let cols = [nc("id", "bigint", true), nc("Nimi", "text", false)];
    assert_eq!(
        preview_create_new(Dialect::Postgres, "public", &cols, PREVIEW_SEQ).unwrap(),
        [
            r#"DROP TABLE IF EXISTS pg_temp."dbee_preview""#.to_owned(),
            r#"CREATE TEMPORARY TABLE "dbee_preview" ("dbee_seq" bigint, "id" bigint, "Nimi" text)"#.to_owned()
        ]
    );
    assert_eq!(
        preview_create_new(Dialect::MySql, "shop", &[nc("v", "VARCHAR(12)", false)], PREVIEW_SEQ).unwrap()[1],
        "CREATE TEMPORARY TABLE `shop`.`dbee_preview` (`dbee_seq` BIGINT, `v` VARCHAR(12))"
    );
    assert_eq!(preview_create_new(Dialect::Sqlite, "main", &[nc("v", "no such", false)], PREVIEW_SEQ), Err(ImportSqlError::Type("no such".into())));
}

#[test]
fn each_type_choice_has_the_class_its_driver_gives_it() {
    let class = |d, ty: &str| column_info(d, &nc("c", ty, false)).class;
    assert_eq!(class(Dialect::Postgres, "bigint"), TypeClass::Number);
    assert_eq!(class(Dialect::Postgres, "timestamptz"), TypeClass::DateTime);
    assert_eq!(class(Dialect::Postgres, "boolean"), TypeClass::Bool);
    assert_eq!(class(Dialect::MySql, "TINYINT(1)"), TypeClass::Bool);
    assert_eq!(class(Dialect::MySql, "VARCHAR(30)"), TypeClass::Text);
    assert_eq!(class(Dialect::MySql, "DECIMAL(12,2)"), TypeClass::Number);
    assert_eq!(class(Dialect::Sqlite, "DATE"), TypeClass::DateTime);
    assert_eq!(class(Dialect::Sqlite, "BOOLEAN"), TypeClass::Bool);
    assert_eq!(class(Dialect::Sqlite, "BLOB"), TypeClass::Binary);
    for d in Dialect::ALL {
        assert!(type_choices(d).iter().all(|ty| class(d, ty) != TypeClass::Other), "{d:?}");
    }
}

#[test]
fn names_are_compared_as_the_server_compares_them() {
    assert_ne!(name_key(Dialect::Postgres, "Id"), name_key(Dialect::Postgres, "id"));
    assert_eq!(name_key(Dialect::MySql, "Id"), name_key(Dialect::MySql, "id"));
    assert_eq!(name_key(Dialect::MySql, "ÄRI"), name_key(Dialect::MySql, "äri"));
    assert_eq!(name_key(Dialect::Sqlite, "Id"), name_key(Dialect::Sqlite, "iD"));
    assert_ne!(name_key(Dialect::Sqlite, "Ä"), name_key(Dialect::Sqlite, "ä"), "SQLite folds ASCII letters only");
    // Postgres keeps the first 63 bytes of a name.
    let long = "n".repeat(70);
    assert_eq!(name_key(Dialect::Postgres, &long), name_key(Dialect::Postgres, &format!("{}x", "n".repeat(63))));
}

proptest! {
    /// Whatever the user types as the table's and the columns' names, and whichever choice of type,
    /// the `CREATE TABLE` is one statement whose quoted names are exactly those names; a NUL is
    /// refused, and a type that is not a choice is refused.
    #[test]
    fn hostile_new_table_names_and_types_stay_names(
        table in ".*",
        names in proptest::collection::vec(".*", 1..6),
        picks in proptest::collection::vec(0usize..64, 6),
        key in 0usize..6,
        add_id in any::<bool>(),
        bad_type in ".*",
    ) {
        for d in Dialect::ALL {
            let choices = type_choices(d);
            let cols: Vec<NewColumn> = names
                .iter()
                .enumerate()
                .map(|(i, n)| nc(n, choices[picks[i] % choices.len()], i == key % names.len()))
                .collect();
            let target = TableRef { schema: "s".into(), name: table.clone() };
            let has_nul = table.contains('\0') || names.iter().any(|n| n.contains('\0'));
            match create_table(d, &target, &cols, add_id.then_some("id")) {
                Err(e) => prop_assert!(has_nul && e == ImportSqlError::Name(SqlError::Nul), "{:?} {:?}", d, e),
                Ok(sql) => {
                    prop_assert!(!has_nul);
                    prop_assert_eq!(d.misplaced_nul(&sql), None);
                    prop_assert!(!tokenize(d, &sql).iter().any(|t| t.kind == TokenKind::Semicolon), "{:?}: {}", d, sql);
                    prop_assert!(literals(d, &sql).is_empty(), "{:?}: {}", d, sql);
                    let mut want = vec!["s".to_owned(), table.clone()];
                    if add_id {
                        want.push("id".to_owned());
                    }
                    want.extend(names.iter().cloned());
                    if !add_id {
                        want.push(names[key % names.len()].clone());
                    }
                    prop_assert_eq!(quoted_names(d, &sql), want, "{:?}: {}", d, sql);
                }
            }
            if !is_choice(d, &bad_type) && !table.contains('\0') {
                let one = [nc("a", &bad_type, false)];
                prop_assert_eq!(create_table(d, &target, &one, None).err(), Some(ImportSqlError::Type(bad_type.clone())));
            }
        }
    }
}
