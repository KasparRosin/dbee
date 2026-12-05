//! The splitter on real dump files: made in the test by the real tools
//! from the seeded test databases, split in chunks, and joined back. Every piece is the file's own
//! bytes at its offset, and what lies between pieces is only space, comments, terminators,
//! `DELIMITER` lines and COPY end markers: nothing meaningful is lost or added.
//!
//! The tools are the dev image's. `pg_dump` of one major is looked up in its install folder:
//! `dbee_dump::tools::search` is above this crate's layer.

use std::path::{Path, PathBuf};
use std::process::Command;

use dbee_sql::Dialect;
use dbee_sql::lexer::{TokenKind, tokenize};
use dbee_sql::splitter::{Piece, Splitter};
use dbee_testkit::{Server, TestDb};

/// Postgres's `pg_dump` of exactly this major, from its install folder.
fn pg_dump(major: u32) -> Option<PathBuf> {
    let path = PathBuf::from(format!("/usr/lib/postgresql/{major}/bin/pg_dump"));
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

fn mysql_dump_of(tool: &Path, db: &TestDb, server: &Server, flags: &[&str]) -> Vec<u8> {
    let mut cmd = Command::new(tool);
    cmd.env("MYSQL_PWD", &db.password)
        .args(["-h", "127.0.0.1", "-P", &server.port.to_string(), "-u", "root"])
        .arg(format!("--ssl-ca={}", db.ca_file.display()))
        .args(flags);
    if tool.ends_with("mysqldump") {
        cmd.arg("--ssl-mode=VERIFY_CA");
    }
    run(&mut cmd)
}

/// What a split of `file` gave.
#[derive(Debug, Default)]
struct Split {
    statements: usize,
    copies: usize,
    copy_ends: usize,
    copy_bytes: usize,
    lines: Vec<String>,
    /// Statements with a body or a `;` inside (routines, triggers).
    inner_semicolons: usize,
    first_words: Vec<String>,
}

/// Splits `file` in chunks of `chunk` bytes and checks that every piece is the file's bytes at its
/// offset and that the gaps between them hold nothing meaningful.
fn split_and_join(d: Dialect, file: &[u8], chunk: usize) -> Split {
    let mut s = Splitter::new(d);
    let mut pieces = Vec::new();
    for c in file.chunks(chunk) {
        s.push(c).unwrap();
        while let Some(p) = s.next_piece().unwrap() {
            pieces.push(p);
        }
    }
    s.finish();
    while let Some(p) = s.next_piece().unwrap_or_else(|e| panic!("{e}")) {
        pieces.push(p);
    }
    let mut out = Split::default();
    let mut at = 0usize;
    for p in &pieces {
        let (offset, bytes): (usize, &[u8]) = match p {
            Piece::Statement(st) => {
                out.statements += 1;
                out.copies += usize::from(st.copy_from_stdin);
                out.inner_semicolons += usize::from(st.inner_semicolon);
                if let Some(w) = st.keywords.first() {
                    out.first_words.push(w.clone());
                }
                (st.offset as usize, &st.text)
            }
            Piece::Line(l) => {
                out.lines.push(String::from_utf8_lossy(&l.text).into_owned());
                (l.offset as usize, &l.text)
            }
            Piece::CopyData { data, offset } => {
                out.copy_bytes += data.len();
                (*offset as usize, data)
            }
            Piece::CopyEnd { offset, .. } => {
                out.copy_ends += 1;
                let marker: &[u8] = if file.get(*offset as usize..).is_some_and(|r| r.starts_with(b"\\.\r\n")) { b"\\.\r\n" } else { b"\\.\n" };
                (*offset as usize, marker)
            }
        };
        assert!(offset >= at, "pieces out of order at {offset}");
        assert_eq!(&file[offset..offset + bytes.len()], bytes, "piece at {offset}");
        gap_is_empty(d, &file[at..offset]);
        at = offset + bytes.len();
    }
    gap_is_empty(d, &file[at..]);
    out
}

/// Space, comments, terminators and `DELIMITER` lines only.
fn gap_is_empty(d: Dialect, gap: &[u8]) {
    let text = String::from_utf8_lossy(gap);
    let kept: Vec<&str> = text.lines().filter(|l| !(d == Dialect::MySql && l.trim_start().to_ascii_uppercase().starts_with("DELIMITER "))).collect();
    let kept = kept.join("\n");
    for t in tokenize(d, &kept) {
        let ok = matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment | TokenKind::Semicolon);
        assert!(ok, "meaningful bytes between pieces: {:?} in {kept:?}", &kept[t.range]);
    }
}

#[test]
fn pg_dump_14_and_18_split_and_join_with_large_objects_and_inserts() {
    let db = dbee_testkit::require_testdb!();
    let tool14 = dbee_testkit::require_tool!(pg_dump(14), "pg_dump 14");
    let tool18 = dbee_testkit::require_tool!(pg_dump(18), "pg_dump 18");
    let (Some(pg14), Some(pgnew)) = (db.server("pg14"), db.server("pgnew")) else { panic!("no pg14 or pgnew in the test servers") };
    for (tool, server, major) in [(&tool14, pg14, 14), (&tool18, pg14, 18), (&tool18, pgnew, 18)] {
        // A large object, removed at the end (an object of no schema: unlinked before the test ends).
        let oid = dbee_testkit::psql(server, "SELECT lo_from_bytea(0, '\\x00ff3b27'::bytea)").unwrap();
        let oid = oid.trim().to_owned();
        let dumped = pg_dump_of(tool, db, server, &[]);
        let inserts = pg_dump_of(tool, db, server, &["--inserts", "--exclude-table-data=shop.big_rows", "--exclude-table-data=shop.big_cell"]);
        dbee_testkit::psql(server, &format!("SELECT lo_unlink({oid})")).unwrap();
        for (file, chunk) in [(&dumped, 64 << 10), (&dumped, 4093), (&inserts, 64 << 10)] {
            let got = split_and_join(Dialect::Postgres, file, chunk);
            let what = format!("pg_dump {major} of {} in chunks of {chunk}", server.name);
            assert!(got.statements > 50, "{what}: {got:?}");
            assert_eq!(got.copies, got.copy_ends, "{what}");
            assert!(got.lines.iter().all(|l| l.starts_with("\\restrict ") || l.starts_with("\\unrestrict ")), "{what}: {:?}", got.lines);
            assert!(file.windows(15).any(|w| w == b"pg_catalog.lowr"), "{what}: no large object written");
        }
        let plain = split_and_join(Dialect::Postgres, &dumped, 64 << 10);
        assert!(plain.copies > 5 && plain.copy_bytes > 1 << 20, "{plain:?}");
        let ins = split_and_join(Dialect::Postgres, &inserts, 64 << 10);
        assert_eq!(ins.copies, 0);
        assert!(ins.first_words.iter().filter(|w| *w == "INSERT").count() > 100, "{:?}", ins.first_words.len());
    }
}

#[test]
fn mysqldump_and_mariadb_dump_split_and_join() {
    let db = dbee_testkit::require_testdb!();
    let mysqldump = dbee_testkit::require_tool!(dbee_testkit::on_path("mysqldump"), "mysqldump");
    let mariadb_dump = dbee_testkit::require_tool!(dbee_testkit::on_path("mariadb-dump"), "mariadb-dump");
    for (tool, name) in [(&mysqldump, "mysql80"), (&mysqldump, "mysqlnew"), (&mariadb_dump, "mariadb1011"), (&mariadb_dump, "mariadbnew")] {
        let server = db.server(name).unwrap_or_else(|| panic!("no {name}"));
        // A routine, a trigger and an event, for --routines --triggers --events, dropped at the end.
        let t = dbee_testkit::unique("t_split");
        let _drop = dbee_testkit::DropAtEnd::new(
            server,
            [format!("TABLE IF EXISTS scratch.{t}"), format!("PROCEDURE IF EXISTS scratch.{t}_p"), format!("EVENT IF EXISTS scratch.{t}_e")],
        );
        let setup = format!(
            "DELIMITER //\n\
             CREATE TABLE scratch.{t} (a INT, b VARCHAR(20))//\n\
             CREATE TRIGGER scratch.{t}_tr BEFORE INSERT ON scratch.{t} FOR EACH ROW BEGIN SET NEW.b = 'x;y'; IF NEW.a > 1 THEN SET NEW.a = 1; END IF; END//\n\
             CREATE PROCEDURE scratch.{t}_p() BEGIN SELECT 1; SELECT ';'; END//\n\
             CREATE EVENT scratch.{t}_e ON SCHEDULE EVERY 1 DAY DISABLE DO BEGIN DELETE FROM scratch.{t}; END//\n\
             INSERT INTO scratch.{t} VALUES (1, 'it''s \\\\ ; \\' done')//\n"
        );
        let made = dbee_testkit::mysql(server, &setup);
        let defaults = mysql_dump_of(tool, db, server, &["--databases", "shop", "odd"]);
        let routines =
            made.as_ref().ok().map(|_| mysql_dump_of(tool, db, server, &["--routines", "--events", "--triggers", "--databases", "scratch"]));
        let dropped = dbee_testkit::mysql(
            server,
            &format!("DROP TABLE IF EXISTS scratch.{t}; DROP PROCEDURE IF EXISTS scratch.{t}_p; DROP EVENT IF EXISTS scratch.{t}_e"),
        );
        made.unwrap_or_else(|e| panic!("{name}: {e}"));
        dropped.unwrap_or_else(|e| panic!("{name}: {e}"));
        let routines = routines.unwrap_or_default();
        for (file, chunk, what) in [(&defaults, 64 << 10, "defaults"), (&defaults, 4093, "defaults"), (&routines, 7, "routines")] {
            let got = split_and_join(Dialect::MySql, file, chunk);
            assert!(got.statements > 10, "{name} {what}: {got:?}");
            if what == "routines" {
                // The trigger, the procedure and the event keep their bodies whole.
                assert!(got.inner_semicolons >= 3, "{name}: {got:?}");
            }
            let sandbox = got.lines.iter().any(|l| l.starts_with("/*M!999999\\-"));
            assert!(got.lines.len() <= 1 && (got.lines.is_empty() || sandbox), "{name} {what}: {:?}", got.lines);
        }
    }
}

#[test]
fn sqlite3_shell_dump_splits_and_joins() {
    let sqlite3 = dbee_testkit::require_tool!(dbee_testkit::on_path("sqlite3"), "sqlite3");
    let dir = dbee_testkit::repo_root().join("target").join("splitter-dumps");
    let file = dbee_testkit::sqlite_seeded(&dir);
    let mut cmd = Command::new(&sqlite3);
    cmd.arg(&file).arg(".dump");
    let dumped = run(&mut cmd);
    let _ = std::fs::remove_file(&file);
    for chunk in [64 << 10, 4093] {
        let got = split_and_join(Dialect::Sqlite, &dumped, chunk);
        assert!(got.statements > 1000, "{got:?}");
        assert!(got.lines.is_empty(), "{:?}", got.lines);
        assert_eq!(got.first_words.first().map(String::as_str), Some("PRAGMA"));
        assert_eq!(got.first_words.last().map(String::as_str), Some("COMMIT"));
    }
}
