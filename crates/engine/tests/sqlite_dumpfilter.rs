//! The SQLite dump allowlist (`dbee_sql::dumpfilter::sqlite`) on real files: the `sqlite3` shell's
//! `.dump` and dbee's own export, each of a copy of the seed with an AUTOINCREMENT table, text
//! with line breaks and control characters, statistics and a user version added. Every
//! statement passes or is dropped as framing; none is refused. Here because dbee's export needs
//! the SQLite driver.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use dbee_config::{ConnectionConfig, DbKind};
use dbee_driver::transfer::Progress;
use dbee_driver::{Connection, Purpose, Target};
use dbee_sql::Dialect;
use dbee_sql::dumpfilter::Verdict;
use dbee_sql::dumpfilter::sqlite::{line, statement};
use dbee_sql::dumpfilter::trailer::{Maker, complete};
use dbee_sql::splitter::{Piece, Splitter};

/// Files removed when dropped, also when an assertion fails.
struct Files(Vec<PathBuf>);

impl Drop for Files {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// A copy of the seed with more of what a dump writes.
fn seed_plus(sqlite3: &Path, files: &mut Files) -> PathBuf {
    let dir = dbee_testkit::repo_root().join("target").join("sqlite-dumpfilter");
    let seed = dbee_testkit::sqlite_seeded(&dir);
    files.0.push(seed.clone());
    let more = "CREATE TABLE extra(a INTEGER PRIMARY KEY AUTOINCREMENT, b TEXT, c BLOB, d REAL);\
                INSERT INTO extra(b, c, d) VALUES ('one' || char(10) || 'two' || char(13), X'00ff', -0.0), ('bell' || char(7), NULL, 1e308 * 10);\
                CREATE INDEX extra_b ON extra(b);\
                CREATE VIEW extra_v AS SELECT b FROM extra;\
                CREATE TRIGGER extra_t AFTER INSERT ON extra BEGIN UPDATE extra SET d = 1 WHERE a = new.a; END;\
                ANALYZE;\
                PRAGMA user_version = 5;";
    let out = Command::new(sqlite3).arg(&seed).arg(more).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    seed
}

/// Every piece of `file` through the filter: what each kind of statement got.
fn check(file: &[u8], what: &str) -> Vec<String> {
    let mut s = Splitter::new(Dialect::Sqlite);
    s.push(file).unwrap();
    s.finish();
    let mut seen = Vec::new();
    while let Some(p) = s.next_piece().unwrap_or_else(|e| panic!("{what}: {e}")) {
        let (text, v) = match &p {
            Piece::Statement(st) => (String::from_utf8_lossy(&st.text).into_owned(), statement(st)),
            Piece::Line(l) => (String::from_utf8_lossy(&l.text).into_owned(), line(l)),
            other => panic!("{what}: {other:?}"),
        };
        if let Verdict::Refuse { why } = &v {
            panic!("{what}: refused {text:?}: {why}");
        }
        let key = format!("{} {:?}", text.split(['(', ' ']).take(2).collect::<Vec<_>>().join(" "), v);
        if !seen.contains(&key) {
            seen.push(key);
        }
    }
    seen
}

#[test]
fn sqlite3_shell_dump_without_virtual_tables_passes() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut files = Files(Vec::new());
    let db = seed_plus(&sqlite3, &mut files);
    let out = Command::new(&sqlite3).arg(&db).arg(".dump").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let file = out.stdout;
    assert!(complete(Maker::Sqlite3Shell, &file), "no COMMIT at the end");
    let text = String::from_utf8_lossy(&file);
    for needed in ["sqlite_sequence", "sqlite_stat1", "CREATE TRIGGER", "CREATE VIEW", "char(10)"] {
        assert!(text.contains(needed), "the shell's dump has no {needed}");
    }
    for k in check(&file, "sqlite3 .dump") {
        eprintln!("{k}");
    }
}

#[test]
fn dbees_own_dump_passes() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let mut files = Files(Vec::new());
    let db = seed_plus(&sqlite3, &mut files);
    let file = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
        let c = ConnectionConfig { name: "dump".into(), kind: DbKind::Sqlite, file: Some(db.clone()), ..ConnectionConfig::default() };
        let t = Target { config: &c, password: None, tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: None };
        let drivers = dbee_drivers::all();
        let conn: Arc<dyn Connection> = drivers.for_kind(DbKind::Sqlite).unwrap().connect(t).await.unwrap();
        let (out, result) = dbee_transfer::sqlite_db::export(&conn, Vec::new(), Arc::new(Progress::default()), Arc::new(|| false)).await;
        result.unwrap();
        out.unwrap()
    });
    assert!(complete(Maker::DbeeSqlite, &file), "no trailer");
    let text = String::from_utf8_lossy(&file);
    for needed in ["sqlite_sequence", "sqlite_stat1", "PRAGMA user_version", "CREATE TRIGGER"] {
        assert!(text.contains(needed), "dbee's dump has no {needed}");
    }
    for k in check(&file, "dbee's dump") {
        eprintln!("{k}");
    }
}
