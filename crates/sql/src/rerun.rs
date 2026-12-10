//! Which statements dbee may run a second time: a query result's export runs its
//! statement again in full only when the statement reads, and the Postgres driver streams only a
//! statement whose main word reads. One reading of a statement for both.
//!
//! - **On every engine:** `SELECT`, `VALUES`, `TABLE`, and `WITH` whose main statement is one of
//!   them, each maybe in parentheses.
//! - **On MySQL and MariaDB also:** `SHOW`, `DESCRIBE`/`DESC`, and `EXPLAIN` without `ANALYZE`.
//! - **Never:** `INTO` at any depth (`SELECT … INTO t`, MySQL's `INTO OUTFILE`, which writes a server
//!   file a read-only transaction does not stop, and `INTO @var`); a writing `WITH` (`INSERT`,
//!   `UPDATE`, `DELETE` or `MERGE` inside one); row locks (`FOR UPDATE`, `FOR NO KEY UPDATE`,
//!   `FOR SHARE`, `FOR KEY SHARE`, `LOCK IN SHARE MODE`); anything else.
//!
//! - **Never either:** a call of a function whose effect a read-only transaction does not stop:
//!   on Postgres `dblink…`, `pg_advisory_…` and `pg_try_advisory_…` (but their `_xact_` forms,
//!   released with the transaction), `pg_notify`, `pg_terminate_backend`, `pg_cancel_backend`, `lo_…`,
//!   `pg_stat_reset…`, `pg_stat_statements_reset`, and the administration functions on
//!   configuration, logs, the write-ahead log, replication and backups (`pg_reload_conf`,
//!   `pg_switch_wal`, …), a quoted name too; on MySQL and MariaDB `GET_LOCK`, `RELEASE_LOCK`,
//!   `RELEASE_ALL_LOCKS`, and MariaDB's sequences, which no transaction takes back: `NEXTVAL`,
//!   `SETVAL`, `NEXT VALUE FOR`.
//!
//! What words cannot tell, a function that writes (`SELECT nextval('s')`, a user's function), the
//! read-only transaction the re-run runs in refuses: the server is the second line of defence. It
//! refuses writes to the database only: what a user's function does outside it (a file, another
//! connection, a lock) is not seen.
//! Only code counts: words in strings, quoted names and comments do not (a MySQL executable comment
//! is code, as the server runs it).

use crate::Dialect;
use crate::lexer::{Reading, Token, TokenKind, code, statements, tokenize, tokenize_with, word as code_word};
use crate::refusal::unquoted;

/// Whether a statement may run again, and if not, why (the dialog's `why` codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It reads: it may run again (in a read-only transaction).
    Reads,
    /// It may change data or write a file: `changesData`.
    ChangesData,
    /// It locks the rows it reads: `locksRows`.
    LocksRows,
    /// MySQL: it assigns a user variable (`@n := @n + 1`), so a second run starts from the value
    /// the first left: `changesSession`.
    ChangesSession,
}

impl Verdict {
    /// The code the dialog's `why` carries; `None` for [`Verdict::Reads`].
    pub fn code(self) -> Option<&'static str> {
        match self {
            Verdict::Reads => None,
            Verdict::ChangesData => Some("changesData"),
            Verdict::LocksRows => Some("locksRows"),
            Verdict::ChangesSession => Some("changesSession"),
        }
    }
}

/// The words a statement starts with that read on every engine.
const READS: &[&str] = &["SELECT", "VALUES", "TABLE"];
/// What MySQL and MariaDB also read without a cursor.
const MYSQL_READS: &[&str] = &["SHOW", "DESCRIBE", "DESC", "EXPLAIN"];
/// The statement words a `WITH`'s main statement may be.
const MAIN_WORDS: &[&str] = &["SELECT", "VALUES", "TABLE", "INSERT", "UPDATE", "DELETE", "MERGE"];
/// The words that write inside a `WITH`.
const WRITES: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE"];

/// Postgres functions whose effect a read-only transaction does not stop (besides the families
/// [`acts_outside`] matches by prefix): messages to other sessions, ending them, the server's files,
/// configuration, logs, write-ahead log, replication, backups and `pg_stat_statements`' counts.
const PG_OUTSIDE: &[&str] = &[
    "pg_notify",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_switch_wal",
    "pg_switch_xlog",
    "pg_create_restore_point",
    "pg_promote",
    "pg_drop_replication_slot",
    "pg_copy_physical_replication_slot",
    "pg_copy_logical_replication_slot",
    "pg_replication_slot_advance",
    "pg_logical_emit_message",
    "pg_logical_slot_get_changes",
    "pg_logical_slot_get_binary_changes",
    "pg_log_backend_memory_contexts",
    "pg_backup_start",
    "pg_backup_stop",
    "pg_start_backup",
    "pg_stop_backup",
    "pg_stat_statements_reset",
];

/// Whether `name`, a function called, has an effect a read-only transaction does not stop.
fn acts_outside(d: Dialect, name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    match d {
        Dialect::Postgres => {
            n.starts_with("dblink")
                || ((n.starts_with("pg_advisory_") || n.starts_with("pg_try_advisory_")) && !n.contains("_advisory_xact_"))
                || n.starts_with("lo_")
                || n.starts_with("pg_stat_reset")
                || n.starts_with("pg_replication_origin_")
                || n.starts_with("pg_wal_replay_")
                || n.starts_with("pg_file_")
                || (n.starts_with("pg_create_") && n.ends_with("_replication_slot"))
                || PG_OUTSIDE.contains(&n.as_str())
        }
        Dialect::MySql => ["get_lock", "release_lock", "release_all_locks", "nextval", "setval"].contains(&n.as_str()),
        _ => false,
    }
}

/// The name of `token` when it can name a function: a word, or a quoted name read as the server
/// reads it.
fn called_name(text: &str, token: Option<&Token>) -> Option<String> {
    let t = token?;
    let raw = text.get(t.range.clone())?;
    match t.kind {
        TokenKind::QuotedIdent => unquoted(raw, '\\'),
        _ => code_word(text, t).map(str::to_owned),
    }
}

fn is(word: &str, list: &[&str]) -> bool {
    list.iter().any(|w| w.eq_ignore_ascii_case(word))
}

/// The one statement of `sql`, trimmed of the `;` and the comments around it; `None` when `sql`
/// holds none or more than one.
pub fn one_statement(d: Dialect, sql: &str) -> Option<&str> {
    match statements(d, sql).as_slice() {
        [range] => sql.get(range.clone()),
        _ => None,
    }
}

/// The main statement's first word of `text` (one statement): its first word past opening
/// parentheses, or for a `WITH` the first statement word at the `WITH`'s own depth, past the common
/// table expressions, which sit in parentheses. `None` when there is none.
pub fn main_word(d: Dialect, text: &str) -> Option<String> {
    main_word_read(d, text, Reading::of(d))
}

/// [`main_word`], with quotes read as `reading` says.
fn main_word_read(d: Dialect, text: &str, reading: Reading) -> Option<String> {
    let tokens: Vec<Token> = tokenize_with(d, text, reading).into_iter().filter(code).collect();
    let mut words = tokens.iter().map(|t| text.get(t.range.clone()).unwrap_or_default());
    let mut depth = 0usize;
    let first = words.by_ref().find(|w| {
        let open = *w == "(";
        depth += usize::from(open);
        !open
    })?;
    if !first.eq_ignore_ascii_case("WITH") {
        return Some(first.to_ascii_uppercase());
    }
    let at = depth;
    words
        .find(|w| {
            match *w {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == at && is(w, MAIN_WORDS)
        })
        .map(str::to_ascii_uppercase)
}

/// Whether `text`, one statement in dialect `d`, may run again (see the module's docs).
///
/// A MySQL session reads quotes as its `sql_mode` says: `NO_BACKSLASH_ESCAPES` ends a string at a
/// backslash, `ANSI_QUOTES` makes `"…"` a name. The tab's mode is not known here, so a MySQL
/// statement is read each of the four ways and the strictest verdict counts.
pub fn verdict(d: Dialect, text: &str) -> Verdict {
    if d != Dialect::MySql {
        return verdict_read(d, text, Reading::of(d));
    }
    let strictness = |v: &Verdict| match v {
        Verdict::Reads => 0,
        Verdict::LocksRows => 1,
        Verdict::ChangesSession => 2,
        Verdict::ChangesData => 3,
    };
    [(true, false), (false, false), (true, true), (false, true)]
        .into_iter()
        .map(|(backslash_escapes, ansi_quotes)| verdict_read(d, text, Reading { backslash_escapes, ansi_quotes }))
        .max_by_key(strictness)
        .unwrap_or(Verdict::ChangesData)
}

/// [`verdict`] with quotes read as `reading` says.
fn verdict_read(d: Dialect, text: &str, reading: Reading) -> Verdict {
    let tokens: Vec<Token> = tokenize_with(d, text, reading).into_iter().filter(code).collect();
    // Words only: a quoted name or a string is never one of them.
    let word = |i: usize| tokens.get(i).and_then(|t| code_word(text, t));
    let mysql = d == Dialect::MySql;
    let Some(main) = main_word_read(d, text, reading) else { return Verdict::ChangesData };
    let reads = is(&main, READS) || (mysql && is(&main, MYSQL_READS));
    if !reads {
        return Verdict::ChangesData;
    }
    let first_is_with = tokens
        .iter()
        .find(|t| text.get(t.range.clone()) != Some("("))
        .is_some_and(|t| text.get(t.range.clone()).is_some_and(|w| w.eq_ignore_ascii_case("WITH")));
    let mut locks = false;
    let mut assigns = false;
    for i in 0..tokens.len() {
        // MySQL `@name := …`: the variable's assignment inside a read.
        if mysql
            && let Some(at) = tokens.get(i)
            && text.get(at.range.clone()) == Some("@")
            && tokens.get(i + 1).is_some_and(|n| n.range.start == at.range.end)
        {
            let after: String = tokens.iter().skip(i + 2).take(2).filter_map(|t| text.get(t.range.clone())).collect();
            if after.starts_with(":=") {
                assigns = true;
            }
        }
        // A call: a name, bare or quoted, before `(`.
        let called = tokens.get(i + 1).is_some_and(|t| text.get(t.range.clone()) == Some("("));
        if called && called_name(text, tokens.get(i)).is_some_and(|name| acts_outside(d, &name)) {
            return Verdict::ChangesData;
        }
        let Some(w) = word(i) else { continue };
        if w.eq_ignore_ascii_case("INTO") || (first_is_with && is(w, WRITES)) {
            return Verdict::ChangesData;
        }
        // MariaDB's `NEXT VALUE FOR s`, which moves a sequence.
        if mysql
            && w.eq_ignore_ascii_case("NEXT")
            && word(i + 1).is_some_and(|v| v.eq_ignore_ascii_case("VALUE"))
            && word(i + 2).is_some_and(|f| f.eq_ignore_ascii_case("FOR"))
        {
            return Verdict::ChangesData;
        }
        // EXPLAIN ANALYZE runs the statement it explains.
        if mysql && i == 0 && is(w, &["EXPLAIN", "DESCRIBE", "DESC"]) && word(1).is_some_and(|n| n.eq_ignore_ascii_case("ANALYZE")) {
            return Verdict::ChangesData;
        }
        let next = |k: usize| word(i + k).map(str::to_ascii_uppercase);
        if w.eq_ignore_ascii_case("FOR") {
            match (next(1).as_deref(), next(2).as_deref(), next(3).as_deref()) {
                (Some("UPDATE" | "SHARE"), ..) | (Some("NO"), Some("KEY"), Some("UPDATE")) | (Some("KEY"), Some("SHARE"), _) => locks = true,
                _ => {}
            }
        }
        if w.eq_ignore_ascii_case("LOCK")
            && next(1).as_deref() == Some("IN")
            && next(2).as_deref() == Some("SHARE")
            && next(3).as_deref() == Some("MODE")
        {
            locks = true;
        }
    }
    match (assigns, locks) {
        (true, _) => Verdict::ChangesSession,
        (false, true) => Verdict::LocksRows,
        (false, false) => Verdict::Reads,
    }
}

/// Whether running `text`, one statement, may change what a later statement on the same session
/// reads: anything but a plain read ([`verdict`]), and a read that calls Postgres's `set_config`.
/// MySQL's `USE` does not count: a result keeps the database it ran in.
pub fn changes_session(d: Dialect, text: &str) -> bool {
    if d == Dialect::MySql && main_word(d, text).as_deref() == Some("USE") {
        return false;
    }
    if verdict(d, text) != Verdict::Reads {
        return true;
    }
    if d != Dialect::Postgres {
        return false;
    }
    let tokens: Vec<Token> = tokenize(d, text).into_iter().filter(code).collect();
    tokens.windows(2).any(|pair| {
        let [name, open] = pair else { return false };
        text.get(open.range.clone()) == Some("(") && called_name(text, Some(name)).is_some_and(|n| n.eq_ignore_ascii_case("set_config"))
    })
}

/// The MySQL user variables `text` reads or sets (`@name`, `` @`name` ``, `@'name'`, not the
/// system variables `@@name`), each once, in order of first use. Empty on other engines.
pub fn user_variables(d: Dialect, text: &str) -> Vec<String> {
    if d != Dialect::MySql {
        return Vec::new();
    }
    let tokens: Vec<Token> = tokenize(d, text).into_iter().filter(code).collect();
    let mut out: Vec<String> = Vec::new();
    for pair in tokens.windows(2) {
        let [at, name] = pair else { continue };
        if text.get(at.range.clone()) != Some("@") || at.range.end != name.range.start {
            continue;
        }
        let raw = text.get(name.range.clone()).unwrap_or_default();
        let name = match name.kind {
            TokenKind::Ident | TokenKind::Keyword => raw.to_owned(),
            TokenKind::QuotedIdent | TokenKind::String => unquoted(raw, '\\').unwrap_or_default(),
            _ => continue,
        };
        // User variable names do not differ by case.
        if !name.is_empty() && !out.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            out.push(name);
        }
    }
    out
}

/// The statement that starts the read-only transaction a re-run runs in: Postgres's
/// `BEGIN READ ONLY`, MySQL's `START TRANSACTION READ ONLY`, SQLite's `PRAGMA query_only = ON`
/// (which a read-only SQLite connection has already, and refuses to reset).
pub fn begin_read_only(d: Dialect) -> &'static str {
    match d {
        Dialect::Postgres => "BEGIN READ ONLY",
        Dialect::MySql => "START TRANSACTION READ ONLY",
        Dialect::Sqlite => "PRAGMA query_only = ON",
    }
}

/// The unqualified table names `text` reads: a name right after `FROM`, `JOIN`, a `FROM` list's
/// comma or MySQL's `STRAIGHT_JOIN` in one, and `TABLE` (first, or after a set operation, `(` or
/// `)`), not called as a function and not one of the statement's own `WITH` names. Each level of
/// parentheses has its `FROM` list: a subquery's `WHERE` ends its own. A heuristic for the tab's
/// temporary tables, which a fresh session lacks: the caller keeps those its catalog does not
/// know.
pub fn tables_named(d: Dialect, text: &str) -> Vec<String> {
    let tokens: Vec<Token> = tokenize(d, text).into_iter().filter(code).collect();
    let word = |i: usize| tokens.get(i).and_then(|t| text.get(t.range.clone()));
    let name_at = |i: usize| -> Option<String> {
        let t = tokens.get(i)?;
        let raw = text.get(t.range.clone())?;
        match t.kind {
            TokenKind::Ident => Some(raw.to_owned()),
            TokenKind::QuotedIdent => unquoted(raw, '\\'),
            _ => None,
        }
    };
    let mut ctes: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    // Whether a `FROM` list is open, per level of parentheses (the statement's is the first).
    let mut in_from: Vec<bool> = vec![false];
    for i in 0..tokens.len() {
        let w = word(i).unwrap_or_default();
        // `WITH name AS (` and `, name AS (`: the statement's own names.
        if word(i + 1).is_some_and(|n| n.eq_ignore_ascii_case("AS"))
            && word(i + 2) == Some("(")
            && let Some(n) = name_at(i)
        {
            ctes.push(n);
        }
        if w == "(" {
            in_from.push(false);
            continue;
        }
        if w == ")" {
            if in_from.len() > 1 {
                in_from.pop();
            }
            continue;
        }
        let Some(open) = in_from.last_mut() else { continue };
        let table = w.eq_ignore_ascii_case("TABLE")
            && i.checked_sub(1).and_then(word).is_none_or(|p| matches!(p, "(" | ")") || is(p, &["UNION", "ALL", "DISTINCT", "EXCEPT", "INTERSECT"]));
        let starts = is(w, &["FROM", "JOIN"]) || table || (*open && (w == "," || w.eq_ignore_ascii_case("STRAIGHT_JOIN")));
        if is(w, &["WHERE", "GROUP", "ORDER", "HAVING", "LIMIT", "SELECT", "UNION", "WINDOW", "EXCEPT", "INTERSECT"]) {
            *open = false;
        }
        if !starts {
            continue;
        }
        *open = true;
        let mut at = i + 1;
        while word(at).is_some_and(|n| n.eq_ignore_ascii_case("ONLY") || n.eq_ignore_ascii_case("LATERAL")) {
            at += 1;
        }
        let Some(name) = name_at(at) else { continue };
        // Qualified (`s.t`), or a function (`f(…)`): not a temporary table's bare name.
        if matches!(word(at + 1), Some("." | "(")) {
            continue;
        }
        if !ctes.iter().any(|c| c.eq_ignore_ascii_case(&name)) && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Dialect; 3] = [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite];

    /// A MySQL tab may read quotes otherwise than a new session: `NO_BACKSLASH_ESCAPES` ends a
    /// string at a backslash, `ANSI_QUOTES` makes `"…"` a name. What a statement hides in either
    /// reading still counts.
    #[test]
    fn the_verdict_reads_with_the_tabs_sql_mode() {
        assert_eq!(verdict(Dialect::MySql, "SELECT 'a\\' FOR UPDATE -- '"), Verdict::LocksRows);
        assert_eq!(verdict(Dialect::MySql, "SELECT \"a\\\" INTO @x -- \""), Verdict::ChangesData);
        assert_eq!(verdict(Dialect::MySql, "SELECT 'a\\'' FROM t"), Verdict::Reads);
        assert_eq!(verdict(Dialect::MySql, "SELECT \"FOR UPDATE\" FROM t"), Verdict::Reads);
    }

    /// The table of the card: what may run again, on which engines, and why not.
    #[test]
    fn rerun_classifier_table() {
        use Verdict::*;
        let everywhere = [
            "SELECT 1",
            "select * from t where a = 'INTO' -- INTO\n",
            "VALUES (1)",
            "TABLE t",
            "(SELECT 1) UNION (SELECT 2)",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "with recursive t(n) as (select 1 union all select n + 1 from t where n < 3) select * from t",
            "SELECT substring('abc' from 1 for 2)",
            "SELECT \"into\" FROM t",
            "SELECT 'FOR UPDATE'",
        ];
        for d in ALL {
            for sql in everywhere {
                assert_eq!(verdict(d, sql), Reads, "{d:?}: {sql}");
            }
            for (sql, want) in [
                ("SELECT * INTO new_t FROM t", ChangesData),
                ("SELECT a FROM t WHERE b IN (SELECT c INTO x FROM u)", ChangesData),
                ("SELECT * FROM t INTO OUTFILE '/tmp/x'", ChangesData),
                ("SELECT 1 INTO @a", ChangesData),
                ("SELECT * FROM t FOR UPDATE", LocksRows),
                ("SELECT * FROM t FOR SHARE", LocksRows),
                ("SELECT * FROM t FOR NO KEY UPDATE", LocksRows),
                ("SELECT * FROM t FOR KEY SHARE", LocksRows),
                ("SELECT * FROM t LOCK IN SHARE MODE", LocksRows),
                ("(SELECT * FROM t FOR UPDATE)", LocksRows),
                ("WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a", ChangesData),
                ("WITH a AS (SELECT 1), b AS (UPDATE t SET x = 1 RETURNING x) SELECT * FROM a", ChangesData),
                ("WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a", ChangesData),
                ("WITH a AS (SELECT 1) UPDATE t SET x = 1", ChangesData),
                ("INSERT INTO t VALUES (1)", ChangesData),
                ("UPDATE t SET a = 1", ChangesData),
                ("DELETE FROM t", ChangesData),
                ("CREATE TABLE t (a int)", ChangesData),
                ("CALL p()", ChangesData),
                ("EXPLAIN ANALYZE SELECT 1", ChangesData),
                ("", ChangesData),
                ("(", ChangesData),
            ] {
                assert_eq!(verdict(d, sql), want, "{d:?}: {sql}");
            }
        }
        // SHOW, DESCRIBE and EXPLAIN without ANALYZE on MySQL and MariaDB only.
        for sql in ["SHOW TABLES", "DESCRIBE t", "DESC t", "EXPLAIN SELECT * FROM t"] {
            assert_eq!(verdict(Dialect::MySql, sql), Reads, "{sql}");
            assert_eq!(verdict(Dialect::Postgres, sql), ChangesData, "{sql}");
            assert_eq!(verdict(Dialect::Sqlite, sql), ChangesData, "{sql}");
        }
        assert_eq!(verdict(Dialect::MySql, "EXPLAIN ANALYZE SELECT * FROM t"), ChangesData);
        // An executable comment is code to MySQL.
        assert_eq!(verdict(Dialect::MySql, "SELECT * FROM t /*!50000 INTO OUTFILE '/tmp/x' */"), ChangesData);
        assert_eq!(verdict(Dialect::MySql, "SELECT * FROM t /* INTO OUTFILE '/tmp/x' */"), Reads);
        assert_eq!((ChangesData.code(), LocksRows.code(), Reads.code()), (Some("changesData"), Some("locksRows"), None));
        // What moves the session: anything but a read, and Postgres's `set_config`; MySQL's `USE` not.
        assert!(changes_session(Dialect::Postgres, "SET search_path = b"));
        assert!(changes_session(Dialect::Postgres, "SELECT pg_catalog.set_config('search_path', 'b', false)"));
        assert!(changes_session(Dialect::Postgres, "SELECT \"set_config\"('a.b', 'x', false)"));
        assert!(!changes_session(Dialect::Postgres, "SELECT 'set_config(' AS a"));
        assert!(changes_session(Dialect::MySql, "SET @n = 1"));
        assert!(changes_session(Dialect::MySql, "SELECT @n := 1"));
        assert!(!changes_session(Dialect::MySql, "USE prod"));
        assert!(!changes_session(Dialect::Sqlite, "SELECT 1"));
        assert!(changes_session(Dialect::Sqlite, "CREATE TEMP TABLE t (a)"));
        // A MySQL user variable assigned inside a read: a second run starts where the first left it.
        assert_eq!(ChangesSession.code(), Some("changesSession"));
        for sql in ["SELECT @n := @n + 1 AS rn FROM t", "SELECT @`n`:=1", "SELECT a FROM t WHERE (@x := a) > 0 FOR UPDATE"] {
            assert_eq!(verdict(Dialect::MySql, sql), ChangesSession, "{sql}");
        }
        for sql in ["SELECT @n + 1 FROM t", "SELECT @n = 1", "SELECT ':=' AS a, @n"] {
            assert_eq!(verdict(Dialect::MySql, sql), Reads, "{sql}");
        }
        // Functions whose effect a read-only transaction does not stop: per engine.
        for sql in [
            "SELECT pg_advisory_lock(1)",
            "SELECT pg_catalog.pg_try_advisory_lock(1)",
            "SELECT * FROM dblink('dbname=x', 'DELETE FROM t') AS t(a int)",
            "SELECT dblink_exec('DELETE FROM t')",
            "SELECT pg_notify('c', 'x')",
            "SELECT pg_terminate_backend(42)",
            "SELECT pg_cancel_backend(42)",
            "SELECT lo_unlink(42)",
            "SELECT a FROM t WHERE pg_advisory_lock(a) IS NOT NULL",
            "SELECT * FROM pg_logical_slot_get_changes('s', NULL, NULL)",
            "SELECT * FROM pg_catalog.pg_logical_slot_get_binary_changes('s', NULL, NULL)",
        ] {
            assert_eq!(verdict(Dialect::Postgres, sql), ChangesData, "{sql}");
            assert_eq!(verdict(Dialect::MySql, sql), Reads, "{sql}");
        }
        // A quoted name calls the function too; the administration functions with outside effects.
        for sql in [
            "SELECT \"pg_advisory_lock\"(1)",
            "SELECT pg_catalog.\"pg_notify\"('c', 'x')",
            "SELECT pg_reload_conf()",
            "SELECT pg_rotate_logfile()",
            "SELECT pg_switch_wal()",
            "SELECT pg_stat_reset()",
            "SELECT pg_stat_reset_shared('bgwriter')",
            "SELECT pg_create_restore_point('x')",
            "SELECT pg_create_logical_replication_slot('s', 'test_decoding')",
            "SELECT pg_drop_replication_slot('s')",
            "SELECT pg_logical_emit_message(false, 'p', 'm')",
            "SELECT pg_promote()",
            "SELECT pg_wal_replay_pause()",
        ] {
            assert_eq!(verdict(Dialect::Postgres, sql), ChangesData, "{sql}");
        }
        assert_eq!(verdict(Dialect::MySql, "SELECT `get_lock`('x', 0)"), ChangesData);
        for sql in [
            "SELECT pg_advisory_xact_lock(1)",
            "SELECT 'pg_advisory_lock(1)'",
            "SELECT pg_advisory_lock FROM t",
            "SELECT \"pg_advisory_lock\" FROM t",
        ] {
            assert_eq!(verdict(Dialect::Postgres, sql), Reads, "{sql}");
        }
        for sql in ["SELECT GET_LOCK('x', 0)", "SELECT release_lock('x')", "SELECT RELEASE_ALL_LOCKS()"] {
            assert_eq!(verdict(Dialect::MySql, sql), ChangesData, "{sql}");
            assert_eq!(verdict(Dialect::Postgres, sql), Reads, "{sql}");
        }
        // pg_stat_statements' reset; MariaDB's sequences, which no transaction takes back.
        assert_eq!(verdict(Dialect::Postgres, "SELECT pg_stat_statements_reset()"), ChangesData);
        for sql in ["SELECT NEXTVAL(s)", "SELECT setval(s, 10)", "SELECT NEXT VALUE FOR s", "SELECT 1, next value for s"] {
            assert_eq!(verdict(Dialect::MySql, sql), ChangesData, "{sql}");
        }
        for sql in ["SELECT LASTVAL(s)", "SELECT PREVIOUS VALUE FOR s", "SELECT next, value FROM t"] {
            assert_eq!(verdict(Dialect::MySql, sql), Reads, "{sql}");
        }
    }

    #[test]
    fn main_words_and_one_statement() {
        let d = Dialect::Postgres;
        assert_eq!(main_word(d, "((VALUES (1)))").as_deref(), Some("VALUES"));
        assert_eq!(main_word(d, "WITH a AS MATERIALIZED (SELECT 1) TABLE a").as_deref(), Some("TABLE"));
        assert_eq!(main_word(d, "WITH a AS (SELECT 1)"), None);
        assert_eq!(main_word(d, ""), None);
        assert_eq!(one_statement(d, " SELECT 1 ; "), Some("SELECT 1"));
        assert_eq!(one_statement(d, "SELECT 1; SELECT 2"), None);
        assert_eq!(one_statement(d, " ; "), None);
    }

    #[test]
    fn mysql_user_variables_are_listed_once() {
        let d = Dialect::MySql;
        let sql = "SELECT @since, @@time_zone, @`odd name`, @'x', @SINCE, '@not', `@neither` FROM t WHERE a > @since";
        assert_eq!(user_variables(d, sql), ["since", "odd name", "x"]);
        assert!(user_variables(Dialect::Postgres, "SELECT @a").is_empty());
        assert!(user_variables(d, "SELECT @ a").is_empty(), "a space between: not a variable");
    }

    #[test]
    fn bare_table_names_are_found() {
        let d = Dialect::Postgres;
        let sql = "WITH w AS (SELECT 1) SELECT * FROM tmp_totals t JOIN shop.orders o ON true, other, w \
                   WHERE x IN (SELECT 1 FROM generate_series(1, 2) g, \"Quoted\")";
        assert_eq!(tables_named(d, sql), ["tmp_totals", "other", "Quoted"]);
        assert!(tables_named(d, "SELECT 1").is_empty());
        // A subquery's WHERE ends its own FROM list, not the one around it.
        assert_eq!(tables_named(d, "SELECT * FROM (SELECT * FROM o WHERE x > 1) a, tmp"), ["o", "tmp"]);
        assert_eq!(tables_named(d, "SELECT * FROM t WHERE a IN (SELECT b FROM u WHERE c) AND d"), ["t", "u"]);
        assert_eq!(tables_named(d, "TABLE tmp"), ["tmp"]);
        assert_eq!(tables_named(d, "SELECT 1 UNION ALL TABLE tmp"), ["tmp"]);
        assert_eq!(tables_named(d, "WITH w AS (SELECT 1) TABLE tmp"), ["tmp"]);
        let my = Dialect::MySql;
        assert_eq!(tables_named(my, "SELECT * FROM a STRAIGHT_JOIN tmp ON a.id = tmp.id"), ["a", "tmp"]);
        assert_eq!(tables_named(my, "SELECT STRAIGHT_JOIN id FROM a"), ["a"]);
        assert!(tables_named(my, "SHOW TABLE STATUS").is_empty());
        assert_eq!(begin_read_only(Dialect::MySql), "START TRANSACTION READ ONLY");
    }

    proptest::proptest! {
        #[test]
        fn classifier_never_panics(sql in "\\PC{0,200}") {
            for d in ALL {
                let _ = verdict(d, &sql);
                let _ = user_variables(d, &sql);
                let _ = main_word(d, &sql);
                let _ = tables_named(d, &sql);
            }
        }
    }
}
