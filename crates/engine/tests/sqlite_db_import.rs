//! `database.import` on SQLite into a new database file, by SQLite itself: a SQLite database file
//! is copied whole; the `sqlite3` shell's `.dump`, or any SQL, is run by SQLite statement by
//! statement, and what it made is checked before the file takes its name. A file that fails,
//! that is refused or that is cancelled leaves no file. Every file lives in the test session's
//! own home.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{T, TestSession, open, save, session};
use dbee_config::{ConnectionConfig, DbKind};
use dbee_engine::{JobId, Outcome};
use serde_json::json;

/// What the source database holds: keys both ways, AUTOINCREMENT, an index, a view, a trigger,
/// text with line breaks and quotes, a blob, reals, NULLs, and a user version.
const SOURCE: &str = "PRAGMA foreign_keys = ON;\
    CREATE TABLE parent(id INTEGER PRIMARY KEY, name TEXT NOT NULL);\
    CREATE TABLE child(id INTEGER PRIMARY KEY AUTOINCREMENT, parent INTEGER REFERENCES parent(id), note TEXT, data BLOB, x REAL);\
    INSERT INTO parent VALUES (1, 'one'), (2, 'two''s');\
    INSERT INTO child(parent, note, data, x) VALUES (1, 'line' || char(10) || 'break', X'00ff10', 0.1), (2, NULL, NULL, -0.0), (NULL, 'semi; colon', X'', 1e300);\
    CREATE INDEX child_parent ON child(parent);\
    CREATE VIEW named AS SELECT c.id, p.name FROM child c JOIN parent p ON p.id = c.parent;\
    CREATE TRIGGER child_touch AFTER UPDATE ON child BEGIN UPDATE child SET x = 0 WHERE id = new.id; END;\
    PRAGMA user_version = 7;";

fn shell(sqlite3: &Path, db: &Path, command: &str) -> Vec<u8> {
    let out = Command::new(sqlite3).arg(db).arg(command).output().unwrap();
    assert!(out.status.success(), "sqlite3 {command}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// The database's content as the shell dumps it, and its user version.
fn content(sqlite3: &Path, db: &Path) -> (String, String) {
    (String::from_utf8(shell(sqlite3, db, ".dump")).unwrap(), String::from_utf8(shell(sqlite3, db, "PRAGMA user_version")).unwrap())
}

/// The shell's hash of the database's content and schema, which tells a negative zero from a
/// positive one.
fn sha3(sqlite3: &Path, db: &Path) -> String {
    String::from_utf8(shell(sqlite3, db, ".sha3sum --schema")).unwrap()
}

/// A session connected to a new source database in its home, and that file.
fn with_source(sqlite3: &Path) -> (TestSession, PathBuf) {
    let mut s = session();
    let dir = s.home.home.join("dbs");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("source.sqlite");
    shell(sqlite3, &src, SOURCE);
    let id =
        save(&mut s, ConnectionConfig { name: "source".into(), kind: DbKind::Sqlite, file: Some(src.clone()), ..ConnectionConfig::default() }, None);
    open(&mut s, json!({ "id": id }));
    (s, src)
}

fn import(s: &mut TestSession, path: &Path, file: &Path) -> Result<serde_json::Value, dbee_engine::EngineError> {
    s.run_blocking("database.import", json!({ "path": path, "file": file }), T)
}

/// The shell's `.dump` of `db` into `path`.
fn shell_dump(sqlite3: &Path, db: &Path, path: &Path) {
    std::fs::write(path, shell(sqlite3, db, ".dump")).unwrap();
}

/// The shell's dump of the source with `inserted` put in before its last `COMMIT;`.
fn with_inside(dump: &[u8], inserted: &str) -> Vec<u8> {
    let text = String::from_utf8(dump.to_vec()).unwrap();
    let at = text.rfind("COMMIT;").unwrap();
    format!("{}{inserted}\n{}", &text[..at], &text[at..]).into_bytes()
}

/// What an import left in `dir` that is not one of `kept`: a new file, a part file, a journal.
fn left(dir: &Path, kept: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !kept.contains(&n.as_str()) && !n.ends_with(".sql"))
        .collect();
    names.sort();
    names
}

#[test]
fn the_shells_dump_imports_into_a_new_file_and_reads_back_equal() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let original = content(&sqlite3, &src);
    let dump = dir.join("shell.sql");
    shell_dump(&sqlite3, &src, &dump);
    let made = dir.join("from_shell.sqlite");
    let r = import(&mut s, &dump, &made).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!((&r["file"], &r["database"], &r["tool"], &r["warnings"]), (&json!(made), &json!(null), &json!(null), &json!([])), "{r}");
    assert!(r.get("statements").is_none() && r.get("rows").is_none(), "no counts of dbee's own: {r}");
    // The shell's `.dump` does not carry the user version.
    assert_eq!(content(&sqlite3, &made).0, original.0, "the new file holds what the source holds");
    assert_eq!(content(&sqlite3, &src), original, "the source is unchanged");
    assert_eq!(left(&dir, &["source.sqlite", "from_shell.sqlite"]), Vec::<String>::new());
}

/// A SQLite database file imports as an exact copy: content, schema, settings.
#[test]
fn a_sqlite_file_imports_as_an_exact_copy() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let made = dir.join("copy.sqlite");
    let r = import(&mut s, &src, &made).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(r["file"], json!(made), "{r}");
    assert_eq!(sha3(&sqlite3, &made), sha3(&sqlite3, &src));
    assert_eq!(content(&sqlite3, &made), content(&sqlite3, &src), "the user version too");
    assert_eq!(left(&dir, &["source.sqlite", "copy.sqlite"]), Vec::<String>::new());
}

#[test]
fn a_new_file_name_already_taken_is_refused_and_kept() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dump = src.with_file_name("shell.sql");
    shell_dump(&sqlite3, &src, &dump);
    let taken = src.with_file_name("taken.sqlite");
    std::fs::write(&taken, b"mine").unwrap();
    for from in [&dump, &src] {
        let e = import(&mut s, from, &taken).unwrap_err();
        assert_eq!(e.code(), "file", "{e} {}", e.data());
        assert_eq!(std::fs::read(&taken).unwrap(), b"mine");
    }
    assert_eq!(left(src.parent().unwrap(), &["source.sqlite", "taken.sqlite"]), Vec::<String>::new());
}

/// A `-journal`, `-wal` or `-shm` file already beside the new name is someone else's: the import
/// refuses to start and leaves it as it was, even when the file would have failed.
#[test]
fn a_journal_beside_the_new_name_is_refused_and_kept() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dump = src.with_file_name("shell.sql");
    shell_dump(&sqlite3, &src, &dump);
    let hostile = src.with_file_name("hostile.sql");
    std::fs::write(&hostile, with_inside(&std::fs::read(&dump).unwrap(), "ATTACH DATABASE 'x' AS y;")).unwrap();
    for suffix in ["-journal", "-wal", "-shm"] {
        let new = src.with_file_name(format!("new{suffix}.sqlite"));
        let beside = PathBuf::from(format!("{}{suffix}", new.display()));
        std::fs::write(&beside, b"theirs").unwrap();
        for path in [&dump, &hostile, &src] {
            let e = import(&mut s, path, &new).unwrap_err();
            assert_eq!(e.code(), "file", "{suffix}: {e} {}", e.data());
            assert_eq!(std::fs::read(&beside).unwrap(), b"theirs", "{suffix}");
            assert!(!new.exists(), "{suffix}");
        }
    }
}

/// A `.sql` file runs inside the new file only: what would reach beyond it is refused by SQLite's
/// authorizer, a shell command is no SQL, and nothing is left: no new file, no attached file
/// changed or made, no command run.
#[test]
fn hostile_files_change_nothing_and_leave_no_file() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let original = content(&sqlite3, &src);
    let victim = dir.join("victim.sqlite");
    shell(&sqlite3, &victim, "CREATE TABLE kept(a); INSERT INTO kept VALUES (1);");
    let victim_bytes = std::fs::read(&victim).unwrap();
    let touched = dir.join("touched");
    let written = dir.join("written.sqlite");
    let dump = shell(&sqlite3, &src, ".dump");
    let v = victim.display();
    let refused = [
        ("attach", format!("ATTACH DATABASE '{v}' AS v;\nDELETE FROM v.kept;")),
        // Outside the file's own transaction, where SQLite runs a VACUUM.
        ("vacuum into", format!("COMMIT;\nVACUUM INTO '{}';\nBEGIN;", written.display())),
        ("detach", "DETACH DATABASE temp;".to_owned()),
        ("extension", "SELECT load_extension('nosuch');".to_owned()),
        ("temp folder", format!("PRAGMA temp_store_directory = '{}';", dir.display())),
        ("attach after its own commit", "COMMIT;\nINSERT INTO parent VALUES (10, 'late');\nATTACH DATABASE ':memory:' AS m;".to_owned()),
    ];
    for (what, text) in refused.iter().map(|(w, t)| (*w, t.clone())).chain([("dot-command", format!(".shell touch {}", touched.display()))]) {
        let path = dir.join(format!("{}.sql", what.replace(' ', "_")));
        std::fs::write(&path, with_inside(&dump, &text)).unwrap();
        let made = dir.join(format!("{}.sqlite", what.replace(' ', "_")));
        let e = import(&mut s, &path, &made).expect_err(what);
        assert_eq!(e.code(), "server", "{what}: {e} {}", e.data());
        if what != "dot-command" {
            assert!(e.data()["hint"].as_str().is_some_and(|h| h.contains("inside the new file only")), "{what}: {}", e.data());
        }
        assert!(!made.exists(), "{what}: the new file is removed");
        assert!(!touched.exists() && !written.exists(), "{what}: nothing was made elsewhere");
        assert_eq!(std::fs::read(&victim).unwrap(), victim_bytes, "{what}: the attached file changed");
        assert_eq!(content(&sqlite3, &src), original, "{what}: the source changed");
        assert_eq!(left(&dir, &["source.sqlite", "victim.sqlite"]), Vec::<String>::new(), "{what}");
    }
}

/// The shell's `.dump` of a database with a virtual table (FTS5, R-Tree) writes the table into
/// `sqlite_schema` under `PRAGMA writable_schema`: SQLite runs it, and the table works in the new
/// file.
#[test]
fn the_shells_dump_of_a_virtual_table_loads() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    for (what, make, read) in [
        (
            "fts5",
            "CREATE VIRTUAL TABLE ft USING fts5(body); INSERT INTO ft VALUES ('hello'), ('world');",
            "SELECT rowid FROM ft WHERE ft MATCH 'hello'",
        ),
        ("rtree", "CREATE VIRTUAL TABLE r USING rtree(id, x0, x1); INSERT INTO r VALUES (1, 0, 1), (2, 5, 6);", "SELECT id FROM r WHERE x0 > 4"),
    ] {
        let db = dir.join(format!("{what}.sqlite"));
        shell(&sqlite3, &db, make);
        let path = dir.join(format!("{what}.sql"));
        shell_dump(&sqlite3, &db, &path);
        let made = dir.join(format!("{what}_made.sqlite"));
        let r = import(&mut s, &path, &made).unwrap_or_else(|e| panic!("{what}: {e} [{}] {}", e.code(), e.data()));
        assert_eq!(r["warnings"], json!([]), "{what}: {r}");
        assert_eq!(String::from_utf8(shell(&sqlite3, &made, read)).unwrap(), String::from_utf8(shell(&sqlite3, &db, read)).unwrap(), "{what}");
        assert_eq!(String::from_utf8(shell(&sqlite3, &made, "PRAGMA integrity_check")).unwrap().trim(), "ok", "{what}");
    }
}

/// A statement SQLite refuses half-way, also after rows the file committed itself, ends the
/// import in SQLite's words, saying which statement; no file is left.
#[test]
fn a_failure_half_way_leaves_no_file() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let dump = shell(&sqlite3, &src, ".dump");
    for (what, inserted) in [
        ("taken key", "INSERT INTO parent VALUES(30,'new');\nINSERT INTO parent VALUES(1,'taken');"),
        ("after its own commit", "COMMIT;\nINSERT INTO parent VALUES(31,'late');\nINSERT INTO parent VALUES(1,'taken');"),
    ] {
        let path = dir.join(format!("{}.sql", what.replace(' ', "_")));
        std::fs::write(&path, with_inside(&dump, inserted)).unwrap();
        let made = dir.join("half.sqlite");
        let e = import(&mut s, &path, &made).expect_err(what);
        assert_eq!(e.code(), "server", "{what}: {e} {}", e.data());
        assert_eq!(e.data()["detail"], json!("The statement that starts: INSERT INTO parent VALUES(1,'taken');"), "{what}: {}", e.data());
        assert!(!made.exists(), "{what}");
        assert_eq!(left(&dir, &["source.sqlite"]), Vec::<String>::new(), "{what}");
    }
    // A statement SQLite cannot read says its line.
    let path = dir.join("typo.sql");
    std::fs::write(&path, "CREATE TABLE a(x);\nINSERT INTO a VALUES (1);\nINSER INTO a VALUES (2);\n").unwrap();
    let e = import(&mut s, &path, &dir.join("typo.sqlite")).unwrap_err();
    assert_eq!((e.code(), &e.data()["detail"]), ("server", &json!("Line 3 of the file.")), "{e} {}", e.data());
    assert_eq!(left(&dir, &["source.sqlite"]), Vec::<String>::new());
}

/// A file whose own transaction does not end (its `COMMIT` cut off) imports nothing.
#[test]
fn a_cut_file_imports_nothing() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let dump = String::from_utf8(shell(&sqlite3, &src, ".dump")).unwrap();
    let path = dir.join("cut.sql");
    std::fs::write(&path, &dump[..dump.rfind("COMMIT;").unwrap()]).unwrap();
    let made = dir.join("cut.sqlite");
    let e = import(&mut s, &path, &made).unwrap_err();
    assert_eq!(e.code(), "dumpIncomplete", "{e} {}", e.data());
    assert_eq!(left(&dir, &["source.sqlite"]), Vec::<String>::new());
}

/// SQLite runs a `.sql` file and copies a database file as they are, and unpacks neither: a
/// gzipped one does not fit a SQLite connection, and the inspection says why and what to do in
/// the words its import is refused with (`dumpRefused`, `compressed`); no file is left.
#[test]
fn a_gzipped_file_does_not_fit_and_is_refused_in_the_inspections_words() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let sql = dir.join("dump.sql");
    shell_dump(&sqlite3, &src, &sql);
    for plain in [sql, src.clone()] {
        let out = Command::new("gzip").arg("-kf").arg(&plain).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let path = PathBuf::from(format!("{}.gz", plain.display()));
        let f = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        assert_eq!((&f["compressed"], &f["fits"], &f["why"]["code"]), (&json!(true), &json!(false), &json!("compressed")), "{f}");
        let e = import(&mut s, &path, &dir.join("unpacked.sqlite")).expect_err("a gzipped file");
        assert_eq!(e.code(), "dumpRefused", "{e} {}", e.data());
        assert_eq!((&f["why"], &f["whatToDo"]), (&e.data()["why"], &e.data()["whatToDo"]), "{f}");
        assert_eq!(left(&dir, &["source.sqlite", "dump.sql.gz", "source.sqlite.gz"]), Vec::<String>::new());
    }
}

/// A `.sql` file of no bytes, or of white space only, holds no dump: its import is refused
/// (`dumpRefused`, `emptyFile`) and no file is left.
#[test]
fn an_empty_file_is_refused_and_leaves_no_file() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    for (name, text) in [("empty.sql", ""), ("blank.sql", " \n\t\r\n\n")] {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        let e = import(&mut s, &path, &dir.join("empty.sqlite")).expect_err(name);
        assert_eq!((e.code(), &e.data()["why"]["code"]), ("dumpRefused", &json!("emptyFile")), "{name}: {e} {}", e.data());
        assert_eq!(left(&dir, &["source.sqlite"]), Vec::<String>::new(), "{name}");
    }
}

/// A file may write the new file's schema table, but what it makes must pass SQLite's check: a
/// schema entry with no table behind it, or two tables on one page, is refused, and no file is
/// left.
#[test]
fn a_broken_schema_entry_is_refused_by_the_check() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let dump = shell(&sqlite3, &src, ".dump");
    for (what, entry) in [
        ("no table", "INSERT INTO sqlite_schema VALUES('table','ghost','ghost',999,'CREATE TABLE ghost(a)');"),
        (
            "one page twice",
            "INSERT INTO sqlite_schema SELECT 'table','twin','twin',rootpage,'CREATE TABLE twin(id, name)' FROM sqlite_schema WHERE name = 'parent';",
        ),
    ] {
        let path = dir.join(format!("{}.sql", what.replace(' ', "_")));
        std::fs::write(&path, with_inside(&dump, &format!("PRAGMA writable_schema=ON;\n{entry}\nPRAGMA writable_schema=OFF;"))).unwrap();
        let made = dir.join("broken.sqlite");
        let e = import(&mut s, &path, &made).expect_err(what);
        assert_eq!(e.code(), "badFile", "{what}: {e} {}", e.data());
        assert!(e.to_string().contains("SQLite's check"), "{what}: {e}");
        assert_eq!(left(&dir, &["source.sqlite"]), Vec::<String>::new(), "{what}");
    }
}

/// A `.sql` file with a NUL byte and one that is not UTF-8 are refused before anything runs.
#[test]
fn a_file_sqlite_cannot_take_as_text_is_refused() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    for (name, bytes, says) in [
        ("nul.sql", &b"CREATE TABLE a(x);\0CREATE TABLE b(x);"[..], "NUL"),
        ("latin1.sql", &b"CREATE TABLE a(x);\nINSERT INTO a VALUES ('caf\xe9');\n"[..], "UTF-8"),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let e = import(&mut s, &path, &dir.join("refused.sqlite")).expect_err(name);
        assert_eq!(e.code(), "badFile", "{name}: {e} {}", e.data());
        assert!(e.to_string().contains(says), "{name}: {e}");
        assert_eq!(left(&dir, &["source.sqlite"]), Vec::<String>::new(), "{name}");
    }
}

/// What SQLite's import refuses of a file whatever it holds, the inspection for a SQLite
/// connection refuses too, in the same words (`dumpRefused`): a gzipped file, an empty one and one
/// of dbee's rows too (`compressed`), and a `.sql` file over 1 GiB (`tooLarge`). No file is left.
#[test]
fn the_inspection_refuses_what_the_import_refuses_whatever_the_file_holds() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let rows = "-- dbee rows export (SQLite)\nINSERT INTO \"parent\" (\"id\", \"name\") VALUES\n  (3, 'three');\n-- dbee rows export complete\n";
    let mut files = Vec::new();
    for (name, text) in [("empty.sql", ""), ("rows.sql", rows)] {
        let plain = dir.join(name);
        std::fs::write(&plain, text).unwrap();
        let out = Command::new("gzip").arg(&plain).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        files.push((PathBuf::from(format!("{}.gz", plain.display())), "compressed"));
    }
    let large = dir.join("large.sql");
    std::fs::File::create(&large).unwrap().set_len((1 << 30) + 1).unwrap();
    files.push((large, "tooLarge"));
    for (path, code) in &files {
        let f = s.run_blocking("database.inspectFile", json!({ "path": path }), T).unwrap();
        assert_eq!((&f["fits"], &f["why"]["code"]), (&json!(false), &json!(code)), "{}: {f}", path.display());
        let e = import(&mut s, path, &dir.join("refused.sqlite")).expect_err("refused");
        assert_eq!(e.code(), "dumpRefused", "{}: {e} {}", path.display(), e.data());
        assert_eq!((&f["why"], &f["whatToDo"]), (&e.data()["why"], &e.data()["whatToDo"]), "{}", path.display());
    }
    assert_eq!(left(&dir, &["source.sqlite", "empty.sql.gz", "rows.sql.gz"]), Vec::<String>::new());
}

/// SQLite checks foreign keys only when asked, so a database can hold rows that reference
/// nothing. The shell's dump turns the check off (`PRAGMA foreign_keys=OFF`) and imports into a
/// new file as it is, as the `sqlite3` shell imports it, and so does a copy of the file; the
/// result says how many rows reference nothing.
#[test]
fn a_database_with_rows_that_reference_nothing_imports_into_a_new_file() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut s = session();
    let dir = s.home.home.join("dbs");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("damaged.sqlite");
    shell(
        &sqlite3,
        &src,
        "CREATE TABLE p(id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1);\
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id)); INSERT INTO c VALUES (1, 1), (2, 7), (3, 8);",
    );
    let id =
        save(&mut s, ConnectionConfig { name: "damaged".into(), kind: DbKind::Sqlite, file: Some(src.clone()), ..ConnectionConfig::default() }, None);
    open(&mut s, json!({ "id": id }));
    let theirs = dir.join("shell.sql");
    shell_dump(&sqlite3, &src, &theirs);
    let original = content(&sqlite3, &src).0;
    let made = dir.join("from_shell.sqlite");
    let r = import(&mut s, &theirs, &made).unwrap_or_else(|e| panic!("{e} [{}] {}", e.code(), e.data()));
    assert_eq!(content(&sqlite3, &made).0, original, "the new file holds what the source holds");
    let said: Vec<&serde_json::Value> = r["warnings"].as_array().unwrap().iter().filter(|w| w["code"] == "foreignKeyDamagedInFile").collect();
    assert_eq!(said.len(), 1, "{r}");
    assert_eq!(said[0]["object"], "main.c", "{r}");
    assert!(said[0]["message"].as_str().unwrap().starts_with("2 row(s) "), "{r}");
}

fn started(o: Result<Outcome, dbee_engine::EngineError>) -> JobId {
    match o {
        Ok(Outcome::Started(job)) => job,
        other => panic!("not started: {other:?}"),
    }
}

/// A cancel while SQLite runs the file's statements stops it and leaves no file.
#[test]
fn a_cancelled_import_leaves_no_file() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    // Each statement commits on its own, so the run takes long enough to be cancelled.
    let mut text = String::from("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);\n");
    for i in 0..200_000 {
        text.push_str(&format!("INSERT INTO t VALUES({i}, 'row {i} of a file that takes a while to import');\n"));
    }
    let path = dir.join("long.sql");
    std::fs::write(&path, text).unwrap();
    let made = dir.join("long.sqlite");
    let job = started(s.execute("database.import", json!({ "path": path, "file": made })));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let t = s.inspect()["transfers"][0].clone();
        if t["bytes"].as_u64().is_some_and(|b| b > 0) {
            break;
        }
        assert!(Instant::now() < deadline && !t.is_null(), "the import never got to the statements: {t}");
        std::thread::sleep(Duration::from_millis(5));
    }
    s.run_blocking("import.cancel", json!({ "job": job.0 }), T).unwrap();
    let e = s.wait(job, T).unwrap_err();
    assert_eq!(e.code(), "cancelled", "{e} {}", e.data());
    assert_eq!(left(&dir, &["source.sqlite"]), Vec::<String>::new(), "no file, no part file");
}
