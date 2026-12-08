//! A whole database file, by SQLite itself: [`copy`] copies one with `VACUUM INTO`; [`run`]
//! makes one from the text of a `.sql` file, statement by statement, and has SQLite check what it
//! made. Each opens connections of its own ([`open_file`]) on a blocking thread and asks
//! `stopped` while SQLite works, which interrupts it.

use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dbee_driver::transfer::Progress;
use dbee_driver::{Dangling, DbError, FileRan, Stopped};
use rusqlite::config::DbConfig;
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Batch, Connection};
use tokio::runtime::Handle;

use crate::connect::{FOLDER_PRAGMAS, open_file};
use crate::errors::from_sqlite;

/// How many steps of SQLite's virtual machine run between two asks whether the work is stopped.
const ASK_EVERY: c_int = 1000;

/// What the error of a statement a `.sql` file may not run says.
const REFUSED: &str = "A .sql file runs inside the new file only: it may not attach or detach a file (VACUUM INTO attaches the one \
                       it writes), load an extension or move SQLite's own files.";

/// `work` on a blocking thread of the caller's runtime.
pub(crate) async fn on_blocking_thread<T: Send + 'static>(work: impl FnOnce() -> Result<T, DbError> + Send + 'static) -> Result<T, DbError> {
    let runtime = Handle::try_current().map_err(|_| DbError::Other("SQLite calls need a tokio runtime".into()))?;
    runtime.spawn_blocking(work).await.map_err(|_| DbError::Other("the work on the file stopped unexpectedly".into()))?
}

/// Copies the database in the file `from` into `to` ([`dbee_driver::Driver::copy_file`]).
pub(crate) fn copy(from: &Path, to: &Path, allowed: Option<&[PathBuf]>, stopped: Stopped) -> Result<(), DbError> {
    let into = to.to_str().ok_or_else(|| DbError::Other(format!("SQLite takes file names in UTF-8 only, which {} is not", to.display())))?;
    let (conn, _) = open_file(from, true, false, allowed)?;
    // `VACUUM INTO` attaches the file it writes; nothing else is attached.
    let only = into.to_owned();
    conn.authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Attach { filename } if filename != only => Authorization::Deny,
        _ => Authorization::Allow,
    }))
    .map_err(from_sqlite)?;
    asks(&conn, stopped)?;
    conn.execute("VACUUM INTO ?1", [into]).map_err(from_sqlite)?;
    Ok(())
}

/// Makes the database in the new file `file` from `sql`, the text of a `.sql` file, and checks
/// it ([`dbee_driver::Driver::run_file`]).
pub(crate) fn run(file: &Path, mut sql: String, allowed: Option<&[PathBuf]>, progress: &Progress, stopped: &Stopped) -> Result<FileRan, DbError> {
    if sql.contains('\0') {
        return Err(DbError::Other("the text holds a NUL, where SQLite would take it to end".into()));
    }
    // SQLite copies what is left of a text that does not end in a NUL before it reads each
    // statement (and refuses a copy past its length limit); a text that ends in one is read where
    // it is.
    sql.try_reserve_exact(1).map_err(|_| DbError::Other("there is not enough memory for the text".into()))?;
    sql.push('\0');
    if statements(file, &sql, allowed, progress, Arc::clone(stopped))? {
        return Ok(FileRan { unfinished: true, ..FileRan::default() });
    }
    drop(sql);
    check(file, allowed, stopped)
}

/// Runs the statements of `sql` in `file`, on a connection of their own that is closed at the
/// end; whether the text left a transaction of its own open.
fn statements(file: &Path, sql: &str, allowed: Option<&[PathBuf]>, progress: &Progress, stopped: Stopped) -> Result<bool, DbError> {
    let (conn, _) = open_file(file, false, false, allowed)?;
    // The `sqlite3` shell's dump of a virtual table writes the table's row into the schema table
    // itself (`PRAGMA writable_schema=ON`), which DEFENSIVE refuses. What the text writes stays
    // in this new file, which [`check`] opens again hardened.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).map_err(from_sqlite)?;
    // Rows go in as the text has them, also those that reference nothing, as the shell loads a
    // dump (its foreign keys are off); [`check`] counts them.
    conn.execute_batch("PRAGMA foreign_keys = OFF").map_err(from_sqlite)?;
    // Whether the authorizer refused something: SQLite answers a function it denies with its plain
    // error code, so the code alone does not tell.
    let denied = Arc::new(AtomicBool::new(false));
    let refusing = Arc::clone(&denied);
    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        if refused(&ctx.action) {
            refusing.store(true, Ordering::Relaxed);
            Authorization::Deny
        } else {
            Authorization::Allow
        }
    }))
    .map_err(from_sqlite)?;
    asks(&conn, Arc::clone(&stopped))?;
    let mut batch = Batch::new(&conn, sql);
    loop {
        if stopped() {
            return Err(DbError::Cancelled);
        }
        let mut statement = match batch.next() {
            Ok(Some(statement)) => statement,
            Ok(None) => break,
            Err(e) => return Err(failed(e, sql, None, denied.load(Ordering::Relaxed))),
        };
        let text = statement.expanded_sql().unwrap_or_default();
        let mut rows = statement.raw_query();
        while rows.next().map_err(|e| failed(e, sql, Some(text.as_str()), denied.load(Ordering::Relaxed)))?.is_some() {}
        progress.bytes.fetch_add(u64::try_from(text.len()).unwrap_or(u64::MAX), Ordering::Relaxed);
    }
    let open = !conn.is_autocommit();
    conn.close().map_err(|(_, e)| from_sqlite(e))?;
    Ok(open)
}

/// `file` opened again as every file opens ([`open_file`]) and checked by SQLite: what
/// [`run`] answers.
fn check(file: &Path, allowed: Option<&[PathBuf]>, stopped: &Stopped) -> Result<FileRan, DbError> {
    let conn = match open_file(file, false, false, allowed) {
        Ok((conn, _)) => conn,
        Err(DbError::Connect(why)) => {
            let damaged = why.replace(&file.display().to_string(), "the new file");
            return Ok(FileRan { damaged: Some(damaged), ..FileRan::default() });
        }
        Err(e) => return Err(e),
    };
    asks(&conn, Arc::clone(stopped))?;
    let first: String = conn.query_row("PRAGMA main.integrity_check", [], |row| row.get(0)).map_err(from_sqlite)?;
    if first != "ok" {
        return Ok(FileRan { damaged: Some(first), ..FileRan::default() });
    }
    Ok(FileRan { dangling: dangling(&conn).map_err(from_sqlite)?, ..FileRan::default() })
}

/// The rows of the database whose foreign keys reference nothing, if any.
fn dangling(conn: &Connection) -> rusqlite::Result<Option<Dangling>> {
    let mut check = conn.prepare("PRAGMA main.foreign_key_check")?;
    let mut rows = check.query([])?;
    let (mut count, mut first): (u64, Option<(String, String)>) = (0, None);
    while let Some(row) = rows.next()? {
        count = count.saturating_add(1);
        if first.is_none() {
            first = Some((row.get::<_, Option<String>>(0)?.unwrap_or_default(), row.get::<_, Option<String>>(2)?.unwrap_or_default()));
        }
    }
    Ok(first.map(|(table, parent)| Dangling { rows: count, table, parent }))
}

/// SQLite asks `stopped` every [`ASK_EVERY`] steps while `conn` works and is interrupted when it
/// answers `true`; [`DbError::Cancelled`] at once when it already does.
fn asks(conn: &Connection, stopped: Stopped) -> Result<(), DbError> {
    if stopped() {
        return Err(DbError::Cancelled);
    }
    conn.progress_handler(ASK_EVERY, Some(move || stopped())).map_err(from_sqlite)
}

/// Whether a `.sql` file's statement may not do `action`: attach a file (and so `VACUUM INTO`,
/// which attaches the file it writes) or detach one, load an extension, or set a folder SQLite
/// makes its own files in, which holds for every connection of the process.
fn refused(action: &AuthAction<'_>) -> bool {
    match *action {
        AuthAction::Attach { .. } | AuthAction::Detach { .. } => true,
        AuthAction::Function { function_name } => function_name.eq_ignore_ascii_case("load_extension"),
        AuthAction::Pragma { pragma_name, pragma_value: Some(_) } => FOLDER_PRAGMAS.iter().any(|p| pragma_name.eq_ignore_ascii_case(p)),
        _ => false,
    }
}

/// `e`, met running `sql`, with where: the line of the file SQLite could not read on, or the
/// start of the `statement` that failed; with why when the authorizer `denied` what it asked.
fn failed(e: rusqlite::Error, sql: &str, statement: Option<&str>, denied: bool) -> DbError {
    let line = match &e {
        rusqlite::Error::SqlInputError { sql: rest, offset, .. } => {
            let at = sql.len().saturating_sub(rest.len()).saturating_add(usize::try_from(*offset).unwrap_or(0));
            sql.as_bytes().get(..at).map(|before| before.iter().filter(|b| **b == b'\n').count().saturating_add(1))
        }
        _ => None,
    };
    let mut e = from_sqlite(e);
    if let DbError::Server(s) = &mut e {
        s.detail = match (line, statement) {
            (Some(line), _) => Some(format!("Line {line} of the file.")),
            (None, Some(text)) => Some(format!("The statement that starts: {}", start_of(text))),
            (None, None) => None,
        };
        if denied {
            s.hint = Some(REFUSED.to_owned());
        }
    }
    e
}

/// The first line of `text` with words in it, at most 80 characters of it.
fn start_of(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let mut start: String = line.chars().take(80).collect();
    if line.chars().nth(80).is_some() {
        start.push('…');
    }
    start
}

#[cfg(test)]
mod tests {
    use rusqlite::ffi;

    use super::*;

    /// A folder of the test's own under `target`, removed when dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/testkit/sqlite-whole").join(dbee_testkit::unique(name));
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }

        /// A new empty file in the folder, as the engine's part file is.
        fn empty(&self, name: &str) -> PathBuf {
            let file = self.0.join(name);
            std::fs::write(&file, b"").unwrap();
            file
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn never() -> Stopped {
        Arc::new(|| false)
    }

    /// `sql` run into a new empty file of `dir`.
    fn ran(dir: &Folder, name: &str, sql: &str) -> (PathBuf, Result<FileRan, DbError>) {
        let file = dir.empty(name);
        let r = run(&file, sql.to_owned(), None, &Progress::default(), &never());
        (file, r)
    }

    /// A database in WAL mode with a write another connection has not committed: the copy holds
    /// what is committed, exactly: rowids with a gap, a negative zero, `sqlite_sequence`,
    /// `sqlite_stat1`, `user_version`, a working fts5 table; WAL mode is not carried over.
    #[test]
    fn a_copy_holds_what_is_committed_exactly() {
        let dir = Folder::new("copy");
        let from = dir.0.join("from.sqlite");
        let c = rusqlite::Connection::open(&from).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA user_version = 7;
             CREATE TABLE r(a TEXT, y); INSERT INTO r VALUES ('a', -0.0), ('b', 1), ('c', 2); DELETE FROM r WHERE a = 'b';
             CREATE TABLE s(id INTEGER PRIMARY KEY AUTOINCREMENT, v); INSERT INTO s(v) VALUES (1), (2);
             CREATE VIRTUAL TABLE ft USING fts5(body); INSERT INTO ft VALUES ('hello world'); ANALYZE;",
        )
        .unwrap();
        let other = rusqlite::Connection::open(&from).unwrap();
        other.execute_batch("BEGIN; INSERT INTO s(v) VALUES (3);").unwrap();
        let to = dir.empty("to.sqlite");
        copy(&from, &to, None, never()).unwrap();
        other.execute_batch("ROLLBACK").unwrap();
        let back = rusqlite::Connection::open(&to).unwrap();
        let rows: Vec<(i64, String)> = back
            .prepare("SELECT rowid, a FROM r ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, [(1, "a".to_owned()), (3, "c".to_owned())]);
        let zero: f64 = back.query_row("SELECT y FROM r WHERE a = 'a'", [], |r| r.get(0)).unwrap();
        assert!(zero == 0.0 && zero.is_sign_negative(), "{zero:?}");
        let one = |sql: &str| back.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(one("SELECT count(*) FROM s"), 2, "the uncommitted row is not copied");
        assert_eq!(one("SELECT seq FROM sqlite_sequence WHERE name = 's'"), 2);
        assert!(one("SELECT count(*) FROM sqlite_stat1") > 0);
        assert_eq!(one("PRAGMA user_version"), 7);
        assert_eq!(one("SELECT count(*) FROM ft WHERE ft MATCH 'hello'"), 1);
        let mode: String = back.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "delete");
    }

    /// A copy asked to stop ends cancelled; a destination that holds something is refused by
    /// SQLite itself.
    #[test]
    fn a_stopped_copy_is_cancelled_and_a_full_destination_refused() {
        let dir = Folder::new("copy-stop");
        let from = dir.0.join("from.sqlite");
        rusqlite::Connection::open(&from).unwrap().execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);").unwrap();
        let to = dir.empty("to.sqlite");
        assert_eq!(copy(&from, &to, None, Arc::new(|| true)), Err(DbError::Cancelled));
        std::fs::write(&to, b"theirs").unwrap();
        assert!(matches!(copy(&from, &to, None, never()), Err(DbError::Server(_))));
        assert_eq!(std::fs::read(&to).unwrap(), b"theirs");
    }

    /// SQLite asks while it copies and stops at the first yes, on any disk: told to stop at its
    /// third ask (the first is before SQLite starts, the next two while it copies the rows), the
    /// copy ends cancelled having asked exactly three times, and no journal is left beside the
    /// destination.
    #[test]
    fn a_copy_stops_in_the_middle_at_the_first_yes() {
        let dir = Folder::new("copy-mid");
        let from = dir.0.join("from.sqlite");
        rusqlite::Connection::open(&from)
            .unwrap()
            .execute_batch(
                "CREATE TABLE t(x); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000) INSERT INTO t SELECT i FROM n;",
            )
            .unwrap();
        let to = dir.empty("to.sqlite");
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&asked);
        let r = copy(&from, &to, None, Arc::new(move || counted.fetch_add(1, Ordering::Relaxed) >= 2));
        assert_eq!(r, Err(DbError::Cancelled));
        assert_eq!(asked.load(Ordering::Relaxed), 3, "asked while copying, and stopped at the first yes");
        let mut left: Vec<String> = std::fs::read_dir(&dir.0).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["from.sqlite", "to.sqlite"]);
    }

    /// The authorizer lets `VACUUM INTO` attach the destination by the name it was given, also one
    /// with a quote, a percent sign, a comma, spaces and a letter outside ASCII.
    #[test]
    fn a_copy_writes_a_destination_of_any_name() {
        let dir = Folder::new("copy-name");
        let from = dir.0.join("from.sqlite");
        rusqlite::Connection::open(&from).unwrap().execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (7);").unwrap();
        let to = dir.empty("it's a 100% copy, ü.sqlite");
        copy(&from, &to, None, never()).unwrap();
        let back = rusqlite::Connection::open(&to).unwrap();
        assert_eq!(back.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0)).unwrap(), 7);
    }

    /// The shell's dump of a virtual table writes its row into the schema table: it loads, and
    /// the file it made passes the check.
    #[test]
    fn the_shells_dump_of_a_virtual_table_loads() {
        let dir = Folder::new("fts");
        let dump = "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n\
            CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, x);\nINSERT INTO t VALUES(1,'a');\n\
            PRAGMA writable_schema=ON;\n\
            INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql)VALUES('table','ft','ft',0,'CREATE VIRTUAL TABLE ft USING fts5(body)');\n\
            CREATE TABLE IF NOT EXISTS 'ft_data'(id INTEGER PRIMARY KEY, block BLOB);\nINSERT INTO ft_data VALUES(1,X'');\n\
            INSERT INTO ft_data VALUES(10,X'00000000000000');\n\
            CREATE TABLE IF NOT EXISTS 'ft_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID;\n\
            CREATE TABLE IF NOT EXISTS 'ft_content'(id INTEGER PRIMARY KEY, c0);\n\
            CREATE TABLE IF NOT EXISTS 'ft_docsize'(id INTEGER PRIMARY KEY, sz BLOB);\n\
            CREATE TABLE IF NOT EXISTS 'ft_config'(k PRIMARY KEY, v) WITHOUT ROWID;\nINSERT INTO ft_config VALUES('version',4);\n\
            DELETE FROM sqlite_sequence;\nINSERT INTO sqlite_sequence VALUES('t',3);\n\
            PRAGMA writable_schema=OFF;\nCOMMIT;\n";
        let progress = Progress::default();
        let file = dir.empty("fts.sqlite");
        let r = run(&file, dump.to_owned(), None, &progress, &never()).unwrap();
        assert_eq!(r, FileRan::default());
        assert!(progress.bytes.load(Ordering::Relaxed) > 0);
        let back = rusqlite::Connection::open(&file).unwrap();
        back.execute("INSERT INTO ft VALUES ('hello world')", []).unwrap();
        let one = |sql: &str| back.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(one("SELECT count(*) FROM ft WHERE ft MATCH 'hello'"), 1);
        assert_eq!(one("SELECT seq FROM sqlite_sequence"), 3);
    }

    /// What a `.sql` file may not do is refused by the authorizer, with why; nothing is attached.
    /// SQLite answers a denied action with its code for an authorizer's refusal, and a denied
    /// function with its plain error code ("not authorized to use function: load_extension").
    #[test]
    fn a_file_may_not_reach_beyond_the_new_file() {
        let dir = Folder::new("refused");
        let elsewhere = dir.0.join("elsewhere.sqlite");
        for (name, sql, code) in [
            ("attach", format!("ATTACH '{}' AS x;", elsewhere.display()), ffi::SQLITE_AUTH),
            ("vacuum-into", format!("CREATE TABLE t(x); VACUUM INTO '{}';", elsewhere.display()), ffi::SQLITE_AUTH),
            ("detach", "DETACH temp;".to_owned(), ffi::SQLITE_AUTH),
            ("extension", "SELECT load_extension('nosuch');".to_owned(), ffi::SQLITE_ERROR),
            ("folder", format!("PRAGMA temp_store_directory = '{}';", dir.0.display()), ffi::SQLITE_AUTH),
        ] {
            let (_, r) = ran(&dir, &format!("{name}.sqlite"), &sql);
            match r {
                Err(DbError::Server(s)) => {
                    assert_eq!(s.code.parse::<c_int>().map(|c| c & 0xFF), Ok(code), "{name}: {s:?}");
                    assert_eq!(s.hint.as_deref(), Some(REFUSED), "{name}");
                }
                other => panic!("{name}: {other:?}"),
            }
            assert!(!elsewhere.exists(), "{name}: nothing is written elsewhere");
        }
    }

    /// What the file made is checked: a schema entry with no table behind it, or two tables on
    /// one page, is damage; a transaction the file leaves open is said; rows that reference
    /// nothing are counted.
    #[test]
    fn what_the_file_made_is_checked() {
        let dir = Folder::new("checked");
        let broken = "BEGIN; CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 2); PRAGMA writable_schema=ON;";
        for (name, entry) in [
            ("rootpage", "INSERT INTO sqlite_schema VALUES('table','ghost','ghost',99,'CREATE TABLE ghost(a)');"),
            ("shared", "INSERT INTO sqlite_schema SELECT 'table','u','u',rootpage,'CREATE TABLE u(a,b)' FROM sqlite_schema WHERE name='t';"),
        ] {
            let (_, r) = ran(&dir, &format!("{name}.sqlite"), &format!("{broken} {entry} PRAGMA writable_schema=OFF; COMMIT;"));
            let damaged = r.unwrap().damaged.unwrap_or_default();
            // SQLite's words, without the part file's name.
            assert!(!damaged.is_empty() && !damaged.contains(".sqlite"), "{name}: {damaged}");
        }
        let (_, r) = ran(&dir, "open.sqlite", "CREATE TABLE a(x); BEGIN; INSERT INTO a VALUES (1);");
        assert_eq!(r, Ok(FileRan { unfinished: true, ..FileRan::default() }));
        let (_, r) = ran(
            &dir,
            "dangling.sqlite",
            "CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(p REFERENCES p(id)); INSERT INTO c VALUES (1), (2), (NULL);",
        );
        assert_eq!(r.unwrap().dangling, Some(Dangling { rows: 2, table: "c".into(), parent: "p".into() }));
    }

    /// A statement SQLite cannot read says its line; one that fails says how it starts; a NUL in
    /// the text is refused before anything runs.
    #[test]
    fn a_failure_says_where() {
        let dir = Folder::new("where");
        let (_, r) = ran(&dir, "syntax.sqlite", "CREATE TABLE a(x);\nINSERT INTO a VALUES (1);\nINSER INTO a VALUES (2);\n");
        match r {
            Err(DbError::Server(s)) => assert_eq!(s.detail.as_deref(), Some("Line 3 of the file."), "{s:?}"),
            other => panic!("{other:?}"),
        }
        let (_, r) = ran(&dir, "unique.sqlite", "CREATE TABLE a(x UNIQUE);\nINSERT INTO a VALUES (1);\n  INSERT INTO a VALUES (1);\n");
        match r {
            Err(DbError::Server(s)) => assert_eq!(s.detail.as_deref(), Some("The statement that starts: INSERT INTO a VALUES (1);"), "{s:?}"),
            other => panic!("{other:?}"),
        }
        let (file, r) = ran(&dir, "nul.sqlite", "CREATE TABLE a(x);\0CREATE TABLE b(x);");
        assert!(matches!(r, Err(DbError::Other(_))), "{r:?}");
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 0, "nothing ran");
    }
}
