//! The dump executor (`dbee_dump::exec`) against the test servers: a file's statements through
//! dbee's own connection inside the engine's guard, checked by the dump filter, the file's
//! completeness read before anything runs. The PostgreSQL tables are `scratch.<unique>` ones (the
//! allowlist takes only names written with their schema, and none in a schema of the server's own,
//! so no temporary table), each dropped at its test's end, also after a failed assertion; MySQL's
//! are temporary ones of the test's own session. Every file is removed at the end.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use dbee_config::{ConnectionConfig, DbKind, SslMode};
use dbee_driver::transfer::Progress;
use dbee_driver::{ApplyGate, Connection, Purpose, QUERY_LIMITS, Target};
use dbee_dump::exec::{Done, Exec, ExecError, Filter, PostgresFilter, run};
use dbee_dump::run::Cause;
use dbee_sql::dumpfilter::Verdict;
use dbee_sql::dumpfilter::postgres::Target as PgTarget;
use dbee_sql::dumpfilter::trailer::Maker;
use dbee_sql::splitter::{Cut, Line, SplitError, Statement};
use dbee_testkit::{DropAtEnd, Kind, Server, TestDb, require_testdb};

const PG_END: &str = "\n--\n-- PostgreSQL database dump complete\n--\n";
const MY_END: &str = "\n-- Dump completed on 2026-12-05 21:00:00\n";

/// Files the test wrote, removed when it ends, also when an assertion fails.
struct Files(Vec<PathBuf>);

impl Files {
    fn write(&mut self, bytes: &[u8]) -> PathBuf {
        let dir = dbee_testkit::repo_root().join("target").join("dump-exec");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{}.sql", dbee_testkit::unique("exec")));
        std::fs::write(&p, bytes).unwrap();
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

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut child = Command::new("gzip").arg("-c").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    out.stdout
}

async fn open(s: &Server, db: &TestDb) -> Arc<dyn Connection> {
    let kind = DbKind::from_id(s.kind.id()).unwrap();
    let (user, database) = if s.kind == Kind::Postgres { ("postgres", "dbee") } else { ("root", "scratch") };
    let c = ConnectionConfig {
        name: format!("test {}", s.name),
        kind,
        host: "127.0.0.1".into(),
        port: s.port,
        user: user.into(),
        database: database.into(),
        ssl_mode: SslMode::Prefer,
        ..ConnectionConfig::default()
    };
    let target =
        Target { config: &c, password: Some(&db.password), tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: None };
    let drivers = dbee_drivers::all();
    drivers.for_kind(kind).unwrap().connect(target).await.unwrap_or_else(|e| panic!("connect to {}: {e}", s.name))
}

async fn text(c: &dyn Connection, sql: &str) -> String {
    let r = c.run_untyped(sql, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.rows.first().and_then(|row| row.first()).and_then(|c| c.clone()).unwrap_or_default()
}

async fn sql(c: &dyn Connection, sql: &str) {
    c.run_untyped(sql, QUERY_LIMITS).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn pg_filter() -> PostgresFilter<'static> {
    PostgresFilter(PgTarget { keep_owners: true, file_has_drops: false, schemas: &[], settings: None, rows: None })
}

/// Passes every statement but those starting with one of `refuse`; refuses every client line.
/// Stands for a filter that a hostile text got past, to show what the server does then.
struct Unchecked(&'static [&'static str]);

impl Filter for Unchecked {
    fn statement(&mut self, st: &Statement) -> Verdict {
        match st.keywords.first() {
            Some(k) if self.0.contains(&k.as_str()) => Verdict::Refuse { why: format!("{k} refused") },
            _ => Verdict::Pass,
        }
    }
    fn line(&mut self, _: &Line) -> Verdict {
        Verdict::Refuse { why: "a line".into() }
    }
}

/// Runs `filter` and cancels `gate` when it is shown the statement on `at`.
struct CancelAt<'g, F> {
    inner: F,
    gate: &'g ApplyGate,
    at: u64,
}

impl<F: Filter> Filter for CancelAt<'_, F> {
    fn statement(&mut self, st: &Statement) -> Verdict {
        if st.line == self.at {
            self.gate.cancel();
        }
        self.inner.statement(st)
    }
    fn line(&mut self, l: &Line) -> Verdict {
        self.inner.line(l)
    }
}

async fn exec(c: &dyn Connection, file: &Path, maker: Maker, filter: &mut dyn Filter) -> Result<Done, ExecError> {
    let progress = Progress::default();
    let gate = ApplyGate::default();
    run(Exec { conn: c, file, maker, filter, progress: &progress, gate: &gate }).await
}

/// A `scratch.<unique>` table of the test's own on `s`, dropped when the guard goes.
fn scratch(s: &'static Server) -> (String, DropAtEnd<'static>) {
    let name = format!("scratch.{}", dbee_testkit::unique("exec"));
    (name.clone(), DropAtEnd::table(s, &name))
}

/// A `victim` table of three rows: its name and its guard.
async fn victim(c: &dyn Connection, s: &'static Server) -> (String, DropAtEnd<'static>) {
    let (v, drop) = scratch(s);
    sql(c, &format!("CREATE TABLE {v} (a int)")).await;
    sql(c, &format!("INSERT INTO {v} VALUES (1), (2), (3)")).await;
    (v, drop)
}

async fn victims(c: &dyn Connection, v: &str) -> String {
    text(c, &format!("SELECT count(*) FROM {v}")).await
}

#[tokio::test]
async fn pg_file_with_its_own_commit_changes_nothing() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        // The file's own COMMIT is dropped: dbee's transaction holds the whole file, and the
        // refusal four lines on rolls all of it back.
        let f = files.write(
            format!("INSERT INTO {v} VALUES (4);\nCOMMIT;\nINSERT INTO {v} VALUES (5);\nSET standard_conforming_strings = off;\n{PG_END}").as_bytes(),
        );
        let e = exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await.unwrap_err();
        assert!(
            matches!(&e, ExecError::Refused { line: 4, statement, .. } if statement.starts_with("SET standard_conforming_strings")),
            "{}: {e:?}",
            s.name
        );
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
        // The architecture review's file, past a filter that let all of it through: the server
        // reads the hidden text as several commands and refuses it, and the DELETE is rolled back.
        let hidden =
            format!("DELETE FROM {v};\nSET standard_conforming_strings = off;\nSELECT '\\' , ' ; COMMIT; SELECT ' ';\n-- '\n;\nSELECT 1/0;\n");
        let f = files.write(format!("{hidden}{PG_END}").as_bytes());
        let e = exec(c.as_ref(), &f, Maker::PgDump, &mut Unchecked(&[])).await.unwrap_err();
        match &e {
            ExecError::Server { line: 3, error, .. } => assert!(error.message.contains("multiple commands"), "{}: {e:?}", s.name),
            _ => panic!("{}: {e:?}", s.name),
        }
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
    }
}

#[tokio::test]
async fn pg_statements_pipelined_and_copy_in_used() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (cp, _drop) = scratch(s);
        sql(c.as_ref(), &format!("CREATE TABLE {cp} (a int, b text)")).await;
        let mut file = String::from("BEGIN;\n");
        for i in 0..100 {
            file.push_str(&format!("INSERT INTO {cp} VALUES ({i}, 'row');\n"));
        }
        file.push_str(&format!("COPY {cp} (a, b) FROM stdin;\n100\t; COMMIT; --\n101\t\\N\n\\.\nINSERT INTO {cp} VALUES (102, 'last');\nCOMMIT;\n"));
        file.push_str(PG_END);
        let f = files.write(file.as_bytes());
        let done = exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await.unwrap_or_else(|e| panic!("{}: {e:?}", s.name));
        assert_eq!((done.statements, done.rows, done.dropped), (102, 103, 2), "{}", s.name);
        assert_eq!(text(c.as_ref(), &format!("SELECT count(*) FROM {cp}")).await, "103");
        assert_eq!(text(c.as_ref(), &format!("SELECT b FROM {cp} WHERE a = 100")).await, "; COMMIT; --");
        assert_eq!(text(c.as_ref(), &format!("SELECT count(*) FROM {cp} WHERE b IS NULL")).await, "1");
        // dbee's transaction committed and ended.
        assert_eq!(text(c.as_ref(), "SELECT 1").await, "1");
    }
}

#[tokio::test]
async fn refusal_names_statement_and_line_nothing_committed() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        let f = files.write(format!("INSERT INTO {v} VALUES (4);\n\nDO $$BEGIN DELETE FROM {v}; END$$;\n{PG_END}").as_bytes());
        let e = exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await.unwrap_err();
        assert!(matches!(&e, ExecError::Refused { line: 3, statement, .. } if statement.starts_with("DO $$BEGIN")), "{}: {e:?}", s.name);
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
    }
}

#[tokio::test]
async fn incomplete_known_file_is_dump_incomplete_before_anything_runs() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        let whole = format!("INSERT INTO {v} VALUES (4);\n{PG_END}");
        let cut = files.write(format!("INSERT INTO {v} VALUES (4);\n").as_bytes());
        assert_eq!(exec(c.as_ref(), &cut, Maker::PgDump, &mut pg_filter()).await, Err(ExecError::Incomplete), "{}", s.name);
        // Another maker's trailer is not this one's.
        let other = files.write(format!("INSERT INTO {v} VALUES (4);\n{MY_END}").as_bytes());
        assert_eq!(exec(c.as_ref(), &other, Maker::PgDump, &mut pg_filter()).await, Err(ExecError::Incomplete));
        // A gzip file cut short: its decompressed tail is never reached.
        let gz = gzip(whole.as_bytes());
        let cut_gz = files.write(&gz[..gz.len() - 12]);
        assert_eq!(exec(c.as_ref(), &cut_gz, Maker::PgDump, &mut pg_filter()).await, Err(ExecError::Incomplete));
        let empty = files.write(b"");
        assert_eq!(exec(c.as_ref(), &empty, Maker::PgDump, &mut pg_filter()).await, Err(ExecError::Incomplete));
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
    }
}

#[tokio::test]
async fn cut_final_statement_refused() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        // The trailer is there, but the last statement never ends: its text runs into it.
        let f = files.write(format!("INSERT INTO {v} VALUES (4);\nINSERT INTO {v} VALUES (5)\n{PG_END}").as_bytes());
        let e = exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await.unwrap_err();
        assert_eq!(e, ExecError::Split(SplitError::Cut { line: 2, what: Cut::Statement }), "{}", s.name);
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
    }
}

#[tokio::test]
async fn gzip_detected_by_content_multi_member() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        // Two gzip members, one after the other, in a file named `.sql`.
        let mut gz = gzip(format!("INSERT INTO {v} VALUES (4);\n").as_bytes());
        gz.extend(gzip(format!("INSERT INTO {v} VALUES (5);\n{PG_END}").as_bytes()));
        let f = files.write(&gz);
        let progress = Progress::new(None, Some(gz.len() as u64), None);
        let gate = ApplyGate::default();
        let done = run(Exec { conn: c.as_ref(), file: &f, maker: Maker::PgDump, filter: &mut pg_filter(), progress: &progress, gate: &gate })
            .await
            .unwrap_or_else(|e| panic!("{}: {e:?}", s.name));
        assert_eq!(done.statements, 2);
        assert_eq!(victims(c.as_ref(), &v).await, "5", "{}", s.name);
        // Progress counts the compressed bytes.
        assert_eq!(progress.bytes.load(std::sync::atomic::Ordering::Relaxed), gz.len() as u64);
    }
}

#[tokio::test]
async fn cancel_before_commit_rolls_back_pg() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        let mut file = String::new();
        for i in 0..300 {
            file.push_str(&format!("INSERT INTO {v} VALUES ({i});\n"));
        }
        file.push_str(PG_END);
        let f = files.write(file.as_bytes());
        let progress = Progress::default();
        let gate = ApplyGate::default();
        // Cancelled at statement 200: 192 have run in three pipelines by then.
        let mut filter = CancelAt { inner: pg_filter(), gate: &gate, at: 200 };
        let e = run(Exec { conn: c.as_ref(), file: &f, maker: Maker::PgDump, filter: &mut filter, progress: &progress, gate: &gate }).await;
        assert_eq!(e, Err(ExecError::Cancelled), "{}", s.name);
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
        assert_eq!(text(c.as_ref(), "SELECT 1").await, "1", "the connection goes on");
    }
}

#[tokio::test]
async fn stop_set_holds_back_commit() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        let f = files.write(format!("INSERT INTO {v} VALUES (4);\nINSERT INTO {v} VALUES (5);\n{PG_END}").as_bytes());
        let progress = Progress::default();
        let gate = ApplyGate::default();
        // The stop comes with the last statement: every statement is read, none committed.
        let mut filter = CancelAt { inner: pg_filter(), gate: &gate, at: 2 };
        let e = run(Exec { conn: c.as_ref(), file: &f, maker: Maker::PgDump, filter: &mut filter, progress: &progress, gate: &gate }).await;
        assert_eq!(e, Err(ExecError::Cancelled), "{}", s.name);
        assert!(!gate.committing());
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
    }
}

/// Records the file's bytes read when the first statement is shown.
struct BytesAtFirst<'p> {
    progress: &'p Progress,
    first: Option<u64>,
}

impl Filter for BytesAtFirst<'_> {
    fn statement(&mut self, st: &Statement) -> Verdict {
        self.first.get_or_insert(self.progress.bytes.load(std::sync::atomic::Ordering::Relaxed));
        pg_filter().statement(st)
    }
    fn line(&mut self, l: &Line) -> Verdict {
        pg_filter().line(l)
    }
}

#[tokio::test]
async fn progress_share_from_bytes_read() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    let s = db.servers_of(&[Kind::Postgres]).next().unwrap();
    let c = open(s, db).await;
    let (v, _drop) = victim(c.as_ref(), s).await;
    let mut file = String::new();
    for i in 0..4000 {
        file.push_str(&format!("INSERT INTO {v} VALUES ({i});\n"));
    }
    file.push_str(PG_END);
    let f = files.write(file.as_bytes());
    let progress = Progress::new(None, Some(file.len() as u64), None);
    let gate = ApplyGate::default();
    let mut filter = BytesAtFirst { progress: &progress, first: None };
    run(Exec { conn: c.as_ref(), file: &f, maker: Maker::PgDump, filter: &mut filter, progress: &progress, gate: &gate }).await.unwrap();
    let first = filter.first.unwrap();
    assert!(first > 0 && first < file.len() as u64, "{first} of {}", file.len());
    assert_eq!(progress.share(), Some(1.0));
    assert_eq!(progress.rows.load(std::sync::atomic::Ordering::Relaxed), 4000);
    assert_eq!(victims(c.as_ref(), &v).await, "4003");
}

#[tokio::test]
async fn server_rejection_names_line_statement_and_server_message() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (t, _drop) = scratch(s);
        sql(c.as_ref(), &format!("CREATE TABLE {t} (a int PRIMARY KEY)")).await;
        // In the middle of a pipeline: the line is the failing statement's own.
        let f = files.write(
            format!("INSERT INTO {t} VALUES (1);\nINSERT INTO {t} VALUES (2);\n\nINSERT INTO {t} VALUES (1);\nINSERT INTO {t} VALUES (3);\n{PG_END}")
                .as_bytes(),
        );
        match exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await {
            Err(ExecError::Server { line, statement, error, known }) => {
                assert_eq!(
                    (line, statement.as_str(), error.code.as_str(), known),
                    (4, format!("INSERT INTO {t} VALUES (1)").as_str(), "23505", None),
                    "{}",
                    s.name
                );
                assert!(error.detail.as_deref().is_some_and(|d| d.contains("already exists")), "{error:?}");
            }
            other => panic!("{}: {other:?}", s.name),
        }
        let f = files.write(format!("SELECT no_such_function_here(1);\n{PG_END}").as_bytes());
        match exec(c.as_ref(), &f, Maker::PgDump, &mut Unchecked(&[])).await {
            Err(ExecError::Server { line: 1, error, .. }) => {
                assert_eq!(error.code, "42883");
                assert!(error.hint.is_some(), "{error:?}");
            }
            other => panic!("{}: {other:?}", s.name),
        }
        assert_eq!(text(c.as_ref(), &format!("SELECT count(*) FROM {t}")).await, "0", "{}", s.name);
    }
    for s in db.servers_of(&[Kind::MySql, Kind::MariaDb]) {
        let c = open(s, db).await;
        sql(c.as_ref(), "CREATE TEMPORARY TABLE t (a INT)").await;
        let f = files.write(format!("INSERT INTO t VALUES (1);\n\nINSERT INTO t VALUES (1, 2);\n{MY_END}").as_bytes());
        match exec(c.as_ref(), &f, Maker::MysqlDump, &mut Unchecked(&[])).await {
            Err(ExecError::Server { line, statement, error, .. }) => {
                assert_eq!((line, statement.as_str(), error.code.as_str()), (3, "INSERT INTO t VALUES (1, 2)", "1136"), "{}", s.name);
                assert!(error.message.to_lowercase().contains("column count"), "{error:?}");
            }
            other => panic!("{}: {other:?}", s.name),
        }
    }
}

#[tokio::test]
async fn known_cause_from_server_code() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let role = dbee_testkit::unique("no_role");
        let f = files.write(format!("SET SESSION AUTHORIZATION {role};\n{PG_END}").as_bytes());
        match exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await {
            Err(ExecError::Server { known: Some(k), .. }) => {
                assert_eq!((k.cause, k.object.as_deref()), (Cause::RoleMissing, Some(role.as_str())), "{}", s.name);
            }
            other => panic!("{}: {other:?}", s.name),
        }
        // transaction_timeout came with PostgreSQL 17.
        let major: u32 = s.version.split('.').next().unwrap().parse().unwrap();
        let f = files.write(format!("SET transaction_timeout = 0;\n{PG_END}").as_bytes());
        let r = exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await;
        if major < 17 {
            match r {
                Err(ExecError::Server { known: Some(k), .. }) => {
                    assert_eq!((k.cause, k.object.as_deref()), (Cause::OlderTarget, Some("transaction_timeout")), "{}", s.name);
                }
                other => panic!("{}: {other:?}", s.name),
            }
        } else {
            assert!(r.is_ok(), "{}: {r:?}", s.name);
        }
    }
}

#[tokio::test]
async fn mysql_lexing_state_follows_the_server_after_set_sql_mode() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::MySql, Kind::MariaDb]) {
        let c = open(s, db).await;
        sql(c.as_ref(), "CREATE TEMPORARY TABLE t (a TEXT)").await;
        // With NO_BACKSLASH_ESCAPES from a user variable, `'\'` is a whole string: two INSERTs.
        // Back to the default mode, `\'` is a quote inside the string again.
        let file = "SET @m = 'NO_BACKSLASH_ESCAPES';\nSET sql_mode = @m;\nINSERT INTO t VALUES ('\\'); INSERT INTO t VALUES ('x');\nSET sql_mode = '';\nINSERT INTO t VALUES ('it\\'s; ok');\n";
        let f = files.write(format!("{file}{MY_END}").as_bytes());
        let done = exec(c.as_ref(), &f, Maker::MysqlDump, &mut Unchecked(&[])).await.unwrap_or_else(|e| panic!("{}: {e:?}", s.name));
        assert_eq!(done.statements, 6, "{}", s.name);
        assert_eq!(text(c.as_ref(), "SELECT GROUP_CONCAT(a ORDER BY CAST(a AS BINARY) SEPARATOR '|') FROM t").await, "\\|it's; ok|x", "{}", s.name);
        // The architecture review's text: dbee reads the DROP after the string as its own
        // statement, as the server does, so the filter is shown it.
        sql(c.as_ref(), "CREATE TEMPORARY TABLE keep (a INT)").await;
        let f = files.write(
            format!("SET @m = 'NO_BACKSLASH_ESCAPES';\nSET sql_mode = @m;\nINSERT INTO t VALUES ('\\'); DROP TABLE keep; -- ');\n{MY_END}")
                .as_bytes(),
        );
        let e = exec(c.as_ref(), &f, Maker::MysqlDump, &mut Unchecked(&["DROP"])).await.unwrap_err();
        assert!(matches!(&e, ExecError::Refused { line: 3, statement, .. } if statement.starts_with("DROP TABLE keep")), "{}: {e:?}", s.name);
        assert_eq!(text(c.as_ref(), "SELECT count(*) FROM keep").await, "0", "{}", s.name);
    }
}

#[tokio::test]
async fn mysql_character_set_other_than_utf8_family_ends_the_load() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::MySql, Kind::MariaDb]) {
        let c = open(s, db).await;
        sql(c.as_ref(), "CREATE TEMPORARY TABLE t (a INT)").await;
        let f = files.write(
            format!("/*!40101 SET NAMES utf8mb4 */;\nINSERT INTO t VALUES (1);\nSET NAMES gbk;\nINSERT INTO t VALUES (2);\n{MY_END}").as_bytes(),
        );
        let e = exec(c.as_ref(), &f, Maker::MysqlDump, &mut Unchecked(&[])).await.unwrap_err();
        assert_eq!(e, ExecError::Charset { line: 3, charset: "gbk".into() }, "{}", s.name);
        // The load autocommits (its guard is the scratch database): the row before stays, the
        // one after never ran.
        assert_eq!(text(c.as_ref(), "SELECT GROUP_CONCAT(a) FROM t").await, "1", "{}", s.name);
    }
}

#[tokio::test]
async fn pg_file_commit_then_a_server_rejection_after_a_pipeline_changes_nothing() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        // The file's COMMIT is in the first pipeline, were it sent; the first pipeline is sent
        // full, and the server then rejects a statement of the second (no such table).
        let missing = dbee_testkit::unique("no_table");
        let mut file = format!("INSERT INTO {v} VALUES (4);\nCOMMIT;\n");
        for _ in 1..dbee_driver::transfer::PIPELINE {
            file.push_str(&format!("INSERT INTO {v} VALUES (5);\n"));
        }
        file.push_str(&format!("INSERT INTO scratch.{missing} VALUES (1);\n{PG_END}"));
        let f = files.write(file.as_bytes());
        let line = dbee_driver::transfer::PIPELINE as u64 + 2;
        let e = exec(c.as_ref(), &f, Maker::PgDump, &mut pg_filter()).await.unwrap_err();
        assert!(matches!(&e, ExecError::Server { line: l, error, .. } if *l == line && error.code == "42P01"), "{}: {e:?}", s.name);
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
    }
}

#[tokio::test]
async fn pg_file_cut_after_the_check_is_not_committed() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    for s in db.servers_of(&[Kind::Postgres]) {
        let c = open(s, db).await;
        let holder = open(s, db).await;
        let (v, _drop) = victim(c.as_ref(), s).await;
        let key = i64::from(std::process::id() % 1_000_000) * 1000 + 7;
        sql(holder.as_ref(), &format!("SELECT pg_advisory_lock({key})")).await;
        // The first statement waits for the lock the test holds; meanwhile the file is cut
        // after about 1 MiB, far past what the reader has read ahead, and its trailer is gone.
        let mut file = format!("SELECT pg_advisory_xact_lock({key});\n");
        let mut cut_at = 0;
        let mut i = 0u64;
        while file.len() < 2 << 20 {
            if cut_at == 0 && file.len() >= 1 << 20 {
                cut_at = file.len() as u64;
            }
            file.push_str(&format!("INSERT INTO {v} VALUES ({i});\n"));
            i += 1;
        }
        file.push_str(PG_END);
        let f = files.write(file.as_bytes());
        let progress = Progress::default();
        let gate = ApplyGate::default();
        let mut filter = Unchecked(&[]);
        let running = run(Exec { conn: c.as_ref(), file: &f, maker: Maker::PgDump, filter: &mut filter, progress: &progress, gate: &gate });
        let cutting = async {
            let waiting = format!("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND objid = {key}");
            for _ in 0..400 {
                if text(holder.as_ref(), &waiting).await == "1" {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            std::fs::OpenOptions::new().write(true).open(&f).unwrap().set_len(cut_at).unwrap();
            sql(holder.as_ref(), &format!("SELECT pg_advisory_unlock({key})")).await;
        };
        let (e, ()) = tokio::join!(running, cutting);
        assert_eq!(e, Err(ExecError::Incomplete), "{}", s.name);
        assert_eq!(victims(c.as_ref(), &v).await, "3", "{}", s.name);
        assert_eq!(text(c.as_ref(), "SELECT 1").await, "1", "the connection goes on");
    }
}

/// A cancel during the completeness check of a large gzip file ends the run at once: the check
/// reads the whole file (its end is only known there), and here that is 4 GiB of zeros.
#[tokio::test]
async fn cancel_stops_the_check_of_a_large_gzip() {
    let db = require_testdb!();
    let mut files = Files(Vec::new());
    let s = db.servers_of(&[Kind::Postgres]).next().unwrap();
    let c = open(s, db).await;
    // 64 gzip members of 64 MiB of zeros each, one after the other.
    let member = gzip(&vec![0u8; 64 << 20]);
    let mut gz = Vec::with_capacity(member.len() * 64);
    for _ in 0..64 {
        gz.extend_from_slice(&member);
    }
    let f = files.write(&gz);
    let progress = Progress::default();
    let gate = ApplyGate::default();
    let mut filter = pg_filter();
    let running = run(Exec { conn: c.as_ref(), file: &f, maker: Maker::PgDump, filter: &mut filter, progress: &progress, gate: &gate });
    let cancelling = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        gate.cancel();
        std::time::Instant::now()
    };
    let (r, at) = tokio::join!(running, cancelling);
    let after = at.elapsed();
    assert_eq!(r, Err(ExecError::Cancelled));
    assert!(after < std::time::Duration::from_millis(500), "the run ended {after:?} after the cancel");
}
