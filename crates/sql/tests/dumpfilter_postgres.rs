//! The PostgreSQL dump allowlist on real files: made in the test by the dev image's `pg_dump` 14
//! and 18 (plain, with and without `--clean`, with a large object) and by `pg_restore -f -` of an
//! archive, from the seeded test databases. Every statement of a default file passes, is dropped
//! or rewritten; none is refused, with Keep owners on and off. Each file ends with its trailer.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use dbee_sql::Dialect;
use dbee_sql::dumpfilter::Verdict;
use dbee_sql::dumpfilter::postgres::{Facts, Target, line, statement};
use dbee_sql::dumpfilter::trailer::{Maker, complete};
use dbee_sql::splitter::{Piece, Splitter};
use dbee_testkit::{Server, TestDb};

/// A Postgres client program of exactly this major, from its install folder.
fn pg_tool(name: &str, major: u32) -> Option<PathBuf> {
    let path = PathBuf::from(format!("/usr/lib/postgresql/{major}/bin/{name}"));
    let out = Command::new(&path).arg("--version").output().ok()?;
    String::from_utf8_lossy(&out.stdout).contains(&format!(") {major}.")).then_some(path)
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(out.status.success(), "{cmd:?}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

fn pg_dump_of(tool: &Path, db: &TestDb, server: &Server, flags: &[&str]) -> Vec<u8> {
    let mut cmd = Command::new(tool);
    cmd.env("PGPASSWORD", &db.password).args(["-h", "127.0.0.1", "-p", &server.port.to_string(), "-U", "postgres", "-d", "dbee"]).args(flags);
    run(&mut cmd)
}

/// `pg_restore -f -` of `archive`, fed on stdin.
fn restore_script(tool: &Path, archive: &[u8]) -> Vec<u8> {
    let mut child = Command::new(tool)
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{tool:?}: {e}"));
    let mut stdin = child.stdin.take().unwrap();
    let archive = archive.to_vec();
    let feeder = std::thread::spawn(move || stdin.write_all(&archive));
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap().unwrap();
    assert!(out.status.success(), "pg_restore: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// A large object on `server`, unlinked when dropped, also when an assertion fails.
struct LargeObject<'a> {
    server: &'a Server,
    oid: String,
}

impl<'a> LargeObject<'a> {
    fn new(server: &'a Server) -> LargeObject<'a> {
        let oid = dbee_testkit::psql(server, "SELECT lo_from_bytea(0, '\\x00ff3b27'::bytea)").unwrap().trim().to_owned();
        LargeObject { server, oid }
    }
}

impl Drop for LargeObject<'_> {
    fn drop(&mut self) {
        let _ = dbee_testkit::psql(self.server, &format!("SELECT lo_unlink({})", self.oid));
    }
}

/// Every verdict the file's pieces get, keyed by the statement's first words; panics on a refusal.
fn filter(file: &[u8], keep_owners: bool, what: &str) -> BTreeMap<String, String> {
    let mut facts = Facts::default();
    let mut s = Splitter::new(Dialect::Postgres);
    s.push(file).unwrap();
    s.finish();
    let mut pieces = Vec::new();
    while let Some(p) = s.next_piece().unwrap_or_else(|e| panic!("{what}: {e}")) {
        if let Piece::Statement(st) = &p {
            facts.see(st);
        }
        pieces.push(p);
    }
    let schemas = vec!["public".to_owned()];
    let t = Target { keep_owners, file_has_drops: facts.has_drops, schemas: &schemas, settings: None, rows: None };
    let mut seen = BTreeMap::new();
    for p in &pieces {
        let (key, v) = match p {
            Piece::Statement(st) => (st.keywords.iter().take(3).cloned().collect::<Vec<_>>().join(" "), statement(st, &t)),
            Piece::Line(l) => (String::from_utf8_lossy(&l.text).split_whitespace().next().unwrap_or("").to_owned(), line(l)),
            _ => continue,
        };
        if let Verdict::Refuse { why } = &v {
            let text = match p {
                Piece::Statement(st) => String::from_utf8_lossy(&st.text).into_owned(),
                Piece::Line(l) => String::from_utf8_lossy(&l.text).into_owned(),
                _ => String::new(),
            };
            panic!("{what} (keep owners {keep_owners}): refused {text:?}: {why}");
        }
        let name = match v {
            Verdict::Pass => "pass".to_owned(),
            Verdict::Drop { why } => format!("drop ({why})"),
            Verdict::Rewrite { why, .. } => format!("rewrite ({why})"),
            Verdict::Refuse { .. } => unreachable!(),
        };
        seen.entry(key).or_insert(name);
    }
    seen
}

#[test]
fn default_files_pass() {
    let db = dbee_testkit::require_testdb!();
    let dump14 = dbee_testkit::require_tool!(pg_tool("pg_dump", 14), "pg_dump 14");
    let dump18 = dbee_testkit::require_tool!(pg_tool("pg_dump", 18), "pg_dump 18");
    let restore18 = dbee_testkit::require_tool!(pg_tool("pg_restore", 18), "pg_restore 18");
    let (Some(pg14), Some(pgnew)) = (db.server("pg14"), db.server("pgnew")) else { panic!("no pg14 or pgnew in the test servers") };
    let mut all = BTreeMap::new();
    for (tool, server, major) in [(&dump14, pg14, 14), (&dump18, pg14, 18), (&dump18, pgnew, 18)] {
        let lo = LargeObject::new(server);
        let plain = pg_dump_of(tool, db, server, &[]);
        let clean = pg_dump_of(tool, db, server, &["--clean"]);
        let clean_if = pg_dump_of(tool, db, server, &["--clean", "--if-exists"]);
        let inserts = pg_dump_of(tool, db, server, &["--inserts"]);
        let column_inserts = pg_dump_of(tool, db, server, &["--column-inserts", "--rows-per-insert=3"]);
        let archive = pg_dump_of(tool, db, server, &["-Fc"]);
        let oid = lo.oid.clone();
        drop(lo);
        let mut files =
            vec![("plain", plain), ("clean", clean), ("clean if-exists", clean_if), ("inserts", inserts), ("column inserts", column_inserts)];
        if major == 18 {
            files.push(("pg_restore -f - of an archive", restore_script(&restore18, &archive)));
        }
        for (kind, file) in &files {
            let what = format!("pg_dump {major} {kind} of {}", server.name);
            assert!(file.windows(13).any(|w| w == b"pg_catalog.lo"), "{what}: no large object written");
            assert!(String::from_utf8_lossy(file).contains(&format!("'{oid}'")), "{what}: large object {oid} not in the file");
            assert!(complete(Maker::PgDump, &file[file.len().saturating_sub(4096)..]), "{what}: no trailer");
            assert!(!complete(Maker::PgDump, &file[..file.len() - 150]), "{what}: cut, still complete");
            for keep in [true, false] {
                for (k, v) in filter(file, keep, &what) {
                    all.entry(format!("{k} [owners {keep}]")).or_insert(v);
                }
            }
        }
    }
    for (k, v) in &all {
        eprintln!("{k}: {v}");
    }
}

#[test]
fn trailers_per_tool() {
    let db = dbee_testkit::require_testdb!();
    let mysqldump = dbee_testkit::require_tool!(dbee_testkit::on_path("mysqldump"), "mysqldump");
    let mariadb_dump = dbee_testkit::require_tool!(dbee_testkit::on_path("mariadb-dump"), "mariadb-dump");
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let dump18 = dbee_testkit::require_tool!(pg_tool("pg_dump", 18), "pg_dump 18");
    let Some(pgnew) = db.server("pgnew") else { panic!("no pgnew") };
    let mut files = vec![(Maker::PgDump, "pg_dump 18".to_owned(), pg_dump_of(&dump18, db, pgnew, &["--schema-only"]))];
    for (tool, name) in [(&mysqldump, "mysql80"), (&mariadb_dump, "mariadbnew")] {
        let server = db.server(name).unwrap_or_else(|| panic!("no {name}"));
        let mut cmd = Command::new(tool);
        cmd.env("MYSQL_PWD", &db.password)
            .args(["-h", "127.0.0.1", "-P", &server.port.to_string(), "-u", "root"])
            .arg(format!("--ssl-ca={}", db.ca_file.display()))
            .args(["--no-data", "shop"]);
        if tool.ends_with("mysqldump") {
            cmd.arg("--ssl-mode=VERIFY_CA");
        }
        files.push((Maker::MysqlDump, format!("{} of {name}", tool.display()), run(&mut cmd)));
    }
    let dir = dbee_testkit::repo_root().join("target").join("dumpfilter-trailers");
    let seeded = dbee_testkit::sqlite_seeded(&dir);
    let mut cmd = Command::new(&sqlite3);
    cmd.arg(&seeded).arg(".dump");
    let shell = run(&mut cmd);
    let _ = std::fs::remove_file(&seeded);
    files.push((Maker::Sqlite3Shell, "sqlite3 .dump".to_owned(), shell));
    for (maker, what, file) in &files {
        assert!(complete(*maker, file), "{what}: {:?}", String::from_utf8_lossy(&file[file.len().saturating_sub(200)..]));
        // Cut anywhere in its last statement, it is not.
        for cut in [150, 300] {
            assert!(!complete(*maker, &file[..file.len() - cut]), "{what} cut by {cut}");
        }
        for other in [Maker::PgDump, Maker::MysqlDump, Maker::Sqlite3Shell, Maker::DbeeSqlite] {
            if other != *maker {
                assert!(!complete(other, file), "{what} read as {other:?}");
            }
        }
    }
}
