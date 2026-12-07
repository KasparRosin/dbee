//! The MySQL and MariaDB allowlist: what `mysqldump` and `mariadb-dump` write, and nothing else,
//! for a load into a database of its own (the load connection's current database).
//!
//! Each statement is read with the crate's lexer as the server reads it under the quoting the
//! load keeps: `ANSI_QUOTES` and `NO_BACKSLASH_ESCAPES` off, and a client character set in which
//! a byte below 0x80 is always that ASCII character ([`READ_CHARSETS`]). Three things keep the
//! server on that reading. The settings of how text is read ([`READING_SETTINGS`]) are set only
//! from a literal this filter reads and judges, or from a user variable that saved that same
//! setting (`SET @OLD_SQL_MODE=@@SQL_MODE` … `SET SQL_MODE=@OLD_SQL_MODE`), as the tools write; a
//! body may not set them. The load reads the session's mode and character sets back from the
//! server after every `SET` and stops on one this filter does not read alike
//! ([`session_refused`]), whatever the file did to get there. And a `"…"` string where only a
//! name stands is refused in any mode. The text of an executable comment (`/*!50003 … */`,
//! `/*M!100616 … */`) is read as code, as if every version gate were open: the stricter reading;
//! one whose first `*/` falls inside a string, a quoted name or a line comment is refused, since a
//! server that skips the comment ends it there.
//!
//! **One check of every name.** Wherever a dotted name stands in a statement, a routine, trigger
//! or event body included, its every part is looked at: a name of three or more parts, or one
//! whose first part is another database of the server, a database the server keeps for itself
//! (`mysql`, `sys`, `performance_schema`; `information_schema`, which cannot be written, may be
//! read), is refused. An unqualified name is the load connection's database, which the file
//! cannot leave: `USE` of another database is refused. A dotted name written in a way the tools
//! never write (a part that starts with a digit after the dot, which this lexer reads as a
//! number) is refused rather than interpreted.
//!
//! | Statement | Verdict |
//! |---|---|
//! | `SET` of [`SESSION_SETTINGS`] and user variables, to a literal, a variable or `@@` a setting | pass |
//! | `SET @@SESSION.SQL_LOG_BIN`, `SET @@GLOBAL.GTID_PURGED` | drop: the binary log and the replication state are the server's |
//! | `SET` of anything else, `GLOBAL`, `PERSIST`, a `sql_mode` with `ANSI_QUOTES` or `NO_BACKSLASH_ESCAPES` | refuse |
//! | `CREATE DATABASE` and `USE` of the file's one database (`--databases`) | drop: its objects go into the new database |
//! | `CREATE DATABASE` or `USE` of a second database, `DROP`/`ALTER DATABASE` | refuse |
//! | `CREATE TABLE`, `VIEW`, `TRIGGER`, `PROCEDURE`, `FUNCTION`, `EVENT`, `SEQUENCE` (`DEFINER=` kept) | pass, except a table that reaches outside the server's data (`DATA`/`INDEX DIRECTORY`, `CONNECTION=`, a remote or file engine), `… SONAME`, `CREATE TABLE … SELECT`/`LIKE`, `TEMPORARY` |
//! | `DROP TABLE`, `VIEW`, `TRIGGER`, `PROCEDURE`, `FUNCTION`, `EVENT`, `SEQUENCE` | pass |
//! | `INSERT [IGNORE]`/`REPLACE INTO <table> [(<columns>)] VALUES` of literals | pass |
//! | `ALTER TABLE <t> DISABLE KEYS`/`ENABLE KEYS`, `ANALYZE TABLE <t> UPDATE HISTOGRAM ON …` | pass |
//! | `SELECT SETVAL(<sequence>, <literals>)` (MariaDB) | pass |
//! | `LOCK TABLES`, `UNLOCK TABLES` | drop: they protect nothing in a database of the load's own |
//! | `START TRANSACTION`, `COMMIT` | pass |
//! | `/*M!999999\- enable the sandbox mode */` | drop: a client command |
//! | anything else, a client command (`\!`, `source`, `system`), two statements in one | refuse |
//!
//! Where a statement can start, at the top or anywhere inside a body (after `;`, `BEGIN`, `THEN`,
//! `ELSE`, `DO`, `LOOP`, `REPEAT`, a label, a handler's conditions, a routine's header), these
//! are refused: `GRANT`, `REVOKE`, `INSTALL`/`UNINSTALL`, `SHUTDOWN`, `RESTART`, `KILL`, `FLUSH`,
//! `PURGE`, `RESET`, `CLONE`, `CHANGE`, `START` (but `START TRANSACTION`), `STOP`, `BINLOG`,
//! `LOAD`, and a `SET` of a `GLOBAL` or `PERSIST` setting or a password. Elsewhere those words are
//! names (`UPDATE users SET password = …`, a variable `reset`), which people write unquoted in
//! bodies. Where the reading of a header is not sure, more positions count as a statement's
//! start, never fewer. Anywhere at all: `INTO OUTFILE`/`DUMPFILE`, `INFILE`, `IDENTIFIED`,
//! `SONAME`, `SQL_LOG_BIN`, `PERSIST_ONLY`, a tablespace, a data or index directory, a
//! `CONNECTION`; users, roles, servers, databases and the instance after `CREATE`, `DROP`,
//! `ALTER` or `RENAME`; `PREPARE`/`EXECUTE`/`DEALLOCATE` outside a procedure's body. A procedure
//! may build a statement from a string, which nothing here can read, and run it whenever it is
//! called: by a trigger the import's own rows fire, or by an event the file makes, which the
//! server runs on its schedule (with `event_scheduler` on, the default from MySQL 8.0), during
//! the import too and before it commits, with the event's definer's rights.

use crate::Dialect;
use crate::lexer::{Lexer, Reading, STATEMENT_TOKENS, Token, TokenKind, tokenize};
use crate::refusal::unquoted;
use crate::splitter::{Line, Statement};

use super::Verdict;

/// The session settings a dump may set or read.
pub const SESSION_SETTINGS: &[&str] = &[
    "character_set_client",
    "character_set_results",
    "collation_connection",
    "time_zone",
    "unique_checks",
    "foreign_key_checks",
    "sql_mode",
    "sql_notes",
    "note_verbosity",
    "autocommit",
];

/// The client character sets a dump may name: those in which a byte 0x5C is always a backslash.
pub const CHARSETS: &[&str] = &["utf8mb4", "utf8mb3", "utf8", "binary"];

/// The table engines a dump may make a table with: none reads or writes outside the server's own
/// data folder.
pub const ENGINES: &[&str] =
    &["innodb", "myisam", "memory", "heap", "aria", "archive", "csv", "blackhole", "mrg_myisam", "merge", "rocksdb", "sequence"];

/// The `sql_mode` flags that change how quotes read, and the combination modes that hold one.
const QUOTE_MODES: &[&str] = &["ANSI_QUOTES", "NO_BACKSLASH_ESCAPES", "ANSI", "DB2", "MAXDB", "MSSQL", "ORACLE", "POSTGRESQL"];

/// The databases a server keeps for itself, which a dump of a database of its own never names.
const SERVER_DATABASES: &[&str] = &["mysql", "sys", "performance_schema"];

/// Words refused anywhere in a statement: what reaches past the new database, the session or the
/// server's data, and is never a name a dump's own objects or bodies use.
const NEVER: &[&str] =
    &["OUTFILE", "DUMPFILE", "INFILE", "PERSIST_ONLY", "SQL_LOG_BIN", "IDENTIFIED", "SONAME", "TABLESPACE", "LOGFILE", "DIRECTORY", "CONNECTION"];

/// Words refused anywhere after one of `CREATE`, `DROP`, `ALTER`, `RENAME`: objects of the server,
/// not of a database.
const SERVER_OBJECTS: &[&str] = &["DATABASE", "SCHEMA", "USER", "ROLE", "SERVER", "INSTANCE"];

/// Statement words refused where a statement can start: each begins a statement that reaches past
/// the new database. As a name (a column, a variable) they are harmless, and people use some
/// (`password`, `reset`, `master`) as names in routine bodies.
const HEADS: &[&str] = &[
    "GRANT",
    "REVOKE",
    "INSTALL",
    "UNINSTALL",
    "SHUTDOWN",
    "RESTART",
    "KILL",
    "FLUSH",
    "PURGE",
    "RESET",
    "CLONE",
    "CHANGE",
    "STOP",
    "BINLOG",
    "LOAD",
];

/// Words refused in a `SET` that starts a statement inside a body, except as a part after a `.`
/// (`NEW.password`): what sets a global or persisted setting, a password, or how the session
/// reads text.
const SET_WORDS: &[&str] =
    &["GLOBAL", "PERSIST", "PASSWORD", "SQL_MODE", "NAMES", "CHARACTER_SET_CLIENT", "CHARACTER_SET_CONNECTION", "COLLATION_CONNECTION"];

/// The words that a statement inside a body may start right after: the end of the one before,
/// a block's start, a branch's or a loop's.
const OPENERS: &[&str] = &["BEGIN", "THEN", "ELSE", "DO", "LOOP", "REPEAT"];

/// The routine characteristics that may stand between a procedure's parameters and its body.
fn characteristic(s: &Toks<'_>, i: usize) -> Option<usize> {
    if s.is(i, "COMMENT") && s.kind(i + 1) == Some(TokenKind::String) {
        return Some(i + 2);
    }
    for words in [
        &["LANGUAGE", "SQL"][..],
        &["NOT", "DETERMINISTIC"],
        &["DETERMINISTIC"],
        &["CONTAINS", "SQL"],
        &["NO", "SQL"],
        &["READS", "SQL", "DATA"],
        &["MODIFIES", "SQL", "DATA"],
        &["SQL", "SECURITY", "DEFINER"],
        &["SQL", "SECURITY", "INVOKER"],
    ] {
        if s.words_are(i, words) {
            return Some(i + words.len());
        }
    }
    None
}

/// Every index at which a statement may start: the statement's first token, and in a body each
/// token a statement inside it can start at. Where the reading is not sure (a function's header,
/// a handler's conditions), more indices count, not fewer: a name there is then read as a
/// statement word, which only refuses more.
fn heads(s: &Toks<'_>, body: Option<&str>) -> Vec<bool> {
    let n = s.t.len();
    let mut head = vec![false; n];
    fn mark(k: usize, head: &mut [bool]) {
        if let Some(h) = head.get_mut(k) {
            *h = true;
        }
    }
    mark(0, &mut head);
    let Some(kind) = body else { return head };
    let at = create_kind(s).unwrap_or(0);
    match kind {
        "PROCEDURE" | "FUNCTION" => {
            let open = (at..n).find(|&k| s.text(k) == Some("("));
            let close = open.and_then(|o| s.close_of(o));
            let Some(close) = close else {
                // No parameter list where one must be: every token counts.
                return vec![true; n];
            };
            if kind == "PROCEDURE" {
                let mut i = close + 1;
                while let Some(next) = characteristic(s, i) {
                    i = next;
                }
                mark(i, &mut head);
            } else {
                // A function's return type and characteristics, up to its body's block: a `SET`
                // there is a character set's (`CHARACTER SET utf8mb4`) when `CHARACTER` is before it.
                for k in close + 1..n {
                    if s.depth(k) != s.depth(close) {
                        continue;
                    }
                    if !(s.is(k, "SET") && s.is(k.wrapping_sub(1), "CHARACTER")) {
                        mark(k, &mut head);
                    }
                    if s.is(k, "BEGIN") {
                        break;
                    }
                }
            }
        }
        "TRIGGER" => {
            let Some(row) = (at..n).find(|&k| s.words_are(k, &["FOR", "EACH", "ROW"])) else { return vec![true; n] };
            let after = row + 3;
            mark(after, &mut head);
            if s.is(after, "FOLLOWS") || s.is(after, "PRECEDES") {
                mark(after + 2, &mut head);
            }
        }
        _ => {}
    }
    for k in 0..n {
        let opener = s.text(k) == Some(";") || OPENERS.iter().any(|w| s.is(k, w));
        // A label: `name:` not followed by `=` (`:=` assigns).
        let label = s.text(k) == Some(":") && k > 0 && s.name(k - 1).is_some() && s.text(k + 1) != Some("=");
        if opener || label {
            mark(k + 1, &mut head);
        }
        // MariaDB's `BEGIN NOT ATOMIC` opens a block as `BEGIN` does.
        if s.is(k, "BEGIN") && s.words_are(k + 1, &["NOT", "ATOMIC"]) {
            mark(k + 3, &mut head);
        }
        if s.words_are(k, &["HANDLER", "FOR"]) {
            // `FOR <condition>, …`: SQLSTATE [VALUE] '…', NOT FOUND, or one word or number.
            let mut i = k + 2;
            loop {
                mark(i, &mut head);
                i = if s.is(i, "SQLSTATE") {
                    if s.is(i + 1, "VALUE") { i + 3 } else { i + 2 }
                } else if s.words_are(i, &["NOT", "FOUND"]) {
                    i + 2
                } else {
                    i + 1
                };
                if s.text(i) != Some(",") {
                    mark(i, &mut head);
                    break;
                }
                i += 1;
            }
        }
    }
    head
}

/// A statement word of [`HEADS`] where a statement starts, and in a `SET` there a word of
/// [`SET_WORDS`] (up to the `SET`'s end).
fn heads_refused(s: &Toks<'_>, body: Option<&str>) -> Option<Verdict> {
    let head = heads(s, body);
    for (k, _) in head.iter().enumerate().filter(|(_, h)| **h) {
        let Some(w) = s.word(k) else { continue };
        if HEADS.contains(&w.as_str()) || (w == "START" && !s.is(k + 1, "TRANSACTION")) {
            return Some(Verdict::Refuse { why: format!("{w}, a statement that reaches past the new database") });
        }
        if w != "SET" || s.is(k.wrapping_sub(1), "CHARACTER") {
            continue;
        }
        let depth = s.depth(k);
        for j in k + 1..s.t.len() {
            if s.depth(j) == depth && s.text(j) == Some(";") {
                break;
            }
            let Some(x) = s.word(j) else { continue };
            // A name's part after a dot is not a setting's, but after `@@SESSION.` or `@@LOCAL.`
            // it is the session's own setting.
            let scoped = (s.is(j.wrapping_sub(2), "SESSION") || s.is(j.wrapping_sub(2), "LOCAL")) && s.text(j.wrapping_sub(3)) == Some("@");
            let part = s.text(j - 1) == Some(".") && !scoped;
            // `@name` is a user variable's name; `@@GLOBAL` is a scope.
            let user_variable = s.text(j - 1) == Some("@") && s.text(j.wrapping_sub(2)) != Some("@");
            if SET_WORDS.contains(&x.as_str()) && !part && !(x == "PASSWORD" && user_variable) {
                return Some(Verdict::Refuse { why: format!("SET … {x}, which reaches past the new database") });
            }
        }
    }
    None
}

/// The dynamic-statement words, allowed in a procedure's body only.
const DYNAMIC: &[&str] = &["PREPARE", "EXECUTE", "DEALLOCATE"];

const BINLOG: &str = "the binary log and the replication state are the server's, not the import's";
const OWN_DATABASE: &str = "the file's own database: its objects go into the new database";
const LOCKS: &str = "table locks protect nothing in a database the import holds alone";
const REPOINTED: &str = "a column default reads the new database's sequence instead of the file's own database's";
const SANDBOX: &str = "a client command that means nothing without the client";

/// What the import is loading into.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    /// The new database's name.
    pub database: &'a str,
    /// Every other database of the server the login can see.
    pub others: &'a [String],
    /// The database the file says it was made from (its header's `Database:`), if it says one.
    pub own: Option<&'a str>,
}

/// The allowlist over one file: it remembers the file's own database (`--databases`).
#[derive(Clone, Debug, Default)]
pub struct Filter {
    own: Option<String>,
    /// Column defaults re-pointed to the new database's sequence, and the first table that has one.
    repointed: u64,
    first_repointed: Option<String>,
    /// An object statement has passed: a `USE` or `CREATE DATABASE` of any database but the
    /// file's own after it is refused.
    started: bool,
    /// User variables (lower case) that hold a saved setting, each with that setting: the only
    /// variables a setting of [`READING_SETTINGS`] may be set from.
    saved: Vec<(String, String)>,
}

impl Filter {
    pub fn new() -> Filter {
        Filter::default()
    }

    /// What a client command line gets: mariadb-dump's sandbox line is dropped, anything else
    /// (`\!`, `\.`, `\C`) is refused.
    pub fn line(&mut self, l: &Line) -> Verdict {
        line(l)
    }

    /// What a statement gets.
    pub fn statement(&mut self, st: &Statement, t: &Target<'_>) -> Verdict {
        let s = Toks::new(&st.text);
        if s.over {
            return Verdict::Refuse {
                why: format!(
                    "the statement has more than {STATEMENT_TOKENS} words, numbers, names and signs, more than dbee checks in one statement"
                ),
            };
        }
        if s.t.is_empty() {
            return Verdict::Drop { why: "an empty statement" };
        }
        if let Some(no) = spelling_refused(&s) {
            return no;
        }
        if let Some(no) = double_quoted_name(&s) {
            return no;
        }
        if gated_comment_misread(&s.src) {
            return refuse(
                "a version-gated comment whose first */ falls inside a string, a quoted name or a comment: a server that skips the comment reads the rest otherwise",
            );
        }
        let body = body_kind(&s);
        if st.inner_semicolon && body.is_none() {
            return refuse("two statements in one text, which a dump never writes outside a body");
        }
        match s.word(0).as_deref() {
            Some("SET") => return self.set(&s),
            Some("USE") => return self.use_database(&s),
            Some("CREATE") if s.is(1, "DATABASE") || s.is(1, "SCHEMA") => return self.create_database(&s),
            Some("LOCK") if s.is(1, "TABLES") || s.is(1, "TABLE") => return locks(&s, 2),
            Some("UNLOCK") if s.is(1, "TABLES") && s.t.len() == 2 => return Verdict::Drop { why: LOCKS },
            _ => {}
        }
        if let Some(no) = words_refused(&s, body).or_else(|| heads_refused(&s, body)) {
            return no;
        }
        let repoints = match self.repoints(&s, t) {
            Ok(r) => r,
            Err(no) => return no,
        };
        if let Some(no) = names_refused(&s, t, &repoints) {
            return no;
        }
        let verdict = match s.word(0).as_deref() {
            Some("CREATE") => create(&s, body),
            Some("DROP") => drop(&s),
            Some("INSERT" | "REPLACE") => insert(&s),
            Some("ALTER") if s.is(1, "TABLE") => alter_keys(&s),
            Some("ANALYZE") if s.is(1, "TABLE") => histogram(&s),
            Some("SELECT" | "DO") => setval(&s),
            Some("START") if s.is(1, "TRANSACTION") && s.t.len() == 2 => Verdict::Pass,
            Some("COMMIT") if s.t.len() == 1 => Verdict::Pass,
            _ => not_listed(&s),
        };
        self.started |= verdict == Verdict::Pass;
        if verdict != Verdict::Pass || repoints.is_empty() {
            return verdict;
        }
        self.repointed = self.repointed.saturating_add(repoints.len() as u64);
        if self.first_repointed.is_none() {
            self.first_repointed = create_kind(&s).and_then(|at| s.name(if s.words_are(at + 1, &["IF", "NOT", "EXISTS"]) { at + 4 } else { at + 1 }));
        }
        Verdict::Rewrite { text: s.replaced(&repoints, &quoted(t.database)), why: REPOINTED }
    }

    /// `SET` of session settings and user variables as the tools write it.
    fn set(&mut self, s: &Toks<'_>) -> Verdict {
        let mut i = 1;
        let mut dropped = false;
        loop {
            // `SET NAMES <charset> [COLLATE <collation>]`
            if s.is(i, "NAMES") {
                let Some(cs) = s.value(i + 1) else { return not_listed(s) };
                if !CHARSETS.iter().any(|c| cs.eq_ignore_ascii_case(c)) {
                    return Verdict::Refuse { why: format!("SET NAMES {cs}: only the UTF-8 family and binary are read") };
                }
                i += 2;
                if s.is(i, "COLLATE") {
                    if s.value(i + 1).is_none() {
                        return not_listed(s);
                    }
                    i += 2;
                }
            } else {
                let Some((what, after)) = variable(s, i) else { return not_listed(s) };
                if !matches!(s.text(after), Some("=")) && !(s.text(after) == Some(":") && s.text(after + 1) == Some("=")) {
                    return not_listed(s);
                }
                let value = if s.text(after) == Some(":") { after + 2 } else { after + 1 };
                let Some(mut end) = set_value(s, value) else {
                    return refuse("SET to something other than a literal, a variable or a setting, which a dump never writes");
                };
                let source = source_of(s, value);
                match what {
                    Var::User(name) => {
                        self.saved.retain(|(v, _)| *v != name);
                        if let Source::Setting(setting) = source
                            && self.saved.len() < SAVED_MAX
                        {
                            self.saved.push((name, setting));
                        }
                    }
                    Var::Binlog => dropped = true,
                    Var::Gtid => {
                        // `/*!80000 '+'*/ '<set>'`: two strings, the first in an executable comment.
                        while s.kind(end) == Some(TokenKind::String) {
                            end += 1;
                        }
                        dropped = true;
                    }
                    Var::Session(name) => {
                        let saved = |v: &str| self.saved.iter().any(|(sv, setting)| sv == v && *setting == name);
                        let reading = READING_SETTINGS.contains(&name.as_str());
                        match source {
                            Source::User(v) if reading && !saved(&v) => {
                                return Verdict::Refuse {
                                    why: format!(
                                        "{name} set from @{v}, which does not hold the saved {name}: only a literal or the setting's own saved value is read"
                                    ),
                                };
                            }
                            Source::Setting(other) if reading && other != name => {
                                return Verdict::Refuse { why: format!("{name} set from @@{other}, another setting") };
                            }
                            _ => {}
                        }
                        if let Some(no) = session_value(s, &name, value) {
                            return no;
                        }
                    }
                }
                i = end;
            }
            match s.text(i) {
                None => break,
                Some(",") => i += 1,
                _ => return not_listed(s),
            }
        }
        if dropped { Verdict::Drop { why: BINLOG } } else { Verdict::Pass }
    }

    /// How many column defaults were made to read the new database's sequence, and the first
    /// table that has one.
    pub fn repointed(&self) -> (u64, Option<&str>) {
        (self.repointed, self.first_repointed.as_deref())
    }

    /// The token indices of the database qualifiers a `CREATE TABLE`'s column defaults name as
    /// MariaDB's tools write them, `DEFAULT nextval(<db>.<sequence>)`: the file's own database,
    /// which is to read as the new one. A default that reads a sequence of any other database is
    /// refused.
    fn repoints(&self, s: &Toks<'_>, t: &Target<'_>) -> Result<Vec<usize>, Verdict> {
        let table = s.is(0, "CREATE") && create_kind(s).is_some_and(|at| s.is(at, "TABLE"));
        if !table {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for k in 0..s.t.len() {
            let shape = s.is(k, "DEFAULT")
                && s.is(k + 1, "NEXTVAL")
                && s.text(k + 2) == Some("(")
                && s.text(k + 4) == Some(".")
                && s.name(k + 5).is_some()
                && s.text(k + 6) == Some(")");
            let Some(db) = s.name(k + 3).filter(|_| shape) else { continue };
            let own = self.own.as_deref() == Some(db.as_str()) || t.own == Some(db.as_str());
            if !own {
                return Err(Verdict::Refuse {
                    why: format!(
                        "a column default reads the sequence {db}.{}, of another database than the file's own",
                        s.name(k + 5).unwrap_or_default()
                    ),
                });
            }
            found.push(k + 3);
        }
        Ok(found)
    }

    /// `USE <db>`: the file's one database is dropped (the load stays in the new one); another is
    /// refused.
    fn use_database(&mut self, s: &Toks<'_>) -> Verdict {
        let Some(name) = s.name(1).filter(|_| s.t.len() == 2) else { return not_listed(s) };
        self.own_database(name)
    }

    /// `CREATE DATABASE [IF NOT EXISTS] <db> [options]` as `--databases` writes it.
    fn create_database(&mut self, s: &Toks<'_>) -> Verdict {
        let at = if s.words_are(2, &["IF", "NOT", "EXISTS"]) { 5 } else { 2 };
        let Some(name) = s.name(at) else { return not_listed(s) };
        // The options `--databases` writes: a character set, a collation, encryption, each a word
        // or a string after a word.
        let options = (at + 1..s.t.len())
            .all(|k| matches!(s.kind(k), Some(TokenKind::String | TokenKind::Ident | TokenKind::Keyword)) || s.text(k) == Some("="));
        if !options {
            return not_listed(s);
        }
        self.own_database(name)
    }

    fn own_database(&mut self, name: String) -> Verdict {
        // `--databases` writes `USE` of its one database again before the final views; a first
        // database named after the file's objects began is a switch.
        if self.started && self.own.as_deref() != Some(name.as_str()) {
            return Verdict::Refuse { why: format!("a switch to the database {name} after the file's first objects, which a dump never writes") };
        }
        match &self.own {
            None => {
                self.own = Some(name);
                Verdict::Drop { why: OWN_DATABASE }
            }
            Some(own) if *own == name => Verdict::Drop { why: OWN_DATABASE },
            Some(own) => Verdict::Refuse {
                why: format!("a second database ({name}) after {own}: the file holds more than one database; export one database on its own"),
            },
        }
    }
}

/// What a client command line gets.
pub fn line(l: &Line) -> Verdict {
    let text = String::from_utf8_lossy(&l.text);
    if text.trim_end().starts_with("/*M!999999\\- enable the sandbox mode */") {
        return Verdict::Drop { why: SANDBOX };
    }
    let word = text.split_whitespace().next().unwrap_or("");
    Verdict::Refuse { why: format!("a client command ({word}) is not run at import") }
}

/// A name as MySQL reads a backquoted identifier.
fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn refuse(why: &str) -> Verdict {
    Verdict::Refuse { why: why.to_owned() }
}

fn not_listed(s: &Toks<'_>) -> Verdict {
    let words: Vec<String> = (0..s.t.len().min(3)).map_while(|k| s.word(k)).collect();
    let head = if words.is_empty() { s.text(0).unwrap_or("").to_owned() } else { words.join(" ") };
    Verdict::Refuse { why: format!("{head} is not a statement mysqldump or mariadb-dump writes") }
}

/// The kind of compound body the statement makes, when it makes one: `PROCEDURE`, `FUNCTION`,
/// `TRIGGER` or `EVENT`.
fn body_kind(s: &Toks<'_>) -> Option<&'static str> {
    if !s.is(0, "CREATE") {
        return None;
    }
    let at = create_kind(s)?;
    ["PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"].into_iter().find(|k| s.is(at, k))
}

/// The index of the object kind after `CREATE` and the clauses that may stand before it (`OR
/// REPLACE`, `ALGORITHM = …`, `DEFINER = …`, `SQL SECURITY …`, `AGGREGATE`).
fn create_kind(s: &Toks<'_>) -> Option<usize> {
    let mut i = 1;
    loop {
        if s.words_are(i, &["OR", "REPLACE"]) {
            i += 2;
        } else if s.is(i, "ALGORITHM") && s.text(i + 1) == Some("=") {
            i += 3;
        } else if s.is(i, "DEFINER") && s.text(i + 1) == Some("=") {
            i = definer_end(s, i + 2)?;
        } else if s.words_are(i, &["SQL", "SECURITY"]) {
            i += 3;
        } else if s.is(i, "AGGREGATE") {
            i += 1;
        } else {
            return Some(i);
        }
    }
}

/// The index after an account at `i`: `user@host` (each a name or a string), or `CURRENT_USER`
/// with or without `()`.
fn definer_end(s: &Toks<'_>, i: usize) -> Option<usize> {
    if s.is(i, "CURRENT_USER") {
        return Some(if s.text(i + 1) == Some("(") && s.text(i + 2) == Some(")") { i + 3 } else { i + 1 });
    }
    s.account_part(i)?;
    if s.text(i + 1) != Some("@") {
        return Some(i + 1);
    }
    s.account_part(i + 2)?;
    Some(i + 3)
}

/// Spellings the tools never write, refused rather than read: a name part after a dot that the
/// lexer reads as a number (`other.1t`, which the server reads as a name), and a quoted name
/// right after an `@` that is not an account's host.
fn spelling_refused(s: &Toks<'_>) -> Option<Verdict> {
    for k in 1..s.t.len() {
        let (Some(prev), Some(cur)) = (s.t.get(k - 1), s.t.get(k)) else { continue };
        let name_before = matches!(prev.kind, TokenKind::Keyword | TokenKind::Ident | TokenKind::QuotedIdent);
        let dotted_number = cur.kind == TokenKind::Number && s.text(k).is_some_and(|x| x.starts_with('.'));
        if name_before && dotted_number {
            return Some(refuse("a name part after a dot that starts with a digit, which a dump never writes"));
        }
    }
    None
}

/// The words of [`NEVER`], [`SERVER_OBJECTS`] after a word that makes or ends something, and
/// [`DYNAMIC`] outside a procedure, anywhere in the statement.
fn words_refused(s: &Toks<'_>, body: Option<&str>) -> Option<Verdict> {
    let mut after_ddl = false;
    for k in 0..s.t.len() {
        let Some(w) = s.word(k) else {
            after_ddl = false;
            continue;
        };
        // A word right after an `@` is a variable's name, a word after a `.` a name's part.
        if matches!(s.text(k.wrapping_sub(1)), Some("@" | ".")) && k > 0 {
            after_ddl = false;
            continue;
        }
        if NEVER.contains(&w.as_str()) {
            return Some(Verdict::Refuse { why: format!("{w}, which reaches past the new database") });
        }
        if after_ddl && SERVER_OBJECTS.contains(&w.as_str()) {
            return Some(Verdict::Refuse { why: format!("a statement on a {w}, which is the server's, not the new database's") });
        }
        if body != Some("PROCEDURE") && DYNAMIC.contains(&w.as_str()) {
            return Some(Verdict::Refuse { why: format!("{w}: a statement built from a string, which nothing can check before it runs") });
        }
        // `CREATE [OR REPLACE] [DEFINER…] USER` is caught by the account clause's own words only
        // when they follow at once; a statement start or a body's statement start both count.
        after_ddl = matches!(w.as_str(), "CREATE" | "DROP" | "ALTER" | "RENAME") || (after_ddl && matches!(w.as_str(), "OR" | "REPLACE" | "IF"));
    }
    None
}

/// Why a dotted name of the statement is refused: of three or more parts, or in another database
/// of the server or one of the server's own. A name after `@` (a variable, a definer's host) is
/// not an object's.
fn names_refused(s: &Toks<'_>, t: &Target<'_>, repoints: &[usize]) -> Option<Verdict> {
    let mut k = 0;
    while k < s.t.len() {
        let starts = s.name(k).is_some() && !(k > 0 && matches!(s.text(k - 1), Some("@" | ".")));
        if !starts || repoints.contains(&k) {
            k += 1;
            continue;
        }
        let mut parts = vec![s.name(k).unwrap_or_default()];
        let mut i = k + 1;
        while s.text(i) == Some(".") {
            match s.name(i + 1) {
                Some(p) => parts.push(p),
                None => break,
            }
            i += 2;
        }
        k = i;
        if parts.len() < 2 {
            continue;
        }
        if parts.len() > 2 {
            return Some(Verdict::Refuse { why: format!("the name {}, of more parts than a dump writes", parts.join(".")) });
        }
        let first = parts.first().map(String::as_str).unwrap_or("");
        if first.eq_ignore_ascii_case(t.database) {
            continue;
        }
        if first.eq_ignore_ascii_case("information_schema") {
            if read_only_use(s) {
                continue;
            }
            return Some(Verdict::Refuse { why: format!("{}: information_schema is only read, by a view or a routine", parts.join(".")) });
        }
        if SERVER_DATABASES.iter().any(|d| first.eq_ignore_ascii_case(d)) || t.others.iter().any(|d| first.eq_ignore_ascii_case(d)) {
            return Some(Verdict::Refuse { why: format!("{}: an object in the database {first}, which is not the new database", parts.join(".")) });
        }
    }
    None
}

/// `information_schema` may be named where a statement only defines something (a view, a
/// routine, a trigger, an event): the server lets nothing write to it.
fn read_only_use(s: &Toks<'_>) -> bool {
    s.is(0, "CREATE")
}

/// The index after the object named at `i` where a statement names one at its top level: a bare
/// name. A database-qualified name there is refused, whatever the database: after its `USE`, a
/// dump names its objects bare.
fn object(s: &Toks<'_>, i: usize) -> Result<usize, Verdict> {
    if s.name(i).is_none() {
        return Err(not_listed(s));
    }
    if s.text(i + 1) == Some(".") {
        let name = s.skip_name(i).map(|end| (i..end).filter_map(|k| s.name(k)).collect::<Vec<_>>().join(".")).unwrap_or_default();
        return Err(Verdict::Refuse { why: format!("{name}: a database-qualified name where a dump names its objects bare") });
    }
    Ok(i + 1)
}

/// What a `SET` assigns to.
enum Var {
    /// `@name`, its name in lower case.
    User(String),
    /// One of [`SESSION_SETTINGS`], lower case.
    Session(String),
    /// `@@SESSION.SQL_LOG_BIN`.
    Binlog,
    /// `@@GLOBAL.GTID_PURGED`.
    Gtid,
}

/// The variable at `i` and the index after it: `@name`, `@@name`, `@@SESSION.name`, `name`, or
/// `@@GLOBAL.GTID_PURGED`; `None` for anything else.
fn variable(s: &Toks<'_>, i: usize) -> Option<(Var, usize)> {
    if s.text(i) == Some("@") && s.text(i + 1) != Some("@") {
        let name = s.name(i + 1)?.to_lowercase();
        return (s.text(i + 2) != Some(".")).then_some((Var::User(name), i + 2));
    }
    let (scope, at) = if s.text(i) == Some("@") && s.text(i + 1) == Some("@") {
        if s.text(i + 3) == Some(".") { (s.word(i + 2), i + 4) } else { (None, i + 2) }
    } else {
        (None, i)
    };
    let name = s.word(at)?.to_ascii_lowercase();
    if s.text(at + 1) == Some(".") {
        return None;
    }
    match (scope.as_deref(), name.as_str()) {
        (Some("GLOBAL"), "gtid_purged") => Some((Var::Gtid, at + 1)),
        (Some("SESSION"), "sql_log_bin") => Some((Var::Binlog, at + 1)),
        (None | Some("SESSION"), n) if SESSION_SETTINGS.contains(&n) => Some((Var::Session(name), at + 1)),
        _ => None,
    }
}

/// The index after a `SET` value at `i`: a literal (a signed number, a string, a word such as
/// `utf8mb4` or `ON`), `@name`, or `@@<setting>` of [`SESSION_SETTINGS`] or `SESSION.SQL_LOG_BIN`.
fn set_value(s: &Toks<'_>, i: usize) -> Option<usize> {
    if s.text(i) == Some("@") {
        if s.text(i + 1) == Some("@") {
            let (scope, at) = if s.text(i + 3) == Some(".") { (s.word(i + 2), i + 4) } else { (None, i + 2) };
            let name = s.word(at)?.to_ascii_lowercase();
            let known = SESSION_SETTINGS.contains(&name.as_str()) || name == "sql_log_bin";
            return (known && matches!(scope.as_deref(), None | Some("SESSION")) && s.text(at + 1) != Some(".")).then_some(at + 1);
        }
        s.name(i + 1)?;
        return (s.text(i + 2) != Some(".")).then_some(i + 2);
    }
    let i = if matches!(s.text(i), Some("-" | "+")) && s.kind(i + 1) == Some(TokenKind::Number) { i + 1 } else { i };
    match s.kind(i)? {
        TokenKind::String if s.text(i).is_some_and(|x| x.starts_with('\'')) => Some(i + 1),
        TokenKind::Number => Some(i + 1),
        // `DEFAULT` is the server's global value, which may hold anything.
        TokenKind::Keyword | TokenKind::Ident if !s.is(i, "DEFAULT") && s.text(i + 1) != Some("(") && s.text(i + 1) != Some(".") => Some(i + 1),
        _ => None,
    }
}

/// The settings of how the server reads a statement's text and sends results: set only from a
/// literal the filter reads, or from a user variable that saved that same setting.
const READING_SETTINGS: &[&str] = &["sql_mode", "character_set_client", "character_set_results", "collation_connection"];

/// The character sets whose bytes this filter reads as the server does: in each, a byte below
/// 0x80 is always that ASCII character, so a quote or a backslash is never part of another one.
pub const READ_CHARSETS: &[&str] = &["utf8mb4", "utf8mb3", "utf8", "binary", "latin1", "ascii"];

/// Why a session that reads text as `sql_mode` and the character sets (or collations) `charsets`
/// say cannot load a file this filter judged: a mode that changes how quotes or backslashes read,
/// or a character set in which a byte below 0x80 can be part of a character.
pub fn session_refused(sql_mode: &str, charsets: &[&str]) -> Option<String> {
    if let Some(m) = sql_mode.split(',').map(str::trim).find(|m| QUOTE_MODES.iter().any(|q| m.eq_ignore_ascii_case(q))) {
        return Some(format!("the session's sql_mode holds {m}, which changes how quotes read"));
    }
    for c in charsets {
        let set = c.split('_').next().unwrap_or(c);
        if !READ_CHARSETS.iter().any(|r| set.eq_ignore_ascii_case(r)) {
            return Some(format!("the session reads text as {c}, in which a quote's byte can be part of another character"));
        }
    }
    None
}

/// The most saved settings the filter remembers; a dump saves about ten.
const SAVED_MAX: usize = 64;

/// Where a `SET` value at `i` comes from.
enum Source {
    /// A literal or a word.
    Literal,
    /// `@name`, lower case.
    User(String),
    /// `@@[SESSION.]name`, lower case.
    Setting(String),
}

fn source_of(s: &Toks<'_>, i: usize) -> Source {
    if s.text(i) != Some("@") {
        return Source::Literal;
    }
    if s.text(i + 1) == Some("@") {
        let at = if s.text(i + 3) == Some(".") { i + 4 } else { i + 2 };
        return Source::Setting(s.word(at).unwrap_or_default().to_ascii_lowercase());
    }
    Source::User(s.name(i + 1).unwrap_or_default().to_lowercase())
}

/// The words after which only a table's name stands.
const BEFORE_A_TABLE: &[&str] = &["FROM", "INTO", "UPDATE", "JOIN", "TABLE", "TRUNCATE", "REFERENCES"];

/// A `"…"` string where only a name can stand: next to a `.` or after a word of
/// [`BEFORE_A_TABLE`]. The tools write names in backquotes; a session with `ANSI_QUOTES` would
/// read it as a name the filter never judged.
fn double_quoted_name(s: &Toks<'_>) -> Option<Verdict> {
    for k in 0..s.t.len() {
        let quoted = s.kind(k) == Some(TokenKind::String) && s.text(k).is_some_and(|x| x.starts_with('"'));
        if !quoted {
            continue;
        }
        let dotted = s.text(k + 1) == Some(".") || (k > 0 && s.text(k - 1) == Some("."));
        let table = k > 0 && BEFORE_A_TABLE.iter().any(|w| s.is(k - 1, w));
        if dotted || table {
            return Some(Verdict::Refuse { why: format!("{} where a name stands: a dump writes names in backquotes", s.text(k).unwrap_or("")) });
        }
    }
    None
}

/// Whether a version-gated comment's text ends, for a server that skips it, elsewhere than the
/// filter reads it: such a server ends the comment at its first `*/`, whatever it holds, while
/// the filter reads the comment's text as code. When that `*/` falls inside a string, a quoted
/// name or a line comment the filter reads, the two read the rest of the statement differently.
fn gated_comment_misread(src: &str) -> bool {
    let toks = tokenize(Dialect::MySql, src);
    for open in toks.iter().filter(|t| t.kind == TokenKind::ExecutableMark && src.get(t.range.clone()).is_some_and(|x| x.starts_with("/*"))) {
        let from = open.range.end;
        let Some(at) = src.get(from..).and_then(|rest| rest.find("*/")).map(|r| from + r) else { return true };
        let hidden = toks.iter().any(|t| {
            let block = t.kind == TokenKind::Comment && src.get(t.range.clone()).is_some_and(|x| x.starts_with("/*"));
            matches!(t.kind, TokenKind::String | TokenKind::QuotedIdent | TokenKind::Comment) && !block && t.range.start < at && at < t.range.end
        });
        if hidden {
            return true;
        }
    }
    false
}

/// Why setting `name` to the value at `i` is refused: a client character set outside the UTF-8
/// family, a `sql_mode` that changes how quotes read.
fn session_value(s: &Toks<'_>, name: &str, i: usize) -> Option<Verdict> {
    if s.text(i) == Some("@") {
        return None;
    }
    let value = s.value(i)?;
    match name {
        "character_set_client" if !CHARSETS.iter().any(|c| value.eq_ignore_ascii_case(c)) => {
            Some(Verdict::Refuse { why: format!("the client character set {value}: only the UTF-8 family and binary are read") })
        }
        "character_set_results" | "collation_connection" => session_refused("", &[&value]).map(|why| Verdict::Refuse { why }),
        "sql_mode" => value
            .split(',')
            .map(str::trim)
            .find(|m| QUOTE_MODES.iter().any(|q| m.eq_ignore_ascii_case(q)))
            .map(|m| Verdict::Refuse { why: format!("a sql_mode with {m}, which changes how quotes read") }),
        _ => None,
    }
}

/// `LOCK TABLES <t> [[AS] alias] READ [LOCAL] | [LOW_PRIORITY] WRITE, …`: dropped; refused when it
/// is anything else.
fn locks(s: &Toks<'_>, mut i: usize) -> Verdict {
    loop {
        let next = match object(s, i) {
            Ok(n) => n,
            Err(no) => return no,
        };
        i = next;
        while let Some(w) = s.word(i) {
            if !["READ", "WRITE", "LOCAL", "LOW_PRIORITY", "AS"].contains(&w.as_str()) {
                break;
            }
            i += 1;
        }
        match s.text(i) {
            None => return Verdict::Drop { why: LOCKS },
            Some(",") => i += 1,
            _ => return not_listed(s),
        }
    }
}

fn create(s: &Toks<'_>, body: Option<&str>) -> Verdict {
    let Some(at) = create_kind(s) else { return not_listed(s) };
    let name = if s.words_are(at + 1, &["IF", "NOT", "EXISTS"]) { at + 4 } else { at + 1 };
    if matches!(s.word(at).as_deref(), Some("VIEW" | "SEQUENCE" | "PROCEDURE" | "FUNCTION" | "TRIGGER" | "EVENT"))
        && let Err(no) = object(s, name)
    {
        return no;
    }
    // A trigger's table: the first `ON` after its name.
    if body == Some("TRIGGER")
        && let Some(on) = (name..s.t.len()).find(|&k| s.is(k, "ON"))
        && let Err(no) = object(s, on + 1)
    {
        return no;
    }
    // A body is the server's to compile; a function made from a library (`SONAME`) is caught by
    // the word scan.
    if body.is_some() {
        return Verdict::Pass;
    }
    match s.word(at).as_deref() {
        Some("VIEW") => Verdict::Pass,
        Some("SEQUENCE") => Verdict::Pass,
        Some("TABLE") => table(s, at + 1),
        Some("TEMPORARY") => refuse("a temporary table, which a dump never writes"),
        _ => not_listed(s),
    }
}

/// `CREATE TABLE`: refused when it copies another table (`LIKE`, `SELECT`) or names an engine
/// outside [`ENGINES`].
fn table(s: &Toks<'_>, at: usize) -> Verdict {
    let at = if s.words_are(at, &["IF", "NOT", "EXISTS"]) { at + 3 } else { at };
    let after = match object(s, at) {
        Ok(n) => n,
        Err(no) => return no,
    };
    if s.is(after, "LIKE") || (after..s.t.len()).any(|k| s.depth(k) == 0 && (s.is(k, "SELECT") || s.is(k, "AS") && s.is(k + 1, "SELECT"))) {
        return refuse("a table made from a query or another table, which a dump never writes");
    }
    // The tables a table's definition names: a foreign key's, a MERGE table's list.
    for k in after..s.t.len() {
        let named = if s.is(k, "REFERENCES") {
            vec![k + 1]
        } else if s.is(k, "UNION") && s.text(k + 1) == Some("=") && s.text(k + 2) == Some("(") {
            let close = s.close_of(k + 2).unwrap_or(s.t.len());
            (k + 3..close).filter(|&j| s.text(j - 1) == Some("(") || s.text(j - 1) == Some(",")).collect()
        } else {
            continue;
        };
        for j in named {
            if let Err(no) = object(s, j) {
                return no;
            }
        }
    }
    // At any depth: a partition names its own engine.
    for k in after..s.t.len() {
        if s.is(k, "ENGINE") {
            let v = if s.text(k + 1) == Some("=") { k + 2 } else { k + 1 };
            let engine = s.value(v).unwrap_or_default().to_ascii_lowercase();
            if !ENGINES.contains(&engine.as_str()) {
                return Verdict::Refuse { why: format!("the table engine {engine}, which can read or write outside the server's own data") };
            }
        }
    }
    Verdict::Pass
}

/// `DROP <kind> [IF EXISTS] <name>, …` of a kind a dump drops.
fn drop(s: &Toks<'_>) -> Verdict {
    let kinds = ["TABLE", "VIEW", "TRIGGER", "PROCEDURE", "FUNCTION", "EVENT", "SEQUENCE"];
    if !kinds.iter().any(|k| s.is(1, k)) {
        return not_listed(s);
    }
    let mut i = if s.words_are(2, &["IF", "EXISTS"]) { 4 } else { 2 };
    loop {
        let next = match object(s, i) {
            Ok(n) => n,
            Err(no) => return no,
        };
        i = next;
        match s.text(i) {
            None => return Verdict::Pass,
            Some(",") => i += 1,
            _ if s.is(i, "CASCADE") || s.is(i, "RESTRICT") => return if s.text(i + 1).is_none() { Verdict::Pass } else { not_listed(s) },
            _ => return not_listed(s),
        }
    }
}

/// `INSERT [IGNORE] INTO <t> [(<columns>)] VALUES (<literals>), …`, and `REPLACE INTO` the same.
fn insert(s: &Toks<'_>) -> Verdict {
    let mut i = 1;
    if s.is(0, "INSERT") && s.is(i, "IGNORE") {
        i += 1;
    }
    if !s.is(i, "INTO") {
        return not_listed(s);
    }
    let mut i = match object(s, i + 1) {
        Ok(n) => n,
        Err(no) => return no,
    };
    if s.text(i) == Some("(") {
        let Some(close) = s.close_of(i) else { return not_listed(s) };
        if !(i + 1..close).all(|k| s.name(k).is_some() || s.text(k) == Some(",")) {
            return not_listed(s);
        }
        i = close + 1;
    }
    if !(s.is(i, "VALUES") || s.is(i, "VALUE")) {
        return refuse("an INSERT other than INSERT … VALUES");
    }
    if literal_rows(s, i + 1) { Verdict::Pass } else { refuse("an INSERT whose values are not all literals") }
}

/// The rows after `VALUES` hold literals only, as the tools write them: `(value, …), …`, each value
/// a number (signed, or `0x…`), a string (`X'…'`, `b'…'`, with a `_charset` introducer or not),
/// `NULL`, `DEFAULT`, `TRUE` or `FALSE`. A function call, a subquery, an operator or a column
/// reference is something the server would evaluate, and is refused.
fn literal_rows(s: &Toks<'_>, from: usize) -> bool {
    let mut i = from;
    loop {
        if s.text(i) != Some("(") {
            return false;
        }
        i += 1;
        loop {
            let Some(next) = literal_value(s, i) else { return false };
            i = next;
            match s.text(i) {
                Some(",") => i += 1,
                Some(")") => {
                    i += 1;
                    break;
                }
                _ => return false,
            }
        }
        match s.text(i) {
            None => return true,
            Some(",") => i += 1,
            _ => return false,
        }
    }
}

/// The index after one literal value at `i`; `None` when it is not one.
fn literal_value(s: &Toks<'_>, mut i: usize) -> Option<usize> {
    if matches!(s.text(i), Some("-" | "+")) && s.kind(i + 1) == Some(TokenKind::Number) {
        i += 1;
    }
    // A character set introducer: `_binary '…'`, `_utf8mb4 0x…`.
    if matches!(s.kind(i), Some(TokenKind::Ident | TokenKind::Keyword))
        && s.text(i).is_some_and(|w| w.starts_with('_') && w.len() > 1 && w.bytes().skip(1).all(|b| b.is_ascii_alphanumeric()))
        && matches!(s.kind(i + 1), Some(TokenKind::String | TokenKind::Number))
    {
        i += 1;
    }
    match s.kind(i)? {
        TokenKind::String => {
            let text = s.text(i)?;
            // Not a `"…"` string: what it is depends on `ANSI_QUOTES`, and the tools write `'…'`.
            (!text.starts_with('"')).then_some(i + 1)
        }
        TokenKind::Number => Some(i + 1),
        TokenKind::Keyword | TokenKind::Ident => ["NULL", "DEFAULT", "TRUE", "FALSE"].iter().any(|w| s.is(i, w)).then_some(i + 1),
        _ => None,
    }
}

/// `ALTER TABLE <t> DISABLE KEYS` and `… ENABLE KEYS`.
fn alter_keys(s: &Toks<'_>) -> Verdict {
    let i = match object(s, 2) {
        Ok(n) => n,
        Err(no) => return no,
    };
    let keys = (s.is(i, "DISABLE") || s.is(i, "ENABLE")) && s.is(i + 1, "KEYS") && s.text(i + 2).is_none();
    if keys { Verdict::Pass } else { not_listed(s) }
}

/// `ANALYZE TABLE <t> UPDATE HISTOGRAM ON <column>, … [WITH <n> BUCKETS]`.
fn histogram(s: &Toks<'_>) -> Verdict {
    let i = match object(s, 2) {
        Ok(n) => n,
        Err(no) => return no,
    };
    if !s.words_are(i, &["UPDATE", "HISTOGRAM", "ON"]) {
        return not_listed(s);
    }
    let rest = (i + 3..s.t.len())
        .all(|k| s.name(k).is_some() && s.kind(k) != Some(TokenKind::String) || s.text(k) == Some(",") || s.kind(k) == Some(TokenKind::Number));
    if rest { Verdict::Pass } else { not_listed(s) }
}

/// MariaDB's `SELECT SETVAL(<sequence>, <number>, <number> [, <number>])`, which `mariadb-dump`
/// 11 and later writes as `DO SETVAL(…)`.
fn setval(s: &Toks<'_>) -> Verdict {
    if !(s.is(1, "SETVAL") && s.text(2) == Some("(")) {
        return not_listed(s);
    }
    let Some(close) = s.close_of(2) else { return not_listed(s) };
    if close + 1 != s.t.len() {
        return not_listed(s);
    }
    let mut i = match object(s, 3) {
        Ok(n) => n,
        Err(no) => return no,
    };
    while s.text(i) == Some(",") {
        let k = if s.text(i + 1) == Some("-") { i + 2 } else { i + 1 };
        if !(s.kind(k) == Some(TokenKind::Number) || s.is(k, "TRUE") || s.is(k, "FALSE")) {
            return refuse("SETVAL with arguments other than literals");
        }
        i = k + 1;
    }
    if i == close { Verdict::Pass } else { refuse("SETVAL with arguments other than literals") }
}

/// A statement's code tokens (whitespace, comments and the marks of executable comments
/// skipped), its operators one character each, over a text in which every byte at or above 0x80
/// stands as `q`: the lexer reads such bytes as a name's, so the tokens are the server's for any
/// bytes, and no word compared here holds a `q` the file did not.
struct Toks<'a> {
    raw: &'a [u8],
    src: String,
    t: Vec<Token>,
    depths: Vec<u32>,
    /// The statement has more tokens than [`STATEMENT_TOKENS`], each operator character counted
    /// as one: none is kept.
    over: bool,
}

impl<'a> Toks<'a> {
    fn new(raw: &'a [u8]) -> Toks<'a> {
        Toks::at_most(raw, STATEMENT_TOKENS)
    }

    /// The statement's tokens when it has at most `max`, whitespace and comments counted and each
    /// operator character as one; none, and `over`, when it has more. They are counted before
    /// any is kept.
    fn at_most(raw: &'a [u8], max: usize) -> Toks<'a> {
        let src: String = raw.iter().map(|&b| if b < 0x80 { char::from(b) } else { 'q' }).collect();
        let lexer = || Lexer::new(Dialect::MySql, &src, Reading::of(Dialect::MySql), 0);
        let (mut all, mut kept) = (0usize, 0usize);
        for tok in lexer() {
            let n = if tok.kind == TokenKind::Operator { tok.range.len() } else { 1 };
            all = all.saturating_add(n);
            if all > max {
                return Toks { raw, src: String::new(), t: Vec::new(), depths: Vec::new(), over: true };
            }
            if !matches!(tok.kind, TokenKind::Whitespace | TokenKind::Comment | TokenKind::ExecutableMark) {
                kept += n;
            }
        }
        let mut t = Vec::with_capacity(kept);
        for tok in lexer() {
            match tok.kind {
                TokenKind::Whitespace | TokenKind::Comment | TokenKind::ExecutableMark => {}
                TokenKind::Operator => {
                    for k in tok.range.clone() {
                        t.push(Token { kind: TokenKind::Operator, range: k..k + 1 });
                    }
                }
                _ => t.push(tok),
            }
        }
        let mut depth = 0u32;
        let mut depths = Vec::with_capacity(t.len());
        for tok in &t {
            let text = src.get(tok.range.clone()).unwrap_or("");
            if text == ")" {
                depth = depth.saturating_sub(1);
            }
            depths.push(depth);
            if text == "(" {
                depth = depth.saturating_add(1);
            }
        }
        Toks { raw, src, t, depths, over: false }
    }

    fn text(&self, i: usize) -> Option<&str> {
        self.t.get(i).and_then(|t| self.src.get(t.range.clone()))
    }

    fn kind(&self, i: usize) -> Option<TokenKind> {
        self.t.get(i).map(|t| t.kind)
    }

    fn depth(&self, i: usize) -> u32 {
        self.depths.get(i).copied().unwrap_or(0)
    }

    /// The unquoted word at `i`, upper case.
    fn word(&self, i: usize) -> Option<String> {
        matches!(self.kind(i)?, TokenKind::Keyword | TokenKind::Ident).then(|| self.text(i).map(str::to_ascii_uppercase)).flatten()
    }

    fn is(&self, i: usize, w: &str) -> bool {
        matches!(self.kind(i), Some(TokenKind::Keyword | TokenKind::Ident)) && self.text(i).is_some_and(|x| x.eq_ignore_ascii_case(w))
    }

    fn words_are(&self, i: usize, ws: &[&str]) -> bool {
        ws.iter().enumerate().all(|(k, w)| self.is(i + k, w))
    }

    /// A name at `i` as written (from the file's own bytes): a word, or a backquoted name without
    /// its quotes.
    fn name(&self, i: usize) -> Option<String> {
        let t = self.t.get(i)?;
        let raw = String::from_utf8_lossy(self.raw.get(t.range.clone())?);
        match t.kind {
            TokenKind::Keyword | TokenKind::Ident => Some(raw.into_owned()),
            TokenKind::QuotedIdent => unquoted(&raw, '\\'),
            _ => None,
        }
    }

    /// A user's or host's part of an account: a name or a plain `'…'` string.
    fn account_part(&self, i: usize) -> Option<()> {
        match self.kind(i)? {
            TokenKind::Keyword | TokenKind::Ident | TokenKind::QuotedIdent => Some(()),
            TokenKind::String if self.text(i).is_some_and(|x| x.starts_with('\'')) => Some(()),
            _ => None,
        }
    }

    /// A literal's or a word's value: a `'…'` string's text without its quotes.
    fn value(&self, i: usize) -> Option<String> {
        let t = self.t.get(i)?;
        let raw = String::from_utf8_lossy(self.raw.get(t.range.clone())?).into_owned();
        match t.kind {
            TokenKind::String if raw.starts_with('\'') => unquoted(&raw, '\\'),
            TokenKind::Number | TokenKind::Keyword | TokenKind::Ident => Some(raw),
            TokenKind::QuotedIdent => self.name(i),
            _ => None,
        }
    }

    /// The statement's bytes with each token at `at` replaced by `with`, nothing else changed.
    fn replaced(&self, at: &[usize], with: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.raw.len().saturating_add(with.len().saturating_mul(at.len())));
        let mut from = 0;
        for t in at.iter().filter_map(|&k| self.t.get(k)) {
            out.extend_from_slice(self.raw.get(from..t.range.start).unwrap_or(&[]));
            out.extend_from_slice(with.as_bytes());
            from = t.range.end;
        }
        out.extend_from_slice(self.raw.get(from..).unwrap_or(&[]));
        out
    }

    /// The index after a dotted name starting at `i`.
    fn skip_name(&self, mut i: usize) -> Option<usize> {
        self.name(i)?;
        i += 1;
        while self.text(i) == Some(".") {
            self.name(i + 1)?;
            i += 2;
        }
        Some(i)
    }

    /// The `)` that closes the `(` at `i`.
    fn close_of(&self, i: usize) -> Option<usize> {
        let d = self.depth(i);
        (i + 1..self.t.len()).find(|&k| self.depth(k) == d && self.text(k) == Some(")"))
    }
}

#[cfg(test)]
mod tests;
