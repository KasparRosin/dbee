//! `database.import` on SQLite into a new database file, from files the `sqlite3` shell's `.dump`
//! and dbee's own export made of a database the test builds; and the import's guard on a file
//! that already holds data: dbee's `BEGIN IMMEDIATE`, rolled back on any refusal or error. Every
//! file lives in the test session's own home.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::{T, TestSession, open, save, session};
use dbee_config::{ConnectionConfig, DbKind};
use dbee_driver::transfer::Progress;
use dbee_driver::{ApplyGate, Connection, Purpose, Target};
use dbee_dump::exec::{self, Exec, ExecError, SqliteFilter};
use dbee_sql::dumpfilter::trailer::Maker;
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
    s.run_blocking("database.import", json!({ "path": path, "into": "new", "file": file }), T)
}

/// The shell's `.dump` of `db` into `path`.
fn shell_dump(sqlite3: &Path, db: &Path, path: &Path) {
    std::fs::write(path, shell(sqlite3, db, ".dump")).unwrap();
}

#[test]
fn dumps_of_the_shell_and_of_dbee_import_into_a_new_file_and_read_back_equal() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    let original = content(&sqlite3, &src);

    let theirs = dir.join("shell.sql");
    shell_dump(&sqlite3, &src, &theirs);
    let ours = dir.join("dbee.sql");
    s.run_blocking("database.export", json!({ "path": ours }), T).unwrap_or_else(|e| panic!("export: {e} {}", e.data()));
    let gz = Command::new("gzip").arg("-kf").arg(&ours).output().unwrap();
    assert!(gz.status.success());
    let ours_gz = dir.join("dbee.sql.gz");

    for (dump, name) in [(&theirs, "from_shell.sqlite"), (&ours, "from_dbee.sqlite"), (&ours_gz, "from_dbee_gz.sqlite")] {
        let made = dir.join(name);
        let r = import(&mut s, dump, &made).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", dump.display(), e.code(), e.data()));
        assert_eq!(r["into"], "new", "{r}");
        assert_eq!(r["file"], json!(made), "{r}");
        assert!(r["statements"].as_u64().unwrap() > 5, "{r}");
        let (dumped, version) = content(&sqlite3, &made);
        assert_eq!(dumped, original.0, "{}: the new file holds what the source holds", dump.display());
        // The shell's `.dump` does not carry the user version; dbee's export does.
        if dump != &theirs {
            assert_eq!(version, original.1, "{}", dump.display());
        }
    }
    assert_eq!(content(&sqlite3, &src), original, "the source is unchanged");
}

#[test]
fn a_new_file_name_already_taken_is_refused_and_kept() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dump = src.with_file_name("shell.sql");
    shell_dump(&sqlite3, &src, &dump);
    let taken = src.with_file_name("taken.sqlite");
    std::fs::write(&taken, b"mine").unwrap();
    let e = import(&mut s, &dump, &taken).unwrap_err();
    assert_eq!(e.code(), "file", "{e} {}", e.data());
    assert_eq!(std::fs::read(&taken).unwrap(), b"mine");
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
        for path in [&dump, &hostile] {
            let e = import(&mut s, path, &new).unwrap_err();
            assert_eq!(e.code(), "file", "{suffix}: {e} {}", e.data());
            assert_eq!(std::fs::read(&beside).unwrap(), b"theirs", "{suffix}");
            assert!(!new.exists(), "{suffix}");
        }
    }
}

/// The shell's dump of the source with `hostile` put in before its last `COMMIT;`.
fn with_inside(dump: &[u8], hostile: &str) -> Vec<u8> {
    let text = String::from_utf8(dump.to_vec()).unwrap();
    let at = text.rfind("COMMIT;").unwrap();
    format!("{}{hostile}\n{}", &text[..at], &text[at..]).into_bytes()
}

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
    let dump = shell(&sqlite3, &src, ".dump");
    let v = victim.display();
    let hostile = [
        ("dot-command", format!(".shell touch {}", touched.display())),
        ("attach", format!("ATTACH DATABASE '{v}' AS v;\nDELETE FROM v.kept;")),
        (
            "writable_schema",
            "PRAGMA writable_schema = ON;\nUPDATE sqlite_schema SET sql = 'CREATE TABLE parent(x)' WHERE name = 'parent';".to_owned(),
        ),
        ("create as", "CREATE TABLE stolen AS SELECT * FROM parent;".to_owned()),
        // Read with `\'` as an escaped quote this is one INSERT; SQLite reads an INSERT, then a DELETE.
        ("hidden behind a quote", "INSERT INTO parent VALUES (9, 'x\\'); DELETE FROM parent; --');".to_owned()),
        ("own commit", "COMMIT;\nINSERT INTO parent VALUES (10, 'late');\nATTACH DATABASE ':memory:' AS m;".to_owned()),
    ];
    for (what, text) in hostile {
        let path = dir.join(format!("{}.sql", what.replace(' ', "_")));
        std::fs::write(&path, with_inside(&dump, &text)).unwrap();
        let made = dir.join(format!("{}.sqlite", what.replace(' ', "_")));
        let e = import(&mut s, &path, &made).expect_err(what);
        assert!(matches!(e.code(), "dumpRefused" | "server"), "{what}: {e} [{}] {}", e.code(), e.data());
        assert!(!made.exists(), "{what}: the new file is removed");
        assert!(!PathBuf::from(format!("{}-journal", made.display())).exists(), "{what}");
        assert!(!touched.exists(), "{what}: a shell command ran");
        assert_eq!(std::fs::read(&victim).unwrap(), victim_bytes, "{what}: the attached file changed");
        assert_eq!(content(&sqlite3, &src), original, "{what}: the source changed");
    }
}

/// The shell's `.dump` of a database with a virtual table (FTS5, R-Tree) writes the table into
/// `sqlite_schema` under `PRAGMA writable_schema`, which an import does not run: the import into
/// a new file refuses it as the shell's file (by that statement, not as a file of no known tool)
/// and leaves no file.
#[test]
fn the_shells_dump_of_a_virtual_table_is_refused_as_the_shells() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let (mut s, src) = with_source(&sqlite3);
    let dir = src.parent().unwrap().to_path_buf();
    for (what, make) in [
        ("fts5", "CREATE VIRTUAL TABLE ft USING fts5(body); INSERT INTO ft VALUES ('hello');"),
        ("rtree", "CREATE VIRTUAL TABLE r USING rtree(id, x0, x1); INSERT INTO r VALUES (1, 0, 1);"),
    ] {
        let db = dir.join(format!("{what}.sqlite"));
        shell(&sqlite3, &db, make);
        let path = dir.join(format!("{what}.sql"));
        shell_dump(&sqlite3, &db, &path);
        let made = dir.join(format!("{what}_made.sqlite"));
        let e = import(&mut s, &path, &made).expect_err(what);
        assert_eq!((e.code(), &e.data()["why"]["code"]), ("dumpRefused", &json!("notAllowed")), "{what}: {e} {}", e.data());
        assert!(!made.exists(), "{what}: the new file is removed");
    }
}

async fn connect(file: &Path) -> Arc<dyn Connection> {
    let config = ConnectionConfig { name: "t".into(), kind: DbKind::Sqlite, file: Some(file.to_path_buf()), ..ConnectionConfig::default() };
    let target = Target { config: &config, password: None, tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: None };
    dbee_drivers::all().for_kind(DbKind::Sqlite).unwrap().connect(target).await.unwrap()
}

/// Runs `file` on `db` through the executor with the SQLite allowlist, as the shell's dump.
fn run_on(db: &Path, file: &Path) -> Result<exec::Done, ExecError> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let conn = connect(db).await;
        let progress = Progress::new(None, None, None);
        let gate = ApplyGate::default();
        let mut filter = SqliteFilter;
        let r =
            exec::run(Exec { conn: conn.as_ref(), file, maker: Maker::Sqlite3Shell, filter: &mut filter, progress: &progress, gate: &gate }).await;
        conn.close().await;
        r
    })
}

#[test]
fn rows_before_a_file_s_own_commit_are_rolled_back_with_the_rest() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    // The session owns the home the files are in: kept to the end.
    let (_s, src) = with_source(&sqlite3);
    let original = content(&sqlite3, &src);
    let dir = src.parent().unwrap();
    // Rows only, for tables the file already has: the file's own COMMIT comes between rows, and
    // a statement the allowlist refuses comes last.
    let file = dir.join("rows.sql");
    std::fs::write(
        &file,
        "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nINSERT INTO parent VALUES(20,'before');\nCOMMIT;\nINSERT INTO parent VALUES(21,'after');\nATTACH DATABASE ':memory:' AS m;\nCOMMIT;\n",
    )
    .unwrap();
    let e = run_on(&src, &file).unwrap_err();
    assert!(matches!(e, ExecError::Refused { .. }), "{e:?}");
    assert_eq!(content(&sqlite3, &src), original, "the file holds no row of the failed import");

    // The same rows without the refused statement commit, once, at the end.
    std::fs::write(&file, "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nINSERT INTO parent VALUES(20,'before');\nCOMMIT;\nINSERT INTO parent VALUES(21,'after');\nCOMMIT;\n").unwrap();
    let done = run_on(&src, &file).unwrap();
    assert_eq!(done.rows, 2, "{done:?}");
    let names = String::from_utf8(shell(&sqlite3, &src, "SELECT group_concat(name) FROM parent WHERE id >= 20")).unwrap();
    assert_eq!(names.trim(), "before,after");
}

#[test]
fn a_server_error_after_rows_leaves_the_file_unchanged() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    // The session owns the home the files are in: kept to the end.
    let (_s, src) = with_source(&sqlite3);
    let original = content(&sqlite3, &src);
    let file = src.with_file_name("dup.sql");
    std::fs::write(
        &file,
        "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nINSERT INTO parent VALUES(30,'new');\nINSERT INTO parent VALUES(1,'taken');\nCOMMIT;\n",
    )
    .unwrap();
    let e = run_on(&src, &file).unwrap_err();
    assert!(matches!(&e, ExecError::Server { line: 4, .. }), "{e:?}");
    assert_eq!(content(&sqlite3, &src), original);
}

/// SQLite checks foreign keys only when asked, so a database can hold rows that reference
/// nothing. Its dump, dbee's or the shell's, turns the check off (`PRAGMA foreign_keys=OFF`) and
/// imports into a new file as it is, as the `sqlite3` shell imports it; the result says how many
/// rows reference nothing.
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
    let ours = dir.join("dbee.sql");
    s.run_blocking("database.export", json!({ "path": ours }), T).unwrap_or_else(|e| panic!("export: {e} {}", e.data()));
    let theirs = dir.join("shell.sql");
    shell_dump(&sqlite3, &src, &theirs);
    let original = content(&sqlite3, &src).0;
    for (dump, name) in [(&ours, "from_dbee.sqlite"), (&theirs, "from_shell.sqlite")] {
        let made = dir.join(name);
        let r = import(&mut s, dump, &made).unwrap_or_else(|e| panic!("{}: {e} [{}] {}", dump.display(), e.code(), e.data()));
        assert_eq!(content(&sqlite3, &made).0, original, "{}: the new file holds what the source holds", dump.display());
        let said: Vec<&serde_json::Value> = r["warnings"].as_array().unwrap().iter().filter(|w| w["code"] == "foreignKeyDamagedInFile").collect();
        assert_eq!(said.len(), 1, "{}: {r}", dump.display());
        assert_eq!(said[0]["object"], "main.c", "{r}");
        assert!(said[0]["message"].as_str().unwrap().starts_with("2 row(s) "), "{r}");
    }
}
