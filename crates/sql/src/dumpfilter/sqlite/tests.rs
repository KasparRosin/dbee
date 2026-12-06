use proptest::prelude::*;

use super::*;
use crate::splitter::{Piece, Splitter};

fn pieces(sql: &str) -> Vec<Piece> {
    let mut s = Splitter::new(Dialect::Sqlite);
    s.push(sql.as_bytes()).unwrap();
    s.finish();
    let mut out = Vec::new();
    while let Some(p) = s.next_piece().unwrap() {
        out.push(p);
    }
    out
}

fn verdict(sql: &str) -> Verdict {
    match pieces(sql).into_iter().next() {
        Some(Piece::Statement(st)) => statement(&st),
        Some(Piece::Line(l)) => line(&l),
        other => panic!("{sql}: {other:?}"),
    }
}

#[track_caller]
fn passes(sql: &str) {
    assert_eq!(verdict(sql), Verdict::Pass, "{sql}");
}

#[track_caller]
fn refused(sql: &str) {
    assert!(matches!(verdict(sql), Verdict::Refuse { .. }), "{sql}: {:?}", verdict(sql));
}

#[test]
fn framing_skipped() {
    for sql in ["PRAGMA foreign_keys=OFF;", "BEGIN TRANSACTION;", "COMMIT;", "begin;"] {
        assert!(matches!(verdict(sql), Verdict::Drop { .. }), "{sql}: {:?}", verdict(sql));
    }
}

#[test]
fn dot_commands_refused() {
    for sql in [".shell rm -rf /\n", ".output /tmp/x\n", ".load ext\n", ".read other.sql\n"] {
        refused(sql);
    }
}

#[test]
fn passes_what_the_shell_and_dbee_write() {
    for sql in [
        "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b TEXT);",
        "CREATE TABLE IF NOT EXISTS \"t x\"(a);",
        "CREATE INDEX i ON t(b);",
        "CREATE UNIQUE INDEX u ON t(b);",
        "CREATE VIEW v AS SELECT * FROM t;",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET b = 'x' WHERE a = new.a; END;",
        "CREATE VIRTUAL TABLE f USING fts5(a, b);",
        "INSERT INTO t VALUES(1,'x',NULL,-2.5,1e999,-1e999,X'00ff');",
        "INSERT INTO \"t\"(\"rowid\",\"a\",\"b\") VALUES(7,CAST(X'61ff' AS TEXT),replace('a\\nb','\\n',char(10)));",
        "INSERT INTO t VALUES(unistr('a\\u0001b'));",
        "DELETE FROM sqlite_sequence;",
        "INSERT INTO sqlite_sequence VALUES('t',42);",
        "ANALYZE sqlite_schema;",
        "ANALYZE sqlite_master;",
        "INSERT INTO sqlite_stat1 VALUES('t','i','10 1');",
        "PRAGMA user_version=7;",
        "PRAGMA application_id = 1234;",
        "PRAGMA user_version=-1;",
    ] {
        passes(sql);
    }
}

#[test]
fn refuses_attach_vacuum_pragmas_writable_schema_transaction_control() {
    for sql in [
        "ATTACH DATABASE '/tmp/x.db' AS x;",
        "DETACH DATABASE x;",
        "VACUUM;",
        "VACUUM INTO '/tmp/copy.db';",
        "PRAGMA writable_schema=ON;",
        "PRAGMA journal_mode=OFF;",
        "PRAGMA foreign_keys=ON;",
        "PRAGMA user_version=abs(1);",
        "INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql) VALUES('table','v','v',0,'CREATE VIRTUAL TABLE v USING x');",
        "INSERT INTO sqlite_master VALUES('table','v','v',0,'x');",
        "INSERT INTO main.t VALUES(1);",
        "INSERT INTO t SELECT * FROM u;",
        "INSERT INTO t VALUES(load_extension('/tmp/evil.so'));",
        "INSERT INTO t VALUES((SELECT 1));",
        "INSERT INTO t VALUES('a' || 'b');",
        "INSERT INTO t VALUES(x);",
        "INSERT OR REPLACE INTO t VALUES(1);",
        "UPDATE t SET a = 1;",
        "DELETE FROM t;",
        "DROP TABLE t;",
        "ROLLBACK;",
        "BEGIN IMMEDIATE;",
        "SAVEPOINT s;",
        "END;",
        "CREATE TEMP TABLE t(a);",
        "CREATE TABLE temp.t(a);",
        "CREATE TABLE sqlite_x(a);",
        "CREATE VIRTUAL TABLE c USING csv(filename='/etc/passwd');",
        "SELECT load_extension('/tmp/evil.so');",
        "REINDEX;",
    ] {
        refused(sql);
    }
}

proptest! {
    #[test]
    fn never_panics(text in proptest::collection::vec(any::<u8>(), 0..200)) {
        let st = Statement { text, line: 1, offset: 0, keywords: Vec::new(), names: Vec::new(), inner_semicolon: false, copy_from_stdin: false };
        let _ = statement(&st);
    }

    #[test]
    fn never_panics_on_dump_like_text(words in proptest::collection::vec(prop_oneof![
        Just("INSERT"), Just("INTO"), Just("VALUES"), Just("("), Just(")"), Just(","), Just("CAST"), Just("AS"), Just("TEXT"),
        Just("PRAGMA"), Just("="), Just("-"), Just("1"), Just("'x'"), Just("CREATE"), Just("TABLE"), Just("VIRTUAL"), Just("USING"),
        Just("sqlite_sequence"), Just("."), Just("IF"), Just("NOT"), Just("EXISTS"),
    ], 0..20)) {
        let text = words.join(" ").into_bytes();
        let st = Statement { text, line: 1, offset: 0, keywords: Vec::new(), names: Vec::new(), inner_semicolon: false, copy_from_stdin: false };
        let _ = statement(&st);
    }
}

/// `CREATE TABLE … AS SELECT` runs a query at once; neither the shell nor dbee writes it.
#[test]
fn create_table_as_refused() {
    refused("CREATE TABLE x AS SELECT load_extension('x');");
    refused("CREATE TABLE x AS SELECT * FROM other;");
    passes("CREATE TABLE g(a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) STORED);");
}

#[test]
fn values_nest_only_as_the_shell_writes_them() {
    for sql in [
        "INSERT INTO t VALUES(replace(replace('a\\nb\\r','\\n',char(10)),'\\r',char(13)));",
        "INSERT INTO t VALUES(replace('a\\rb','\\r',char(13)));",
    ] {
        passes(sql);
    }
    for sql in [
        "INSERT INTO t VALUES (replace(replace(replace(replace(replace(replace('aaaaaaaaaa', 'a', 'aaaaaaaaaa'), 'a', 'aaaaaaaaaa'), 'a', 'aaaaaaaaaa'), 'a', 'aaaaaaaaaa'), 'a', 'aaaaaaaaaa'), 'a', 'aaaaaaaaaa'));",
        "INSERT INTO t VALUES (replace('aaaa', 'a', 'aaaaaaaaaaaaaaaaaaaa'));",
        "INSERT INTO t VALUES (replace(replace(replace('a\\n','\\n',char(10)),'\\n',char(10)),'\\n',char(10)));",
        "INSERT INTO t VALUES (replace('a', '\\n', char(65)));",
        "INSERT INTO t VALUES (char(10));",
        "INSERT INTO t VALUES (unistr('a') || 'b');",
        "INSERT INTO t VALUES (CAST(1 + 1 AS TEXT));",
        "INSERT INTO t VALUES (replace(AS, TEXT, BLOB), 1);",
    ] {
        refused(sql);
    }
}

fn touched(sql: &str) -> Touch {
    match pieces(sql).into_iter().next() {
        Some(Piece::Statement(st)) => touch(&st),
        other => panic!("{sql}: {other:?}"),
    }
}

/// What a replace reads of each statement: the kind and name of what it makes, the table an
/// index or a trigger is on, the table it fills; names folded as SQLite compares them.
#[test]
fn touch_names_what_a_statement_makes_or_fills() {
    let made = |kind: &'static str, name: &str, on: Option<&str>| Touch::Creates { kind, name: name.into(), on: on.map(str::to_owned) };
    assert_eq!(touched("CREATE TABLE \"Odd \"\"T\"\"\" (a, b);"), made("table", "odd \"t\"", None));
    assert_eq!(touched("CREATE TABLE IF NOT EXISTS t(x);"), made("table", "t", None));
    assert_eq!(touched("CREATE VIRTUAL TABLE docs USING fts5(body);"), made("table", "docs", None));
    assert_eq!(touched("CREATE UNIQUE INDEX i ON \"Child\" (a);"), made("index", "i", Some("child")));
    assert_eq!(touched("CREATE VIEW v AS SELECT * FROM t;"), made("view", "v", None));
    assert_eq!(
        touched("CREATE TRIGGER tr AFTER UPDATE OF a ON T BEGIN UPDATE other SET x = 1 WHERE id IN (SELECT id FROM t2); END;"),
        made("trigger", "tr", Some("t"))
    );
    assert_eq!(touched("INSERT INTO \"Parent\" VALUES (1);"), Touch::Fills("parent".into()));
    assert_eq!(touched("INSERT INTO sqlite_sequence VALUES ('t', 3);"), Touch::Fills("sqlite_sequence".into()));
    assert_eq!(touched("DELETE FROM sqlite_sequence;"), Touch::ClearsCounters);
    assert_eq!(touched("PRAGMA user_version = 7;"), Touch::Sets { name: "user_version".into(), value: "7".into() });
    assert_eq!(touched("PRAGMA Application_ID=-12;"), Touch::Sets { name: "application_id".into(), value: "-12".into() });
    assert_eq!(touched("PRAGMA foreign_keys=OFF;"), Touch::Nothing);
    assert_eq!(touched("COMMIT;"), Touch::Nothing);
}

/// A qualified name after `ON` is read as schema and table: an index or a trigger on `main.x`
/// (any quoting, spacing and case) is on `x`; one on another schema (`temp`, an attached one) is
/// refused. `INSERT INTO` and `CREATE` of a qualified name are refused as before.
#[test]
fn a_qualified_name_after_on_is_its_table() {
    let made = |kind: &'static str, name: &str, on: &str| Touch::Creates { kind, name: name.into(), on: Some(on.to_owned()) };
    for on in ["main.keep", "\"main\".\"keep\"", "[main].[KEEP]", "MAIN . keep", "`Main`.`Keep`"] {
        let index = format!("CREATE INDEX ix ON {on}(a);");
        assert_eq!(touched(&index), made("index", "ix", "keep"), "{index}");
        passes(&index);
        let trigger = format!("CREATE TRIGGER tq AFTER DELETE ON {on} BEGIN INSERT INTO log VALUES(old.a); END;");
        assert_eq!(touched(&trigger), made("trigger", "tq", "keep"), "{trigger}");
        passes(&trigger);
    }
    for sql in [
        "CREATE INDEX ix ON temp.keep(a);",
        "CREATE TRIGGER tq AFTER DELETE ON \"other\".keep BEGIN SELECT 1; END;",
        "CREATE UNIQUE INDEX ix ON aux . \"keep\" (a);",
        "INSERT INTO main.keep VALUES (1);",
        "CREATE TABLE main.keep(a);",
    ] {
        refused(sql);
    }
}

/// SQLite stores `user_version` and `application_id` as signed 32-bit integers and stores 0 for
/// a value outside that range: such a value is refused by its line, before anything runs, rather
/// than reported as applied.
#[test]
fn a_setting_outside_the_signed_32_bit_range_is_refused() {
    for sql in [
        "PRAGMA user_version = 2147483647;",
        "PRAGMA user_version = -2147483648;",
        "PRAGMA application_id=-2147483648;",
        "PRAGMA application_id = 0;",
    ] {
        passes(sql);
    }
    for sql in [
        "PRAGMA user_version = 2147483648;",
        "PRAGMA user_version = -2147483649;",
        "PRAGMA application_id=-2147483649;",
        "PRAGMA application_id = 99999999999999999999999999;",
    ] {
        refused(sql);
    }
}

/// A statement of more tokens than the cap keeps none of them.
#[test]
fn a_statement_of_more_tokens_than_dbee_checks_keeps_none() {
    assert_eq!(Toks::at_most("SELECT 1, 2", 6).t.len(), 4);
    let over = Toks::at_most("SELECT 1, 2", 5);
    assert!(over.over && over.t.is_empty());
}
