//! SQLite's database export (`dbee_transfer::sqlite_db`) on the seed and on files the tests make
//! under `target/`: the file restores to the same database. Read back by the `sqlite3` shell
//! (the oracle), or run statement by statement through dbee's SQLite driver. No server needed.
//! Here rather than in `dbee-transfer`, which may not use a driver even in its tests.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use dbee_config::{ConnectionConfig, DbKind};
use dbee_driver::transfer::Progress;
use dbee_driver::{Connection, Purpose, QUERY_LIMITS, Target};
use dbee_sql::Dialect;
use dbee_sql::splitter::{Piece, Splitter};
use dbee_transfer::sqlite_db::{DumpWarning, Dumped, TRAILER, export};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap()
}

/// Files under `target/sqlite-db/`, removed when dropped.
struct Files(Vec<PathBuf>);

impl Files {
    fn new() -> Files {
        Files(Vec::new())
    }

    fn path(&mut self, ext: &str) -> PathBuf {
        let dir = dbee_testkit::repo_root().join("target").join("sqlite-db");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{}.{ext}", dbee_testkit::unique("dump")));
        self.0.push(p.clone());
        p
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn open(file: &Path, create_file: bool) -> Arc<dyn Connection> {
    let c = ConnectionConfig { name: "dump".into(), kind: DbKind::Sqlite, file: Some(file.to_path_buf()), ..ConnectionConfig::default() };
    let t = Target { config: &c, password: None, tunnel: None, purpose: Purpose::Transfer, create_file, allowed_dirs: None };
    let drivers = dbee_drivers::all();
    let driver = drivers.for_kind(DbKind::Sqlite).unwrap();
    driver.connect(t).await.unwrap_or_else(|e| panic!("open {}: {e}", file.display()))
}

/// Runs `sql` (statements split as an import splits them) on a new database file.
fn make(file: &Path, sql: &str) {
    runtime().block_on(async {
        let conn = open(file, true).await;
        for statement in statements(sql) {
            conn.run(&statement, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
    });
}

/// One column of text from `sql` on `file`, through the driver.
fn column(file: &Path, sql: &str) -> Vec<Option<String>> {
    runtime().block_on(async {
        let conn = open(file, false).await;
        let set = conn.run(sql, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        set.rows.into_iter().map(|r| r.into_iter().next().flatten()).collect()
    })
}

/// dbee's dump of `file`.
fn dump(file: &Path) -> (String, Dumped) {
    runtime().block_on(async {
        let conn = open(file, false).await;
        let (out, result) = export(&conn, Vec::new(), Arc::new(Progress::default()), Arc::new(|| false)).await;
        let dumped = result.unwrap_or_else(|e| panic!("export: {e}"));
        (String::from_utf8(out.unwrap()).unwrap(), dumped)
    })
}

/// The file's statements: nothing but statements, and the trailer at the end.
fn statements(sql: &str) -> Vec<String> {
    let mut s = Splitter::new(Dialect::Sqlite);
    s.push(sql.as_bytes()).unwrap();
    s.finish();
    let mut out = Vec::new();
    while let Some(p) = s.next_piece().unwrap() {
        let Piece::Statement(st) = p else { panic!("not a statement: {p:?}") };
        out.push(String::from_utf8(st.text).unwrap());
    }
    out
}

fn ends_with_trailer(sql: &str) {
    assert!(sql.ends_with(&format!("COMMIT;\n{TRAILER}\n")), "{}", &sql[sql.len().saturating_sub(200)..]);
}

fn shell(sqlite3: &Path, db: &Path, command: &str) -> Vec<u8> {
    let out = Command::new(sqlite3).arg(db).arg(command).output().unwrap();
    assert!(out.status.success(), "sqlite3 {command}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// The schema, and every table's rows (each value's type and hex, sorted), as the shell prints them.
fn content(sqlite3: &Path, db: &Path) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    // Statistics are not compared: the seed's sqlite_stat4 is not kept, and the shell's SQLite
    // here has no STAT4.
    let schema = shell(sqlite3, db, "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_stat%' ORDER BY type, name");
    let names = shell(
        sqlite3,
        db,
        "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type IN ('table', 'virtual') AND name NOT LIKE 'sqlite%' ORDER BY name",
    );
    let mut rows = Vec::new();
    for t in String::from_utf8(names).unwrap().lines() {
        let cols = shell(sqlite3, db, &format!("SELECT name FROM pragma_table_xinfo('{}') WHERE hidden IN (0, 2, 3)", t.replace('\'', "''")));
        let exprs: Vec<String> = String::from_utf8(cols)
            .unwrap()
            .lines()
            .map(|n| {
                let n = format!("\"{}\"", n.replace('"', "\"\""));
                format!("typeof({n}) || ':' || CASE typeof({n}) WHEN 'real' THEN printf('%!.17g', {n}) ELSE hex({n}) END")
            })
            .collect();
        let q = format!("\"{}\"", t.replace('"', "\"\""));
        rows.push((t.to_owned(), shell(sqlite3, db, &format!("SELECT {} AS r FROM {q} ORDER BY r", exprs.join(" || '|' || ")))));
    }
    (schema, rows)
}

#[test]
fn sqlite_dump_of_the_seed_reads_back_in_sqlite3() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut files = Files::new();
    let dir = dbee_testkit::repo_root().join("target").join("sqlite-db");
    let seed = dbee_testkit::sqlite_seeded(&dir);
    files.0.push(seed.clone());
    let (ours, dumped) = dump(&seed);
    assert!(dumped.rows >= 1_000_000 && dumped.warnings.is_empty(), "{dumped:?}");
    assert_eq!(dumped.bytes, ours.len() as u64);
    ends_with_trailer(&ours);
    assert!(statements(&ours).len() > 1_000_000);
    // The shell's own dump writes sqlite_stat4's rows, which its SQLite here cannot load.
    let theirs: String = String::from_utf8(shell(&sqlite3, &seed, ".dump"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with("INSERT INTO sqlite_stat4 "))
        .map(|l| format!("{l}\n"))
        .collect();
    let (ours_sql, theirs_sql) = (files.path("sql"), files.path("sql"));
    std::fs::write(&ours_sql, &ours).unwrap();
    std::fs::write(&theirs_sql, &theirs).unwrap();
    let (ours_db, theirs_db) = (files.path("sqlite"), files.path("sqlite"));
    shell(&sqlite3, &ours_db, &format!(".read {}", ours_sql.display()));
    shell(&sqlite3, &theirs_db, &format!(".read {}", theirs_sql.display()));
    let ours = content(&sqlite3, &ours_db);
    let theirs = content(&sqlite3, &theirs_db);
    let original = content(&sqlite3, &seed);
    assert_eq!(String::from_utf8_lossy(&ours.0), String::from_utf8_lossy(&theirs.0), "schema: dbee's against the shell's");
    assert_eq!(String::from_utf8_lossy(&ours.0), String::from_utf8_lossy(&original.0), "schema: dbee's against the seed");
    assert_eq!(ours.1.len(), original.1.len());
    for ((name, a), (_, b)) in ours.1.iter().zip(&theirs.1) {
        assert!(a == b, "table {name}: dbee's rows differ from the shell's ({} against {} bytes)", a.len(), b.len());
    }
    for ((name, a), (_, b)) in ours.1.iter().zip(&original.1) {
        assert!(a == b, "table {name}: dbee's rows differ from the seed's ({} against {} bytes)", a.len(), b.len());
    }
}

/// `x` as SQL that reads back as the same double.
fn real_sql(x: f64) -> String {
    if x.is_infinite() { if x > 0.0 { "1e999".into() } else { "-1e999".into() } } else { format!("{x:?}") }
}

/// Each value stored as a REAL, exported, restored: the same bits.
fn reals_round_trip(values: &[f64]) {
    let mut files = Files::new();
    let (from, to) = (files.path("sqlite"), files.path("sqlite"));
    let rows: Vec<String> = values.iter().enumerate().map(|(i, x)| format!("({}, {})", i + 1, real_sql(*x))).collect();
    make(&from, &format!("CREATE TABLE r(x); INSERT INTO r(rowid, x) VALUES {};", rows.join(", ")));
    let (sql, _) = dump(&from);
    make(&to, &sql);
    let want: Vec<Option<String>> = values.iter().map(|x| Some(real_sql(*x))).collect();
    // The driver's exact text of each double: equal texts, equal bits.
    let read = "SELECT dbee_real_text(x) FROM r ORDER BY rowid";
    assert_eq!(column(&from, read), want, "stored");
    let back = column(&to, read);
    for ((got, want), x) in back.iter().zip(&want).zip(values) {
        assert_eq!(got, want, "{x:e} ({:#018x})", x.to_bits());
    }
    assert_eq!(back.len(), values.len());
}

#[test]
fn reals_round_trip_bit_for_bit() {
    let mut edges = vec![
        0.0,
        -0.0,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        -f64::from_bits(1),
        f64::from_bits(0x000F_FFFF_FFFF_FFFF),
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.1,
        1.0 / 3.0,
        123_456_789.123_456_78,
        9_007_199_254_740_993.0,
        1e-300,
        2.0_f64.powi(-1060),
    ];
    // Any bits, NaN aside (SQLite stores NaN as NULL), from a fixed seed: subnormals, both zeros
    // and both infinities come up among them as well.
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    while edges.len() < 4000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let x = f64::from_bits(state);
        if !x.is_nan() {
            edges.push(x);
        }
        // Small exponents too, where subnormals are.
        let small = f64::from_bits(state & 0x800F_FFFF_FFFF_FFFF);
        edges.push(small);
    }
    reals_round_trip(&edges);
}

#[test]
fn nul_text_and_blobs() {
    let mut files = Files::new();
    let (from, to) = (files.path("sqlite"), files.path("sqlite"));
    make(
        &from,
        "CREATE TABLE v(x); INSERT INTO v VALUES (CAST(X'610062' AS TEXT)), (CAST(X'FF00FE' AS TEXT)), (X''), (''), (X'00FF27'), \
         ('it''s; -- not a comment' || char(13, 10)), (NULL), (-9223372036854775808), ('é😀');",
    );
    let (sql, _) = dump(&from);
    assert!(sql.contains("CAST(X'610062' AS TEXT)") && sql.contains("X'00FF27'"), "{sql}");
    make(&to, &sql);
    let read = "SELECT typeof(x) || ':' || hex(x) FROM v ORDER BY rowid";
    assert_eq!(column(&to, read), column(&from, read));
    assert!(column(&to, read).contains(&Some("text:610062".into())));
}

#[test]
fn rowids_kept_for_tables_without_integer_key() {
    let mut files = Files::new();
    let (from, to) = (files.path("sqlite"), files.path("sqlite"));
    make(
        &from,
        "CREATE TABLE plain(a);
         INSERT INTO plain(rowid, a) VALUES (5, 'five'), (10, 'ten'), (99, NULL);
         CREATE TABLE keyed(id INTEGER PRIMARY KEY, a);
         INSERT INTO keyed VALUES (3, 'x'), (7, 'y');
         CREATE TABLE \"we\"\"ird; name\"(\"rowid\" TEXT, \"b c\");
         INSERT INTO \"we\"\"ird; name\"(_rowid_, \"rowid\", \"b c\") VALUES (42, 'r', 1);
         CREATE TABLE nr(k TEXT PRIMARY KEY, v) WITHOUT ROWID;
         INSERT INTO nr VALUES ('b', 2), ('a', 1);
         CREATE TABLE auto(id INTEGER PRIMARY KEY AUTOINCREMENT, a);
         INSERT INTO auto(a) VALUES (1), (2), (3);
         DELETE FROM auto WHERE id = 3;
         CREATE TABLE g(a INT, b INT GENERATED ALWAYS AS (a * 2) STORED, c GENERATED ALWAYS AS (a + 1));
         INSERT INTO g(a) VALUES (4);
         CREATE INDEX plain_a ON plain(a);
         CREATE VIEW v AS SELECT a FROM plain;
         CREATE TRIGGER tr AFTER INSERT ON plain BEGIN INSERT INTO keyed(a) VALUES ('fired'); END;",
    );
    let (sql, dumped) = dump(&from);
    assert_eq!(dumped.tables, 6, "{sql}");
    ends_with_trailer(&sql);
    make(&to, &sql);
    for q in [
        "SELECT rowid || ':' || quote(a) FROM plain ORDER BY rowid",
        "SELECT id || ':' || a FROM keyed ORDER BY id",
        "SELECT _rowid_ || ':' || \"rowid\" || ':' || \"b c\" FROM \"we\"\"ird; name\"",
        "SELECT k || v FROM nr ORDER BY k",
        "SELECT name || ':' || seq FROM sqlite_sequence",
        "SELECT a || ':' || b || ':' || c FROM g",
        "SELECT type || ':' || name FROM sqlite_schema ORDER BY name",
    ] {
        assert_eq!(column(&to, q), column(&from, q), "{q}");
    }
    // The trigger came after the rows: it fired for none of them.
    assert_eq!(column(&to, "SELECT count(*) || '' FROM keyed WHERE a = 'fired'"), [Some("0".into())]);
    // The counter is the file's: the next id is 4, not 3.
    runtime().block_on(async { open(&to, false).await.run("INSERT INTO auto(a) VALUES (9)", QUERY_LIMITS).await.unwrap() });
    assert_eq!(column(&to, "SELECT max(id) || '' FROM auto"), [Some("4".into())]);
}

#[test]
fn user_version_and_application_id_kept() {
    let mut files = Files::new();
    let (from, to) = (files.path("sqlite"), files.path("sqlite"));
    make(&from, "CREATE TABLE t(a); PRAGMA user_version = 7; PRAGMA application_id = -123456;");
    let (sql, _) = dump(&from);
    make(&to, &sql);
    let read = "SELECT (SELECT user_version FROM pragma_user_version) || ':' || (SELECT application_id FROM pragma_application_id)";
    assert_eq!(column(&to, read), [Some("7:-123456".into())]);
}

#[test]
fn contentless_fts5_warns() {
    let mut files = Files::new();
    let (from, to) = (files.path("sqlite"), files.path("sqlite"));
    make(
        &from,
        "CREATE VIRTUAL TABLE docs USING fts5(title, body);
         INSERT INTO docs(rowid, title, body) VALUES (10, 'first', 'hello world'), (20, 'second', 'goodbye; world');
         CREATE VIRTUAL TABLE bare USING fts5(body, content='');
         INSERT INTO bare(rowid, body) VALUES (1, 'gone');",
    );
    let (sql, dumped) = dump(&from);
    assert_eq!(dumped.warnings, [DumpWarning::ContentlessFullText { table: "bare".into() }]);
    assert_eq!((dumped.warnings[0].code(), dumped.warnings[0].object()), ("contentlessFullText", "bare"));
    assert!(!sql.to_ascii_lowercase().contains("writable_schema"), "{sql}");
    // No shadow table is written: CREATE VIRTUAL TABLE makes them.
    assert!(!sql.contains("docs_data") && !sql.contains("docs_content"), "{sql}");
    make(&to, &sql);
    assert_eq!(column(&to, "SELECT rowid || '' FROM docs WHERE docs MATCH 'world' ORDER BY rowid"), [Some("10".into()), Some("20".into())]);
    assert_eq!(column(&to, "SELECT count(*) || '' FROM bare WHERE bare MATCH 'gone'"), [Some("0".into())]);
}

/// A database stored in UTF-16: its text comes out as the same characters, though SQLite's `hex()`
/// gives the stored UTF-16 bytes.
#[test]
fn utf16_database_text_kept() {
    let mut files = Files::new();
    let (from, to) = (files.path("sqlite"), files.path("sqlite"));
    make(&from, "PRAGMA encoding = 'UTF-16le'; CREATE TABLE t(x); INSERT INTO t VALUES ('é😀'), ('it''s'), (''), (CAST(X'00D8' AS TEXT));");
    assert_eq!(column(&from, "SELECT encoding FROM pragma_encoding"), [Some("UTF-16le".into())]);
    let (sql, _) = dump(&from);
    make(&to, &sql);
    let read = "SELECT typeof(x) || ':' || x FROM t ORDER BY rowid";
    assert_eq!(column(&to, read)[..3], column(&from, read)[..3]);
    // A lone surrogate is no character: the stored bytes are kept as they are.
    assert_eq!(column(&to, "SELECT hex(x) FROM t WHERE rowid = 4"), [Some("00D8".into())]);
}

/// A file made by hand whose schema entry holds a shell command after its statement (SQLite reads
/// only the entry's first statement): the export refuses it and names the object, so no file the
/// `sqlite3` shell loads can run the command.
#[test]
fn a_schema_entry_with_a_shell_command_is_not_exported() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut files = Files::new();
    let db = files.path("sqlite");
    let marker = files.path("ran");
    let entry = format!("CREATE TABLE t(a);\n.shell touch {}", marker.display());
    // The shell's own SQL may write the schema once its defensive mode is off.
    let made = Command::new(&sqlite3)
        .args(["-cmd", ".dbconfig defensive off"])
        .arg(&db)
        .arg(format!(
            "CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA writable_schema = ON; UPDATE sqlite_schema SET sql = '{}' WHERE name = 't';",
            entry.replace('\'', "''")
        ))
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    assert_eq!(column(&db, "SELECT count(*) FROM t"), [Some("1".to_owned())], "SQLite reads the entry's first statement");
    let exported = runtime().block_on(async {
        let conn = open(&db, false).await;
        let (out, result) = export(&conn, Vec::new(), Arc::new(Progress::default()), Arc::new(|| false)).await;
        result.map(|_| String::from_utf8(out.unwrap()).unwrap())
    });
    match exported {
        Ok(sql) => {
            let file = files.path("sql");
            std::fs::write(&file, &sql).unwrap();
            let _ = Command::new(&sqlite3).arg(files.path("sqlite")).arg(format!(".read {}", file.display())).output().unwrap();
            assert!(!marker.exists(), "loading the export ran the command:\n{sql}");
            panic!("exported:\n{sql}");
        }
        Err(e) => assert!(e.to_string().contains("schema entry of t "), "{e}"),
    }
    assert!(!marker.exists());
}

/// A schema entry written by hand, `entry` in place of `name`'s SQL (made as `create`), exported:
/// the export's error, or the file it wrote after the stock `sqlite3` shell loaded it, which
/// must not have made `marker`.
fn export_hand_made(
    sqlite3: &impl AsRef<std::ffi::OsStr>,
    create: &str,
    name: &str,
    entry: &str,
    marker: &std::path::Path,
    files: &mut Files,
) -> Result<String, String> {
    let db = files.path("sqlite");
    let made = Command::new(sqlite3)
        .args(["-cmd", ".dbconfig defensive off"])
        .arg(&db)
        .arg(format!("{create} PRAGMA writable_schema = ON; UPDATE sqlite_schema SET sql = '{}' WHERE name = '{name}';", entry.replace('\'', "''")))
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let exported = runtime().block_on(async {
        let conn = open(&db, false).await;
        let (out, result) = export(&conn, Vec::new(), Arc::new(Progress::default()), Arc::new(|| false)).await;
        result.map(|_| String::from_utf8(out.unwrap()).unwrap())
    });
    match exported {
        Ok(sql) => {
            let file = files.path("sql");
            std::fs::write(&file, &sql).unwrap();
            let loaded = Command::new(sqlite3).arg(files.path("sqlite")).stdin(std::fs::File::open(&file).unwrap()).output().unwrap();
            assert!(!marker.exists(), "loading the export ran a program:\n{sql}\n{}", String::from_utf8_lossy(&loaded.stderr));
            Ok(sql)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// A trigger whose body names a column `begin`: SQLite ends the trigger at the first `END` after a
/// `;` and reads what follows as statements of their own (the shell's `edit()` runs a program).
/// SQLite's own parser judges the entry: the export refuses it, naming it.
#[test]
fn a_trigger_that_sqlite_ends_early_is_not_exported() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut files = Files::new();
    let marker = files.path("ran");
    let entry =
        format!("CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1 AS begin; END;\nSELECT edit('', 'touch {}');\nSELECT 1 AS end", marker.display());
    let r =
        export_hand_made(&sqlite3, "CREATE TABLE t(a); CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END;", "tr", &entry, &marker, &mut files);
    let e = r.expect_err("exported");
    assert!(e.contains("schema entry of tr "), "{e}");
    assert!(!marker.exists());
}

/// A view with a division on a line of its own: the shell ends a statement at a line that is only
/// `/` (or `go`), so the file would not read back as the view; it is refused, naming it.
#[test]
fn a_view_with_a_slash_line_is_not_exported() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut files = Files::new();
    let marker = files.path("ran");
    let r = export_hand_made(
        &sqlite3,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT 1 AS x;",
        "v",
        "CREATE VIEW v AS SELECT 4\n/\n2 AS x",
        &marker,
        &mut files,
    );
    let e = r.expect_err("exported");
    assert!(e.contains("schema entry of v "), "{e}");
}

/// A NUL inside a schema entry: SQLite's parser stops at it, and the `sqlite3` shell drops the
/// rest of that line and joins the next, so what follows a comment's start on the NUL's line
/// would run on a load. The export refuses the entry, naming it; loading never runs a program.
#[test]
fn a_schema_entry_with_a_nul_is_not_exported() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut files = Files::new();
    let db = files.path("sqlite");
    let marker = files.path("ran");
    let set = format!(
        "CREATE TABLE t(a); PRAGMA writable_schema = ON; UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a)' || char(0) || ' /*' || char(10) || \
         ';SELECT edit('''', ''touch {}'');' || char(10) || '-- */' WHERE name = 't';",
        marker.display()
    );
    let made = Command::new(&sqlite3).args(["-cmd", ".dbconfig defensive off"]).arg(&db).arg(set).output().unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let exported = runtime().block_on(async {
        let conn = open(&db, false).await;
        let (out, result) = export(&conn, Vec::new(), Arc::new(Progress::default()), Arc::new(|| false)).await;
        result.map(|_| out.unwrap())
    });
    match exported {
        Ok(sql) => {
            let file = files.path("sql");
            std::fs::write(&file, &sql).unwrap();
            let loaded = Command::new(&sqlite3).arg(files.path("sqlite")).stdin(std::fs::File::open(&file).unwrap()).output().unwrap();
            panic!(
                "exported; loading it ran a program: {}\n{}\n{}",
                marker.exists(),
                String::from_utf8_lossy(&sql).replace('\0', "<NUL>"),
                String::from_utf8_lossy(&loaded.stderr)
            );
        }
        Err(e) => assert!(e.to_string().contains("schema entry of t "), "{e}"),
    }
    assert!(!marker.exists());
}
