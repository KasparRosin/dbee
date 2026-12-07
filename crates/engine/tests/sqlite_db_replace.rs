//! `database.import {into: "replace"}` on an open SQLite database: a dump of the `sqlite3`
//! shell's `.dump` or of dbee's own export replaces the objects the file makes, in one
//! `BEGIN IMMEDIATE` on dbee's own connection to the file, and leaves everything else of the
//! database as it was. A failure, a refusal or a cancel leaves the whole database as it was:
//! each test compares the file's whole content before and after. Every file lives in the test
//! session's own home.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{T, TestSession, open, save, session};
use dbee_config::{ConnectionConfig, DbKind};
use dbee_engine::{EngineError, Json};
use serde_json::json;

/// The open database: two tables the file replaces, one it does not know, with a counter, a view
/// on it and a key into a replaced table.
const TARGET: &str = "CREATE TABLE parent(id INTEGER PRIMARY KEY, name TEXT NOT NULL);\
    CREATE TABLE child(id INTEGER PRIMARY KEY AUTOINCREMENT, parent INTEGER REFERENCES parent(id), note TEXT);\
    INSERT INTO parent VALUES (1, 'old one'), (5, 'old five');\
    INSERT INTO child(parent, note) VALUES (1, 'old child');\
    CREATE TABLE kept(k INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT, p INTEGER REFERENCES parent(id));\
    INSERT INTO kept(v, p) VALUES ('mine', 1), ('mine too', NULL);\
    DELETE FROM kept WHERE k = 2;\
    CREATE VIEW kept_view AS SELECT v FROM kept;\
    CREATE VIEW kept_named AS SELECT k.v, p.name FROM kept k JOIN parent p ON p.id = k.p;\
    PRAGMA user_version = 3;";

/// What the file was dumped from: the same two tables, other columns and rows, an index, a view
/// and a trigger.
const SOURCE: &str = "CREATE TABLE parent(id INTEGER PRIMARY KEY, name TEXT NOT NULL, extra TEXT);\
    CREATE TABLE child(id INTEGER PRIMARY KEY AUTOINCREMENT, parent INTEGER REFERENCES parent(id), note TEXT, data BLOB);\
    INSERT INTO parent VALUES (1, 'one', 'x'), (2, 'two''s', NULL);\
    INSERT INTO child(parent, note, data) VALUES (1, 'a' || char(10) || 'b', X'00ff'), (2, 'semi; colon', NULL), (2, NULL, X'');\
    CREATE INDEX child_parent ON child(parent);\
    CREATE VIEW named AS SELECT c.id, p.name FROM child c JOIN parent p ON p.id = c.parent;\
    CREATE TRIGGER child_touch AFTER UPDATE ON child BEGIN UPDATE child SET note = 'touched' WHERE id = new.id; END;";

fn shell(sqlite3: &Path, db: &Path, command: &str) -> String {
    let out = Command::new(sqlite3).arg(db).arg(command).output().unwrap();
    assert!(out.status.success(), "sqlite3 {command}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// The database's whole content: the shell's dump, its user version, every counter.
fn content(sqlite3: &Path, db: &Path) -> String {
    format!("{}\n{}", shell(sqlite3, db, ".dump"), shell(sqlite3, db, "PRAGMA user_version"))
}

/// A session with the target database open (made from `target`) and the source's shell dump
/// beside it: the session, the target, the dump.
fn with_target(sqlite3: &Path, target: &str) -> (TestSession, PathBuf, PathBuf) {
    let mut s = session();
    let dir = s.home.home.join("dbs");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("source.sqlite");
    shell(sqlite3, &src, SOURCE);
    let dump = dir.join("source.sql");
    std::fs::write(&dump, shell(sqlite3, &src, ".dump")).unwrap();
    let db = dir.join("target.sqlite");
    shell(sqlite3, &db, target);
    let id =
        save(&mut s, ConnectionConfig { name: "target".into(), kind: DbKind::Sqlite, file: Some(db.clone()), ..ConnectionConfig::default() }, None);
    open(&mut s, json!({ "id": id }));
    (s, db, dump)
}

/// A replace of the open database by `path`, confirmed with the token of an inspection made
/// just before it.
fn replace(s: &mut TestSession, path: &Path) -> Result<Json, EngineError> {
    let token = token_of(s, path);
    s.run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": token }), T)
}

/// The token `database.inspectFile` answers for `path` now (`null` when it answers none).
fn token_of(s: &mut TestSession, path: &Path) -> Json {
    s.run_blocking("database.inspectFile", json!({ "path": path }), T).map_or(Json::Null, |f| f["replaces"]["token"].clone())
}

/// A replace without the token of an inspection, or with an empty one, is refused as
/// `inspectFirst` before anything runs: the database is as it was.
#[test]
fn a_replace_without_an_inspection_s_token_is_refused() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, TARGET);
    let before = content(&sqlite3, &db);
    for params in [json!({ "path": dump, "into": "replace" }), json!({ "path": dump, "into": "replace", "confirmed": "" })] {
        let e = match s.execute("database.import", params.clone()) {
            Err(e) => e,
            Ok(dbee_engine::Outcome::Started(job)) => s.wait(job, T).expect_err("a replace without a token ran"),
            Ok(other) => panic!("{params}: {other:?}"),
        };
        assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("inspectFirst")), "{params}: {e} {}", e.data());
        assert_eq!(content(&sqlite3, &db), before, "{params}");
    }
}

fn names(v: &Json) -> Vec<String> {
    let mut out: Vec<String> = v.as_array().unwrap_or_else(|| panic!("not a list: {v}")).iter().map(|n| n.as_str().unwrap().to_owned()).collect();
    out.sort();
    out
}

#[track_caller]
fn refused(r: Result<Json, EngineError>, what: &str) -> EngineError {
    match r {
        Ok(done) => panic!("{what}: replaced: {done}"),
        Err(e) => e,
    }
}

/// The shell's dump, dbee's own export and that export gzipped each replace the tables, index,
/// view and trigger the file makes, with the file's rows; the table the file does not know keeps
/// its rows, its counter, its views and its key into a replaced table.
#[test]
fn a_dump_replaces_what_it_makes_and_keeps_the_rest() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (s, _db, shell_dump) = with_target(&sqlite3, TARGET);
    let dir = shell_dump.parent().unwrap().to_path_buf();
    // dbee's own export of the source, from a session of its own.
    let ours = dir.join("dbee.sql");
    {
        let mut src = session();
        let id = save(
            &mut src,
            ConnectionConfig { name: "source".into(), kind: DbKind::Sqlite, file: Some(dir.join("source.sqlite")), ..ConnectionConfig::default() },
            None,
        );
        open(&mut src, json!({ "id": id }));
        src.run_blocking("database.export", json!({ "path": ours }), T).unwrap_or_else(|e| panic!("export: {e} {}", e.data()));
    }
    assert!(Command::new("gzip").arg("-kf").arg(&ours).status().unwrap().success());
    let ours_gz = dir.join("dbee.sql.gz");
    let source = dir.join("source.sqlite");
    for dump in [&shell_dump, &ours, &ours_gz] {
        let what = dump.display().to_string();
        // A fresh target for each file.
        let (mut s2, db, _) = with_target(&sqlite3, TARGET);
        let done = replace(&mut s2, dump).unwrap_or_else(|e| panic!("{what}: {e} [{}] {}", e.code(), e.data()));
        assert_eq!(done["into"], "replace", "{what}: {done}");
        assert_eq!(
            names(&done["replaced"]["objects"]),
            ["main.child", "main.child_parent", "main.child_touch", "main.named", "main.parent"],
            "{what}: {done}"
        );
        assert_eq!(names(&done["replaced"]["existed"]), ["main.child", "main.parent"], "{what}: {done}");
        for table in ["parent", "child"] {
            let sql = format!("SELECT * FROM {table} ORDER BY 1");
            assert_eq!(shell(&sqlite3, &db, &sql), shell(&sqlite3, &source, &sql), "{what}: {table}");
        }
        assert_eq!(shell(&sqlite3, &db, "SELECT * FROM named ORDER BY id"), shell(&sqlite3, &source, "SELECT * FROM named ORDER BY id"), "{what}");
        let schema = "SELECT type, name, tbl_name FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY name";
        assert_eq!(
            shell(&sqlite3, &db, schema),
            "table|child|child\nindex|child_parent|child\ntrigger|child_touch|child\ntable|kept|kept\nview|kept_named|kept_named\nview|kept_view|kept_view\nview|named|named\ntable|parent|parent\n",
            "{what}"
        );
        assert_eq!(shell(&sqlite3, &db, "SELECT k, v, p FROM kept"), "1|mine|1\n", "{what}: the table the file does not make");
        assert_eq!(shell(&sqlite3, &db, "SELECT * FROM kept_named"), "mine|one\n", "{what}: its view reads the new parent");
        let counters = shell(&sqlite3, &db, "SELECT name, seq FROM sqlite_sequence ORDER BY name");
        assert_eq!(counters, "child|3\nkept|2\n", "{what}: the counter of the table the file does not make is kept");
        assert_eq!(shell(&sqlite3, &db, "PRAGMA foreign_key_check"), "", "{what}");
    }
    drop(s);
}

/// A failure at any point leaves the database as it was, byte for byte of its content: a
/// statement the server rejects as the file's first, between its tables, or after the file's
/// objects were dropped and made again (its last), a
/// statement the allowlist refuses, a cut file, and a file that fills a table it does not make.
#[test]
fn a_failing_replace_leaves_the_database_as_it_was() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, TARGET);
    let before = content(&sqlite3, &db);
    let text = std::fs::read_to_string(&dump).unwrap();
    let at = text.rfind("COMMIT;").unwrap();
    let inside = |extra: &str| format!("{}{extra}\n{}", &text[..at], &text[at..]);
    let dir = dump.parent().unwrap().to_path_buf();
    // Before the file's first statement after its BEGIN, and between its tables.
    let before_at = |mark: &str, extra: &str| {
        let at = text.find(mark).unwrap();
        format!("{}{extra}\n{}", &text[..at], &text[at..])
    };
    let cases = [
        ("rejected first", before_at("CREATE TABLE parent", "INSERT INTO parent VALUES (1, 'first', NULL);"), "server"),
        ("rejected middle", before_at("CREATE TABLE child", "INSERT INTO parent VALUES (1, 'twice', NULL);"), "server"),
        ("rejected", inside("INSERT INTO parent VALUES (1, 'twice', NULL);"), "server"),
        ("refused", inside("ATTACH DATABASE ':memory:' AS m;"), "dumpRefused"),
        ("outside table", inside("INSERT INTO kept(v) VALUES ('theirs');"), "dumpRefused"),
        ("cut", text[..at].to_owned(), "dumpIncomplete"),
        // Last: it replaces.
        ("outside counter", inside("INSERT INTO sqlite_sequence VALUES ('kept', 0);"), ""),
    ];
    for (what, file_text, code) in cases {
        let file = dir.join(format!("{}.sql", what.replace(' ', "_")));
        std::fs::write(&file, &file_text).unwrap();
        match replace(&mut s, &file) {
            Err(e) => assert!(code.is_empty() || e.code() == code, "{what}: {e} [{}] {}", e.code(), e.data()),
            Ok(done) if code.is_empty() => {
                // A counter the file sets for a table it does not make is not taken.
                assert_eq!(shell(&sqlite3, &db, "SELECT seq FROM sqlite_sequence WHERE name = 'kept'"), "2\n", "{what}: {done}");
                continue;
            }
            Ok(done) => panic!("{what}: replaced: {done}"),
        }
        assert_eq!(content(&sqlite3, &db), before, "{what}: the database changed");
    }
}

/// What the file makes cannot take along what it does not make: an index or a trigger of the
/// database on a table the file replaces, and an object of the file's name but another kind,
/// are refused before anything changes, each named.
#[test]
fn what_a_drop_would_take_along_is_refused_before_anything_changes() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    for (extra, named) in [
        ("CREATE INDEX parent_name ON parent(name);", "parent_name"),
        ("CREATE TRIGGER parent_log AFTER INSERT ON parent BEGIN INSERT INTO kept(v) VALUES ('log'); END;", "parent_log"),
        ("DROP VIEW kept_view; CREATE TABLE named(x); INSERT INTO named VALUES (1);", "named"),
    ] {
        let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{extra}"));
        let before = content(&sqlite3, &db);
        let e = refused(replace(&mut s, &dump), extra);
        assert_eq!(e.code(), "replaceRefused", "{extra}: {e} {}", e.data());
        assert!(e.data().to_string().contains(named), "{extra}: {}", e.data());
        assert_eq!(content(&sqlite3, &db), before, "{extra}");
    }
}

/// Rows of a table the file does not make that the new rows leave referencing nothing fail the
/// replace (`foreignKeyFails`, naming the table and its parent), and the database is as it was.
#[test]
fn new_foreign_key_damage_fails() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    // `kept` row 1 references parent 5, which the file's parent lacks.
    let (mut s, db, dump) = with_target(&sqlite3, &TARGET.replace("('mine', 1)", "('mine', 5)"));
    let before = content(&sqlite3, &db);
    let e = refused(replace(&mut s, &dump), "dangling");
    assert_eq!(e.code(), "foreignKeyFails", "{e} {}", e.data());
    assert!(e.to_string().contains("kept") && e.to_string().contains("parent"), "{e}");
    assert_eq!(content(&sqlite3, &db), before);
}

/// A row that referenced nothing before the replace and still does is kept, and said
/// (`foreignKeyDamagedBefore`).
#[test]
fn old_foreign_key_damage_is_said() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, &TARGET.replace("('mine', 1)", "('mine', 99)"));
    assert_eq!(shell(&sqlite3, &db, "PRAGMA foreign_key_check"), "kept|1|parent|0\n");
    let done = replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    let warnings = done["warnings"].to_string();
    assert!(warnings.contains("foreignKeyDamagedBefore"), "{done}");
    assert!(!warnings.contains("foreignKeyDamagedInFile"), "{done}");
    assert_eq!(shell(&sqlite3, &db, "SELECT p FROM kept"), "99\n");
}

/// A view of the database that read before and that the new tables break fails the replace
/// (`viewBroken`, naming it), the database as it was; a view that did not read before is said
/// (`viewBrokenBefore`) and the replace goes on. Every row of the database still references a
/// row after this file, so the view is the only thing the replace breaks.
#[test]
fn a_broken_view_fails_and_one_broken_before_is_said() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    // The database's parent has a column `gone` the file's parent lacks.
    let broken = format!("{TARGET}ALTER TABLE parent ADD COLUMN gone TEXT; CREATE VIEW reads_gone AS SELECT gone FROM parent;");
    let (mut s, db, dump) = with_target(&sqlite3, &broken);
    let before = content(&sqlite3, &db);
    let e = refused(replace(&mut s, &dump), "view");
    assert_eq!(e.code(), "viewBroken", "{e} {}", e.data());
    assert!(e.to_string().contains("reads_gone"), "{e} [{}] {}", e.code(), e.data());
    assert_eq!(content(&sqlite3, &db), before);
    // Broken before: said.
    let (mut s, _, dump) =
        with_target(&sqlite3, &format!("{TARGET}CREATE TABLE gone(x); CREATE VIEW reads_gone AS SELECT x FROM gone; DROP TABLE gone;"));
    let done = replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert!(done["warnings"].to_string().contains("viewBrokenBefore"), "{done}");
}

/// A transaction open on dbee's own query connection refuses the replace before it starts
/// (`replaceRefused`); another program holding a write transaction on the file makes the
/// replace's `BEGIN IMMEDIATE` wait its turn and then fail, changing nothing. A read-only file is
/// refused, unchanged.
#[test]
fn a_file_held_or_read_only_is_left_as_it_was() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, TARGET);
    let before = content(&sqlite3, &db);
    s.run_blocking("tab.newQuery", json!({ "text": "BEGIN; INSERT INTO kept(v) VALUES ('held');" }), T).unwrap();
    s.run_blocking("query.run", json!({}), T).unwrap_or_else(|e| panic!("{e}"));
    let e = refused(replace(&mut s, &dump), "own transaction");
    assert_eq!(e.code(), "replaceRefused", "{e} {}", e.data());
    s.run_blocking("query.rollback", json!({}), T).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(content(&sqlite3, &db), before);

    // The shell holds a write transaction until its input ends.
    let mut holder = Command::new(&sqlite3).arg(&db).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        let input = holder.stdin.as_mut().unwrap();
        input.write_all(b"BEGIN IMMEDIATE;\nINSERT INTO kept(v) VALUES ('shell');\n").unwrap();
        input.flush().unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    let e = refused(replace(&mut s, &dump), "held by another program");
    assert!(!e.code().is_empty(), "{e} [{}] {}", e.code(), e.data());
    drop(holder.stdin.take());
    holder.wait().unwrap();
    assert_eq!(content(&sqlite3, &db), before);

    let (mut s, db, dump) = with_target(&sqlite3, TARGET);
    let before = content(&sqlite3, &db);
    let mut perms = std::fs::metadata(&db).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o444);
    std::fs::set_permissions(&db, perms).unwrap();
    let e = refused(replace(&mut s, &dump), "read-only");
    assert!(!e.code().is_empty(), "{e}");
    assert_eq!(content(&sqlite3, &db), before);
}

/// A database in WAL mode is replaced as one transaction too: a reader of dbee's other
/// connection sees the old objects until the COMMIT, and the new ones after it.
#[test]
fn a_wal_database_is_replaced_whole() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, &format!("PRAGMA journal_mode = WAL;{TARGET}"));
    let done = replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} {}", e.data()));
    assert_eq!(done["into"], "replace");
    assert_eq!(shell(&sqlite3, &db, "SELECT name FROM parent ORDER BY id"), "one\ntwo's\n");
    assert_eq!(shell(&sqlite3, &db, "PRAGMA journal_mode"), "wal\n");
}

/// The source's shell dump with `n` more rows of `parent` before its last `COMMIT;`: a file the
/// replace takes a while over.
fn long_dump(dump: &Path, n: u32) -> PathBuf {
    let text = std::fs::read_to_string(dump).unwrap();
    let at = text.rfind("COMMIT;").unwrap();
    let mut out = String::with_capacity(text.len() + n as usize * 48);
    out.push_str(&text[..at]);
    for i in 0..n {
        out.push_str(&format!("INSERT INTO parent VALUES({}, 'row {i} of many', NULL);\n", 1000 + i));
    }
    out.push_str(&text[at..]);
    let long = dump.with_file_name("long.sql");
    std::fs::write(&long, out).unwrap();
    long
}

/// Waits (at most 60 s) until `db`'s rollback journal is there: the replace has begun writing.
fn journal_appears(db: &Path) -> PathBuf {
    let journal = PathBuf::from(format!("{}-journal", db.display()));
    let began = std::time::Instant::now();
    while !journal.exists() {
        assert!(began.elapsed() < std::time::Duration::from_secs(60), "no journal within 60 s");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    journal
}

/// A cancel while the file runs: the replace ends cancelled and the database is as it was.
#[test]
fn a_cancelled_replace_leaves_the_database_as_it_was() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, TARGET);
    let before = content(&sqlite3, &db);
    let long = long_dump(&dump, 400_000);
    let token = token_of(&mut s, &long);
    let job = match s.execute("database.import", json!({ "path": long, "into": "replace", "confirmed": token })) {
        Ok(dbee_engine::Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    };
    journal_appears(&db);
    s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
    let e = match s.wait(job, T) {
        Ok(done) => panic!("not cancelled: {done}"),
        Err(e) => e,
    };
    assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
    assert_eq!(content(&sqlite3, &db), before);
}

/// The replace run by the kill test's child process, which the parent kills while it writes.
/// Does nothing unless the parent set `DBEE_REPLACE_CHILD` to the database and the dump.
#[test]
fn child_of_the_kill_test() {
    let Ok(paths) = std::env::var("DBEE_REPLACE_CHILD") else { return };
    let (db, dump) = paths.split_once('\n').unwrap();
    let mut s = session();
    let id =
        save(&mut s, ConnectionConfig { name: "target".into(), kind: DbKind::Sqlite, file: Some(db.into()), ..ConnectionConfig::default() }, None);
    open(&mut s, json!({ "id": id }));
    let token = token_of(&mut s, Path::new(dump));
    let _ = s.run_blocking("database.import", json!({ "path": dump, "into": "replace", "confirmed": token }), std::time::Duration::from_secs(300));
}

/// dbee killed while the replace writes: the next open of the file finds the database as it was
/// (SQLite rolls the unfinished transaction back from its journal).
#[test]
fn a_killed_replace_leaves_the_database_as_it_was() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (_s, db, dump) = with_target(&sqlite3, TARGET);
    let before = content(&sqlite3, &db);
    let long = long_dump(&dump, 1_000_000);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_of_the_kill_test", "--nocapture", "--test-threads=1"])
        .env("DBEE_REPLACE_CHILD", format!("{}\n{}", db.display(), long.display()))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let journal = journal_appears(&db);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(journal.exists(), "the replace ended before the kill: the test proves nothing");
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(content(&sqlite3, &db), before);
}

fn inspect(s: &mut TestSession, path: &Path) -> Json {
    s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap_or_else(|e| panic!("inspectFile: {e} [{}] {}", e.code(), e.data()))
}

fn replace_confirmed(s: &mut TestSession, path: &Path, token: &Json) -> Result<Json, EngineError> {
    s.run_blocking("database.import", json!({ "path": path, "into": "replace", "confirmed": token }), T)
}

#[track_caller]
fn changed_since_inspected(r: Result<Json, EngineError>, what: &str) {
    let e = refused(r, what);
    assert_eq!((e.code(), &e.data()["whatToDo"]["code"]), ("replaceRefused", &json!("changedSinceInspected")), "{what}: {e} {}", e.data());
    assert!(e.to_string().ends_with("nothing was imported."), "{what}: {e}");
}

/// `database.inspectFile` on an open SQLite database says what a replace with a SQLite dump
/// does: the objects the file makes, those the database has, the tables whose rows go, the
/// triggers on them, nothing refused, and a token; the same file and database give the same
/// token, and the import confirmed with it runs. The token does not run a second replace: the
/// database changed.
#[test]
fn inspect_file_says_what_the_replace_does_and_its_token_runs_it() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, TARGET);
    let facts = inspect(&mut s, &dump);
    let r = &facts["replaces"];
    assert_eq!(names(&r["objects"]), ["main.child", "main.child_parent", "main.child_touch", "main.named", "main.parent"], "{facts}");
    assert_eq!(names(&r["existed"]), ["main.child", "main.parent"], "{r}");
    assert_eq!(names(&r["rowsOf"]), ["main.child", "main.parent"], "{r}");
    assert_eq!((&r["refused"], &r["triggers"], &r["triggerCount"], &r["lost"]), (&json!([]), &json!([]), &json!(0), &json!([])), "{r}");
    assert_eq!((&r["schema"], &r["tables"], &r["rules"], &r["policies"]), (&json!(""), &json!([]), &json!([]), &json!([])), "{r}");
    let token = r["token"].clone();
    assert!(token.as_str().is_some_and(|t| t.len() == 16 && t.chars().all(|c| c.is_ascii_hexdigit())), "{r}");
    assert_eq!(inspect(&mut s, &dump)["replaces"]["token"], token, "the same file and database");
    let done = replace_confirmed(&mut s, &dump, &token).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(done["into"], "replace", "{done}");
    assert_eq!(shell(&sqlite3, &db, "SELECT name FROM parent ORDER BY id"), "one\ntwo's\n");
    let before = content(&sqlite3, &db);
    changed_since_inspected(replace_confirmed(&mut s, &dump, &token), "a second replace");
    changed_since_inspected(replace_confirmed(&mut s, &dump, &json!("0123456789abcdef")), "a token dbee never gave");
    assert_eq!(content(&sqlite3, &db), before);
}

/// What a replace would refuse and the triggers on the tables it replaces are said before it
/// runs, each named.
#[test]
fn inspect_file_names_what_the_replace_refuses_and_the_triggers() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let extra = "CREATE INDEX parent_name ON parent(name);\
        CREATE TRIGGER parent_log AFTER INSERT ON parent BEGIN INSERT INTO kept(v) VALUES ('log'); END;";
    let (mut s, _db, dump) = with_target(&sqlite3, &format!("{TARGET}{extra}"));
    let r = inspect(&mut s, &dump)["replaces"].clone();
    assert_eq!(
        r["refused"],
        json!([
            { "kind": "index", "schema": "main", "name": "parent_name", "dependsOn": "main.parent" },
            { "kind": "trigger", "schema": "main", "name": "parent_log", "dependsOn": "main.parent" },
        ]),
        "{r}"
    );
    assert_eq!((&r["triggers"], &r["triggerCount"]), (&json!([{ "table": "main.parent", "name": "parent_log" }]), &json!(1)), "{r}");
    let e = refused(replace_confirmed(&mut s, &dump, &r["token"]), "refused");
    assert_eq!(e.data()["whatToDo"]["code"], "exportDependents", "{e} {}", e.data());
}

/// A replace confirmed with an inspection's token is refused, changing nothing, when the
/// database or the file is no longer what was inspected: a table added, rows added to a table
/// the file replaces, an index added to a table it does not make, other bytes in the file (with
/// its modification time put back), a file with one line more.
#[test]
fn a_confirmed_replace_is_refused_when_the_database_or_the_file_changed() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    for change in ["CREATE TABLE added(x);", "INSERT INTO parent VALUES (7, 'seven');", "CREATE INDEX kept_v ON kept(v);"] {
        let (mut s, db, dump) = with_target(&sqlite3, TARGET);
        let token = inspect(&mut s, &dump)["replaces"]["token"].clone();
        shell(&sqlite3, &db, change);
        let before = content(&sqlite3, &db);
        changed_since_inspected(replace_confirmed(&mut s, &dump, &token), change);
        assert_eq!(content(&sqlite3, &db), before, "{change}");
    }
    let edits: [(&str, fn(&str) -> String); 2] = [
        ("other bytes", |t: &str| t.replacen("'one'", "'onE'", 1)),
        ("a line more", |t: &str| t.replacen("COMMIT;", "-- one line more\nCOMMIT;", 1)),
    ];
    for (what, edit) in edits {
        let (mut s, db, dump) = with_target(&sqlite3, TARGET);
        let token = inspect(&mut s, &dump)["replaces"]["token"].clone();
        let modified = std::fs::metadata(&dump).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&dump).unwrap();
        let edited = edit(&text);
        assert_ne!(edited, text, "{what}");
        std::fs::write(&dump, edited).unwrap();
        std::fs::File::options().write(true).open(&dump).unwrap().set_modified(modified).unwrap();
        let before = content(&sqlite3, &db);
        changed_since_inspected(replace_confirmed(&mut s, &dump, &token), what);
        assert_eq!(content(&sqlite3, &db), before, "{what}");
    }
}

/// The database's whole content another way than [`content`]: its schema text and every
/// table's rows, ordered by their first column.
fn schema_and_rows(sqlite3: &Path, db: &Path) -> String {
    let mut out = shell(sqlite3, db, "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name");
    for t in shell(sqlite3, db, "SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name").lines() {
        out.push_str(&format!("-- {t}\n"));
        out.push_str(&shell(sqlite3, db, &format!("SELECT * FROM \"{}\" ORDER BY 1", t.replace('"', "\"\""))));
    }
    out
}

/// A trigger of a table the file does not make whose body reads a column of a table the file
/// replaces, which the file's table lacks: the replace would leave the trigger failing at the
/// next write of its table, so it fails (`triggerBroken`, naming the table and the trigger) and
/// the database is as it was. A trigger that reads what the file's table still has goes on
/// working.
#[test]
fn a_trigger_that_the_replace_breaks_fails_it() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let reads_gone = "ALTER TABLE parent ADD COLUMN gone TEXT;\
        CREATE TRIGGER kept_reads AFTER INSERT ON kept BEGIN UPDATE kept SET v = (SELECT gone FROM parent WHERE id = new.p) WHERE k = new.k; END;";
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{reads_gone}"));
    let before = schema_and_rows(&sqlite3, &db);
    let e = refused(replace(&mut s, &dump), "trigger");
    assert_eq!(e.code(), "triggerBroken", "{e} {}", e.data());
    assert_eq!((&e.data()["table"], &e.data()["triggers"]), (&json!("main.kept"), &json!(["kept_reads"])), "{e} {}", e.data());
    assert_eq!(schema_and_rows(&sqlite3, &db), before);

    let reads_name =
        "CREATE TRIGGER kept_reads AFTER INSERT ON kept BEGIN UPDATE kept SET v = (SELECT name FROM parent WHERE id = new.p) WHERE k = new.k; END;";
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{reads_name}"));
    replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    shell(&sqlite3, &db, "INSERT INTO kept(v, p) VALUES ('x', 2)");
    assert_eq!(shell(&sqlite3, &db, "SELECT v FROM kept WHERE p = 2"), "two's\n", "the trigger reads the file's parent");
}

/// A table the file does not make whose foreign key points at a table it replaces, with
/// `ON DELETE CASCADE` and with `ON DELETE SET NULL`: the replace drops and makes the parent again
/// with foreign keys off on its connection, so the `DROP TABLE` deletes no row of the outside
/// table and sets none to NULL; every outside row is as it was.
#[test]
fn a_drop_of_a_referenced_table_takes_no_outside_row_along() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let outside = "CREATE TABLE casc(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id) ON DELETE CASCADE);\
        CREATE TABLE nulled(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id) ON DELETE SET NULL);\
        INSERT INTO casc VALUES (1, 1), (2, 1);\
        INSERT INTO nulled VALUES (1, 1);";
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{outside}"));
    // With foreign keys on, SQLite's DROP TABLE deletes the parent's rows first, and the
    // children's actions run: what the replace must not do (the rows without such an action
    // are taken off the copy first, or the DROP fails).
    let copy = db.with_file_name("fk_on.sqlite");
    std::fs::copy(&db, &copy).unwrap();
    shell(&sqlite3, &copy, "DELETE FROM child; UPDATE kept SET p = NULL; PRAGMA foreign_keys = ON; DROP TABLE parent;");
    assert_eq!(shell(&sqlite3, &copy, "SELECT count(*) FROM casc; SELECT p IS NULL FROM nulled;"), "0\n1\n");

    replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(shell(&sqlite3, &db, "SELECT * FROM casc ORDER BY id"), "1|1\n2|1\n");
    assert_eq!(shell(&sqlite3, &db, "SELECT * FROM nulled"), "1|1\n");
    assert_eq!(shell(&sqlite3, &db, "PRAGMA foreign_key_check"), "");
}

/// Tables of other shapes made by the file, each already in the database with other rows:
/// `WITHOUT ROWID`, with generated columns (stored and virtual), and an FTS5 table with its
/// shadow tables. The replace makes each as the source has it, rows, generated values and full
/// text index alike, and the table the file does not make keeps its rows. The shell's dump of an
/// FTS5 table writes `sqlite_schema` under `PRAGMA writable_schema`, which the allowlist refuses:
/// that file is refused with the whole database as it was.
#[test]
fn other_table_shapes_are_replaced_whole() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    for (what, make, old, new, read) in [
        (
            "without rowid",
            "CREATE TABLE w(k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID;",
            "INSERT INTO w VALUES ('old', 9);",
            "INSERT INTO w VALUES ('a', 1), ('b', 2);",
            "SELECT * FROM w ORDER BY k",
        ),
        (
            "generated",
            "CREATE TABLE g(a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) STORED, c TEXT AS (a || 'x') VIRTUAL);",
            "INSERT INTO g(a) VALUES (9);",
            "INSERT INTO g(a) VALUES (1), (2);",
            "SELECT a, b, c FROM g ORDER BY a",
        ),
        (
            "fts5",
            "CREATE VIRTUAL TABLE ft USING fts5(body);",
            "INSERT INTO ft VALUES ('old hello');",
            "INSERT INTO ft VALUES ('hello world'), ('other text');",
            "SELECT rowid, body FROM ft WHERE ft MATCH 'hello OR other OR old' ORDER BY rowid",
        ),
    ] {
        let (mut s, db, _) = with_target(&sqlite3, &format!("{TARGET}{make}{old}"));
        let dir = db.parent().unwrap().to_path_buf();
        let src = dir.join("shape.sqlite");
        shell(&sqlite3, &src, &format!("{make}{new}"));
        let dump = dir.join("shape.sql");
        std::fs::write(&dump, shell(&sqlite3, &src, ".dump")).unwrap();
        let kept = shell(&sqlite3, &db, "SELECT * FROM kept");
        let before = schema_and_rows(&sqlite3, &db);
        // The inspection says at once why the file cannot replace, in the words the replace
        // then refuses it with, and still answers the token that lets the replace say it.
        let facts = inspect(&mut s, &dump);
        let said = facts["replaces"].clone();
        let blocked = said["blocked"]["message"].as_str().unwrap_or_default().to_owned();
        if what == "fts5" {
            assert!(!blocked.is_empty(), "{what}: the inspection does not say why: {facts}");
            assert!(said["token"].as_str().is_some_and(|t| !t.is_empty()), "{what}: {said}");
        } else {
            assert!(said["blocked"].is_null(), "{what}: {said}");
        }
        match replace(&mut s, &dump) {
            Err(e) if what == "fts5" => {
                assert_eq!(e.code(), "dumpRefused", "{what}: {e} {}", e.data());
                assert!(e.to_string().starts_with(blocked.trim_end_matches('.')), "{what}: {e} / {blocked}");
                assert_eq!(schema_and_rows(&sqlite3, &db), before, "{what}");
            }
            Ok(done) if what == "fts5" => panic!("{what}: the shell's writable_schema dump replaced: {done}"),
            Ok(_) => {
                assert_eq!(shell(&sqlite3, &db, read), shell(&sqlite3, &src, read), "{what}");
                assert_eq!(shell(&sqlite3, &db, "PRAGMA integrity_check"), "ok\n", "{what}");
                assert_eq!(shell(&sqlite3, &db, "SELECT * FROM kept"), kept, "{what}");
            }
            Err(e) => panic!("{what}: {e} [{}] {}", e.code(), e.data()),
        }
    }
}

/// dbee's own export of an FTS5 table (`CREATE VIRTUAL TABLE` and its rows, no shadow tables)
/// replaces the database's FTS5 table, its shadow tables and its index with the source's.
#[test]
fn dbee_export_of_an_fts5_table_replaces_it() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, _) = with_target(&sqlite3, &format!("{TARGET}CREATE VIRTUAL TABLE ft USING fts5(body); INSERT INTO ft VALUES ('old hello');"));
    let dir = db.parent().unwrap().to_path_buf();
    let src = dir.join("fts.sqlite");
    shell(&sqlite3, &src, "CREATE VIRTUAL TABLE ft USING fts5(body); INSERT INTO ft VALUES ('hello world'), ('other text');");
    let ours = dir.join("fts.sql");
    {
        let mut from = session();
        let id = save(
            &mut from,
            ConnectionConfig { name: "fts".into(), kind: DbKind::Sqlite, file: Some(src.clone()), ..ConnectionConfig::default() },
            None,
        );
        open(&mut from, json!({ "id": id }));
        from.run_blocking("database.export", json!({ "path": ours }), T).unwrap_or_else(|e| panic!("export: {e} {}", e.data()));
    }
    let kept = shell(&sqlite3, &db, "SELECT * FROM kept");
    replace(&mut s, &ours).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    let read = "SELECT rowid, body FROM ft WHERE ft MATCH 'hello OR other OR old' ORDER BY rowid";
    assert_eq!(shell(&sqlite3, &db, read), shell(&sqlite3, &src, read));
    let names = "SELECT type, name FROM sqlite_schema WHERE name LIKE 'ft%' ORDER BY name";
    assert_eq!(shell(&sqlite3, &db, names), shell(&sqlite3, &src, names));
    assert_eq!(shell(&sqlite3, &db, "INSERT INTO ft(ft) VALUES ('integrity-check'); PRAGMA integrity_check"), "ok\n");
    assert_eq!(shell(&sqlite3, &db, "SELECT * FROM kept"), kept);
}

/// A WAL database with another program reading in an open transaction: the replace runs beside
/// the reader and commits, and the reader's open transaction goes on reading the rows it began
/// with (WAL keeps its snapshot), then sees the replaced ones in its next transaction.
#[test]
fn a_wal_database_with_a_reader_is_replaced() {
    use std::io::{BufRead, Write};
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, &format!("PRAGMA journal_mode = WAL;{TARGET}"));
    let mut reader = Command::new(&sqlite3).arg(&db).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut input = reader.stdin.take().unwrap();
    let mut output = std::io::BufReader::new(reader.stdout.take().unwrap());
    let mut ask = |sql: &str| {
        writeln!(input, "{sql}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        line
    };
    assert_eq!(ask("BEGIN; SELECT group_concat(name, ',') FROM parent;"), "old one,old five\n");
    replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(ask("SELECT group_concat(name, ',') FROM parent;"), "old one,old five\n", "the reader's snapshot");
    assert_eq!(ask("COMMIT; SELECT group_concat(name, ',') FROM parent;"), "one,two's\n", "the reader's next transaction");
    drop(input);
    reader.wait().unwrap();
    assert_eq!(shell(&sqlite3, &db, "PRAGMA integrity_check"), "ok\n");
}

/// `PRAGMA foreign_key_check` gives no rowid for a row of a `WITHOUT ROWID` table: an outside
/// such table with one row that referenced nothing before must not hide a second row the file's
/// rows leave referencing nothing. That fails the replace (`foreignKeyFails`), the database as it
/// was; the old row alone passes, said (`foreignKeyDamagedBefore`).
#[test]
fn a_new_dangling_row_of_a_without_rowid_table_is_not_hidden_by_an_old_one() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let outside = "CREATE TABLE wr(k TEXT PRIMARY KEY, p INTEGER REFERENCES parent(id)) WITHOUT ROWID;\
        INSERT INTO wr VALUES ('old', 99), ('fine', 1)";
    // The file's parent has 1 and 2: `lost` (5) references nothing after it.
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{outside}, ('lost', 5);"));
    assert_eq!(shell(&sqlite3, &db, "PRAGMA foreign_key_check(wr)"), "wr||parent|0\n");
    let before = schema_and_rows(&sqlite3, &db);
    let e = refused(replace(&mut s, &dump), "a new dangling row");
    assert_eq!(e.code(), "foreignKeyFails", "{e} {}", e.data());
    assert!(e.to_string().contains("wr"), "{e}");
    assert_eq!(schema_and_rows(&sqlite3, &db), before);

    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{outside};"));
    let done = replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert!(done["warnings"].to_string().contains("foreignKeyDamagedBefore"), "{done}");
    assert_eq!(shell(&sqlite3, &db, "SELECT k, p FROM wr ORDER BY k"), "fine|1\nold|99\n");
}

/// SQLite has one namespace for tables, views, indexes and triggers: a name the file makes that
/// the database gives to an index or trigger of a table the file does not make, or to an object
/// of another kind, is refused by name before anything changes, whatever the ASCII case and
/// quoting of either name. Only an index or trigger on a table the file replaces is dropped.
#[test]
fn a_name_the_file_makes_never_drops_an_outside_object() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    for (extra, named) in [
        // The file makes the index child_parent on child and the trigger child_touch on child.
        ("CREATE INDEX child_parent ON kept(v);", "child_parent"),
        ("CREATE INDEX \"Child_Parent\" ON kept(v);", "Child_Parent"),
        ("CREATE TRIGGER child_touch AFTER INSERT ON kept BEGIN SELECT 1; END;", "child_touch"),
        ("CREATE TRIGGER [CHILD_TOUCH] AFTER INSERT ON kept BEGIN SELECT 1; END;", "CHILD_TOUCH"),
        // The file makes the view named; the database has a table of that name.
        ("DROP VIEW kept_view; CREATE TABLE `NAMED`(x); INSERT INTO named VALUES (1);", "NAMED"),
    ] {
        let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{extra}"));
        let before = schema_and_rows(&sqlite3, &db);
        let said = inspect(&mut s, &dump)["replaces"]["refused"].to_string();
        assert!(said.contains(named), "{extra}: inspectFile: {said}");
        let e = refused(replace(&mut s, &dump), extra);
        assert_eq!(e.code(), "replaceRefused", "{extra}: {e} {}", e.data());
        assert!(e.data().to_string().contains(named), "{extra}: {}", e.data());
        assert_eq!(schema_and_rows(&sqlite3, &db), before, "{extra}");
    }
    // The file makes the table parent; the database has a view "PARENT" and no such table.
    let target = "CREATE TABLE other(x); CREATE VIEW \"PARENT\" AS SELECT x FROM other;";
    let (mut s, db, dump) = with_target(&sqlite3, target);
    let before = schema_and_rows(&sqlite3, &db);
    let e = refused(replace(&mut s, &dump), "a view named like the file's table");
    assert_eq!(e.code(), "replaceRefused", "{e} {}", e.data());
    assert!(e.data().to_string().contains("PARENT"), "{}", e.data());
    assert_eq!(schema_and_rows(&sqlite3, &db), before);
}

/// `PRAGMA user_version` and `application_id` belong to the whole database. A file that makes only
/// some of the database's tables does not set them: the database's values stay, and the answer
/// says the file's were not applied. A file that makes every table applies them; `replaces` and
/// the result say so.
#[test]
fn a_file_of_some_tables_keeps_the_database_s_user_version() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, _) = with_target(&sqlite3, &format!("{TARGET}PRAGMA application_id = 11;"));
    let dir = db.parent().unwrap().to_path_buf();
    let src = dir.join("versioned.sqlite");
    shell(&sqlite3, &src, &format!("{SOURCE}PRAGMA user_version = 7; PRAGMA application_id = 22;"));
    let ours = dir.join("versioned.sql");
    {
        let mut from = session();
        let id = save(
            &mut from,
            ConnectionConfig { name: "v".into(), kind: DbKind::Sqlite, file: Some(src.clone()), ..ConnectionConfig::default() },
            None,
        );
        open(&mut from, json!({ "id": id }));
        from.run_blocking("database.export", json!({ "path": ours }), T).unwrap_or_else(|e| panic!("export: {e} {}", e.data()));
    }
    let done = replace(&mut s, &ours).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(shell(&sqlite3, &db, "PRAGMA user_version; PRAGMA application_id;"), "3\n11\n", "the table kept is not the file's: {done}");
    assert!(done["warnings"].to_string().contains("PRAGMA user_version = 7 was not applied"), "{done}");
    assert_eq!(done["settings"][0], json!({ "name": "user_version", "was": "3", "file": "7", "applied": false }), "{done}");

    // A file that makes every table of the database sets them, and says so before and after.
    let only = "CREATE TABLE parent(id INTEGER PRIMARY KEY, name TEXT NOT NULL); CREATE TABLE child(id INTEGER PRIMARY KEY, note TEXT);\
        PRAGMA user_version = 3;";
    let (mut s, db, _) = with_target(&sqlite3, only);
    let said = inspect(&mut s, &ours)["replaces"].clone();
    assert_eq!(said["settings"][0], json!({ "name": "user_version", "was": "3", "file": "7", "applied": true }), "{said}");
    let done = replace_confirmed(&mut s, &ours, &said["token"]).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(shell(&sqlite3, &db, "PRAGMA user_version"), "7\n", "{done}");
    assert_eq!(done["settings"][0]["applied"], true, "{done}");
    assert!(!done["warnings"].to_string().contains("settingDropped"), "{done}");
}

/// The shell dump of the source with `extra` placed before the first statement that starts
/// with `mark`: a file of its own beside the dump.
fn with_extra(dump: &Path, mark: &str, extra: &str, name: &str) -> PathBuf {
    let text = std::fs::read_to_string(dump).unwrap();
    let at = text.find(mark).unwrap_or_else(|| panic!("no {mark} in the dump"));
    let file = dump.with_file_name(name);
    std::fs::write(&file, format!("{}{extra}\n{}", &text[..at], &text[at..])).unwrap();
    file
}

/// A file's index or trigger on a table it does not make is refused, also when the table is
/// named with `main.` before it, in any quoting and case: nothing changes.
#[test]
fn a_trigger_or_index_on_main_dot_an_outside_table_is_refused() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    for (i, extra) in [
        "CREATE TRIGGER tq AFTER DELETE ON main.kept BEGIN INSERT INTO parent VALUES (old.k, 'x', NULL); END;",
        "CREATE TRIGGER tq AFTER DELETE ON \"main\" . \"KEPT\" BEGIN SELECT 1; END;",
        "CREATE INDEX iq ON [main].[kept](v);",
    ]
    .into_iter()
    .enumerate()
    {
        let (mut s, db, dump) = with_target(&sqlite3, TARGET);
        let file = with_extra(&dump, "COMMIT;", extra, &format!("main{i}.sql"));
        let before = schema_and_rows(&sqlite3, &db);
        let e = refused(replace(&mut s, &file), extra);
        assert_eq!(e.code(), "dumpRefused", "{extra}: {e} {}", e.data());
        assert!(e.to_string().contains("kept"), "{extra}: {e}");
        assert_eq!(schema_and_rows(&sqlite3, &db), before, "{extra}");
    }
}

/// A file's trigger on its own table that comes before rows the file writes into that table
/// would run as they go in, with whatever its body writes: refused, naming the trigger and its
/// line, nothing changed. The same trigger after the rows (as the shell writes it) replaces.
#[test]
fn a_file_trigger_before_its_table_s_rows_is_refused() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let trigger = "CREATE TRIGGER tw AFTER INSERT ON child BEGIN DELETE FROM kept; INSERT INTO kept(v) VALUES ('theirs'); END;";
    let (mut s, db, dump) = with_target(&sqlite3, TARGET);
    let file = with_extra(&dump, "INSERT INTO child", trigger, "tw.sql");
    let before = schema_and_rows(&sqlite3, &db);
    let e = refused(replace(&mut s, &file), "a trigger before its table's rows");
    assert_eq!(e.code(), "dumpRefused", "{e} {}", e.data());
    assert!(e.to_string().contains("tw"), "{e} {}", e.data());
    assert_eq!(schema_and_rows(&sqlite3, &db), before);

    let after = with_extra(&dump, "COMMIT;", trigger, "tw_after.sql");
    replace(&mut s, &after).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(shell(&sqlite3, &db, "SELECT v FROM kept"), "mine\n", "the trigger did not run");
}

/// An outside table's `AUTOINCREMENT` counter is put back exactly as it was, of its own type,
/// after a file that clears every counter: a counter of `1000.0` stays `1000.0`.
#[test]
fn an_outside_counter_is_put_back_as_it_was() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}UPDATE sqlite_sequence SET seq = 1000.0 WHERE name = 'kept';"));
    assert!(std::fs::read_to_string(&dump).unwrap().contains("DELETE FROM sqlite_sequence;"));
    replace(&mut s, &dump).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(shell(&sqlite3, &db, "SELECT seq, typeof(seq) FROM sqlite_sequence WHERE name = 'kept'"), "1000.0|real\n");
}

/// The `INSTEAD OF` trigger of a view the file does not make, whose body writes a column of a
/// table the file replaces that the file's table lacks: the replace fails (`triggerBroken`,
/// naming the view and the trigger), the database as it was.
#[test]
fn a_view_s_trigger_that_the_replace_breaks_fails_it() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let view = "ALTER TABLE parent ADD COLUMN gone TEXT;\
        CREATE VIEW ov AS SELECT v FROM kept;\
        CREATE TRIGGER ovi INSTEAD OF INSERT ON ov BEGIN INSERT INTO parent(id, name, gone) VALUES (100, new.v, 'x'); END;";
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{view}"));
    let before = schema_and_rows(&sqlite3, &db);
    let e = refused(replace(&mut s, &dump), "a view's trigger");
    assert_eq!(e.code(), "triggerBroken", "{e} {}", e.data());
    assert_eq!((&e.data()["table"], &e.data()["triggers"]), (&json!("main.ov"), &json!(["ovi"])), "{}", e.data());
    assert_eq!(schema_and_rows(&sqlite3, &db), before);
}

/// The table an index or a trigger is on is part of what it is: the database's index or
/// trigger on a table the file replaces is made again only by the file's of that name on the
/// same table; one of that name on another of the file's tables is refused by name, nothing
/// changed.
#[test]
fn an_index_or_trigger_of_a_replaced_table_is_not_replaced_by_one_on_another_table() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    // The file makes child_parent and child_touch on child.
    for (extra, named) in [
        ("CREATE UNIQUE INDEX child_parent ON parent(name);", "child_parent"),
        ("CREATE TRIGGER child_touch AFTER UPDATE ON parent BEGIN SELECT 1; END;", "child_touch"),
    ] {
        let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{extra}"));
        let before = schema_and_rows(&sqlite3, &db);
        let said = inspect(&mut s, &dump)["replaces"]["refused"].to_string();
        assert!(said.contains(named), "{extra}: inspectFile: {said}");
        let e = refused(replace(&mut s, &dump), extra);
        assert_eq!(e.code(), "replaceRefused", "{extra}: {e} {}", e.data());
        assert!(e.data().to_string().contains(named), "{extra}: {}", e.data());
        assert_eq!(schema_and_rows(&sqlite3, &db), before, "{extra}");
    }
}

/// Keys of a `WITHOUT ROWID` table that differ only after a NUL are told apart: an old dangling
/// row `k\0 1` does not hide a new one `k\0 2`.
#[test]
fn without_rowid_keys_that_differ_after_a_nul_are_told_apart() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let outside = "CREATE TABLE wr(k TEXT PRIMARY KEY, p INTEGER REFERENCES parent(id)) WITHOUT ROWID;\
        INSERT INTO wr VALUES ('k' || char(0) || '1', 99), ('k' || char(0) || '2', 5);";
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{outside}"));
    let before = content(&sqlite3, &db);
    let e = refused(replace(&mut s, &dump), "a new dangling row behind a NUL");
    assert_eq!(e.code(), "foreignKeyFails", "{e} {}", e.data());
    assert_eq!(content(&sqlite3, &db), before);
}

/// More rows referencing nothing before the replace than dbee compares, and one new: the replace
/// is refused, saying how many there were and how many dbee compares, nothing changed; it never
/// calls rows it did not compare old damage. With a rowid and without one.
#[test]
fn more_dangling_rows_than_compared_refuse_the_replace() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    for table in [
        "CREATE TABLE many(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id));",
        "CREATE TABLE many(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id)) WITHOUT ROWID;",
    ] {
        let fill = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10001) INSERT INTO many SELECT i, 99 FROM n;\
            INSERT INTO many VALUES (20000, 5);";
        let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{table}{fill}"));
        let before = content(&sqlite3, &db);
        let e = refused(replace(&mut s, &dump), table);
        assert_eq!(e.code(), "replaceRefused", "{table}: {e} {}", e.data());
        assert!(e.to_string().contains("10001 rows of this database") && e.to_string().contains("10000"), "{table}: {e}");
        assert_eq!(content(&sqlite3, &db), before, "{table}");
    }
}

/// As many rows referencing nothing as dbee compares, and the file adds one: the replace is
/// refused saying how many there are after the file's statements and how many before, nothing
/// changed. A database already past that number: `inspectFile`'s `replaces.blocked` says so
/// before anything runs.
#[test]
fn past_the_compared_rows_the_refusal_counts_before_and_after_and_inspect_says_it_first() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let many = "CREATE TABLE many(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id));\
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000) INSERT INTO many SELECT i, 99 FROM n;";
    let (mut s, db, dump) = with_target(&sqlite3, &format!("{TARGET}{many}"));
    assert_eq!(inspect(&mut s, &dump)["replaces"]["blocked"], Json::Null);
    let file = with_extra(&dump, "CREATE TRIGGER", "INSERT INTO child VALUES (100, 77, 'references nothing', NULL);", "orphan.sql");
    let before = content(&sqlite3, &db);
    let e = refused(replace(&mut s, &file), "orphan");
    assert_eq!(e.code(), "replaceRefused", "{e} {}", e.data());
    assert!(e.to_string().contains("10001 rows reference nothing") && e.to_string().contains("(10000 before)"), "{e}");
    assert_eq!(content(&sqlite3, &db), before);
    shell(&sqlite3, &db, "INSERT INTO many VALUES (10001, 99);");
    let r = inspect(&mut s, &dump)["replaces"].clone();
    assert_eq!(r["blocked"]["code"], "fixForeignKeys", "{r}");
    assert!(r["blocked"]["message"].as_str().unwrap().starts_with("10001 rows of this database reference nothing"), "{r}");
}

/// An FTS5 table's shadow tables (`f_data`, `f_idx`, …) are made by its `CREATE VIRTUAL TABLE`,
/// not by a statement of the file: a file that makes every table of the database, an FTS5 table
/// among them, sets the database's `user_version`.
#[test]
fn a_file_that_makes_an_fts5_table_and_every_other_sets_the_user_version() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, db, _) = with_target(&sqlite3, "CREATE VIRTUAL TABLE f USING fts5(body); INSERT INTO f VALUES('hello'); PRAGMA user_version=3;");
    let file = db.parent().unwrap().join("fts_uv.sql");
    std::fs::write(&file, "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE VIRTUAL TABLE f USING fts5(body);\nINSERT INTO f VALUES('bye');\nPRAGMA user_version=5;\nCOMMIT;\n").unwrap();
    let done = replace(&mut s, &file).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(shell(&sqlite3, &db, "PRAGMA user_version"), "5\n", "{done}");
    assert!(!done["warnings"].to_string().contains("settingDropped"), "{done}");
    assert_eq!(shell(&sqlite3, &db, "SELECT body FROM f"), "bye\n");
}

/// The rows an import counts are the rows its file puts into tables: not the AUTOINCREMENT
/// counters (`sqlite_sequence`) or the statistics (`sqlite_stat1`) a dump also writes, which are
/// SQLite's own. Seven rows are seven, from the shell's `.dump` and from dbee's export, into a new
/// file and as a replace alike.
#[test]
fn the_rows_counted_are_the_rows_of_the_file_s_tables() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, _, _) = with_target(&sqlite3, TARGET);
    let dir = s.home.home.join("dbs");
    let src = dir.join("counted.sqlite");
    shell(
        &sqlite3,
        &src,
        "CREATE TABLE counted(id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT); CREATE INDEX counted_a ON counted(a);\
         INSERT INTO counted(a) VALUES ('1'), ('2'), ('3'), ('4'), ('5'), ('6'), ('7'); ANALYZE;",
    );
    let theirs = dir.join("counted-shell.sql");
    std::fs::write(&theirs, shell(&sqlite3, &src, ".dump")).unwrap();
    let ours = dir.join("counted-dbee.sql");
    {
        let mut from = session();
        let id = save(
            &mut from,
            ConnectionConfig { name: "c".into(), kind: DbKind::Sqlite, file: Some(src.clone()), ..ConnectionConfig::default() },
            None,
        );
        open(&mut from, json!({ "id": id }));
        from.run_blocking("database.export", json!({ "path": ours }), T).unwrap_or_else(|e| panic!("export: {e} {}", e.data()));
    }
    for (n, dump) in [&theirs, &ours].into_iter().enumerate() {
        let text = std::fs::read_to_string(dump).unwrap();
        assert!(text.contains("INSERT INTO sqlite_sequence") && text.contains("INSERT INTO sqlite_stat1"), "{}: {text}", dump.display());
        let made = dir.join(format!("counted-new{n}.sqlite"));
        let new = s
            .run_blocking("database.import", json!({ "path": dump, "into": "new", "file": made }), T)
            .unwrap_or_else(|e| panic!("{}: {e} [{}] {}", dump.display(), e.code(), e.data()));
        assert_eq!(new["rows"], json!(7), "{}: {new}", dump.display());
        let replaced = replace(&mut s, dump).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", dump.display(), e.code(), e.data()));
        assert_eq!(replaced["rows"], json!(7), "{}: {replaced}", dump.display());
    }
}
