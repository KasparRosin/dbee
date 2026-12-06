//! The SQLite allowlist: what the `sqlite3` shell's `.dump` (without virtual tables' schema
//! inserts) and dbee's own SQLite export write, and nothing else.
//!
//! | Statement | Verdict |
//! |---|---|
//! | `CREATE [UNIQUE] INDEX`, `CREATE TABLE`, `CREATE VIEW`, `CREATE TRIGGER` (with `IF NOT EXISTS`), of a name not starting with `sqlite_` | pass |
//! | `CREATE VIRTUAL TABLE … USING` a module of [`MODULES`] | pass |
//! | `INSERT INTO <table> [(<columns>)] VALUES …` of literals ([`literal_rows`]); `<table>` not one of SQLite's own but `sqlite_sequence` and `sqlite_stat1` | pass |
//! | `DELETE FROM sqlite_sequence`, `ANALYZE sqlite_schema` (or `sqlite_master`) | pass |
//! | `PRAGMA user_version = <integer>`, `PRAGMA application_id = <integer>` | pass |
//! | `PRAGMA foreign_keys=OFF`, `BEGIN TRANSACTION`, `COMMIT` | drop: the import's own transaction holds the whole file |
//! | a line the shell reads as its command (`.…`) | refuse |
//! | everything else (`ATTACH`, `DETACH`, `VACUUM`, other `PRAGMA`s, `writable_schema` among them, other transaction control) | refuse |

use crate::Dialect;
use crate::lexer::{STATEMENT_TOKENS, Token, TokenKind, significant, tokens_at_most};
use crate::refusal::unquoted;
use crate::splitter::{Line, Statement};

use super::Verdict;

/// The virtual table modules an import may create: those the SQLite dbee links has.
pub const MODULES: &[&str] = &["fts3", "fts4", "fts5", "rtree", "rtree_i32"];

/// SQLite's own tables a dump writes rows into.
const OWN_TABLES: &[&str] = &["sqlite_sequence", "sqlite_stat1"];

const FRAMING: &str = "the import's own transaction holds the whole file";

/// What a shell command line gets: refused, as the shell is not there to read it.
pub fn line(l: &Line) -> Verdict {
    let text = String::from_utf8_lossy(&l.text);
    let word = text.split_whitespace().next().unwrap_or("");
    Verdict::Refuse { why: format!("a sqlite3 shell command ({word}) is not run at import") }
}

/// What a statement gets.
pub fn statement(st: &Statement) -> Verdict {
    let Ok(text) = std::str::from_utf8(&st.text) else {
        return refuse("the statement is not UTF-8");
    };
    let s = Toks::new(text);
    if s.over {
        return Verdict::Refuse {
            why: format!("the statement has more than {STATEMENT_TOKENS} words, numbers, names and signs, more than dbee checks in one statement"),
        };
    }
    if s.t.is_empty() {
        return Verdict::Drop { why: "an empty statement" };
    }
    let n = s.t.len();
    match s.word(0).as_deref() {
        Some("CREATE") => create(&s),
        Some("INSERT") => insert(&s),
        Some("DELETE") if n == 3 && s.is(1, "FROM") && s.name_is(2, "sqlite_sequence") => Verdict::Pass,
        Some("ANALYZE") if n == 2 && (s.name_is(1, "sqlite_schema") || s.name_is(1, "sqlite_master")) => Verdict::Pass,
        Some("PRAGMA") => pragma(&s),
        Some("BEGIN") if n == 1 || (n == 2 && s.is(1, "TRANSACTION")) => Verdict::Drop { why: FRAMING },
        Some("COMMIT") if n == 1 => Verdict::Drop { why: FRAMING },
        Some("BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE") => {
            refuse("transaction control other than a bare BEGIN TRANSACTION or COMMIT")
        }
        _ => not_listed(&s),
    }
}

/// What a statement the allowlist passes makes or writes, for a replace of an open database:
/// each name as SQLite compares names, ASCII letters lower case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Touch {
    /// `CREATE <kind> <name>`, `kind` one of `table` (a virtual one too), `index`, `view` and
    /// `trigger`; `on`: the table an index or a trigger is on.
    Creates { kind: &'static str, name: String, on: Option<String> },
    /// `INSERT INTO <table>`.
    Fills(String),
    /// `DELETE FROM sqlite_sequence`: every table's counter.
    ClearsCounters,
    /// `PRAGMA user_version = n` or `PRAGMA application_id = n`: a setting of the whole
    /// database, `name` lower case, `value` the integer as written.
    Sets { name: String, value: String },
    /// Nothing of the database's objects: a `PRAGMA`, `ANALYZE`, the framing.
    Nothing,
}

/// What `st` makes or writes ([`Touch`]); [`Touch::Nothing`] for a statement [`statement`] does
/// not pass as one of these.
pub fn touch(st: &Statement) -> Touch {
    let Ok(text) = std::str::from_utf8(&st.text) else { return Touch::Nothing };
    let s = Toks::new(text);
    let folded = |i: usize| s.name(i).map(|n| n.to_ascii_lowercase());
    match s.word(0).as_deref() {
        Some("CREATE") => {
            let mut i = 1;
            if s.is(i, "UNIQUE") {
                i += 1;
            }
            let kind = if s.is(i, "VIRTUAL") && s.is(i + 1, "TABLE") {
                i += 1;
                "table"
            } else {
                match s.word(i).as_deref() {
                    Some("TABLE") => "table",
                    Some("INDEX") => "index",
                    Some("VIEW") => "view",
                    Some("TRIGGER") => "trigger",
                    _ => return Touch::Nothing,
                }
            };
            i += 1;
            if s.is(i, "IF") && s.is(i + 1, "NOT") && s.is(i + 2, "EXISTS") {
                i += 3;
            }
            let Some(name) = folded(i) else { return Touch::Nothing };
            let on = match kind {
                "index" | "trigger" => {
                    let end = (i..s.t.len()).find(|&k| s.is(k, "BEGIN")).unwrap_or(s.t.len());
                    (i + 1..end).find(|&k| s.depth(k) == 0 && s.is(k, "ON")).and_then(|k| s.on_table(k + 1))
                }
                _ => None,
            };
            Touch::Creates { kind, name, on }
        }
        Some("INSERT") if s.is(1, "INTO") => folded(2).map_or(Touch::Nothing, Touch::Fills),
        Some("DELETE") if s.is(1, "FROM") && s.name_is(2, "sqlite_sequence") => Touch::ClearsCounters,
        Some("PRAGMA") if matches!(pragma(&s), Verdict::Pass) => {
            let name = s.name(1).map(|n| n.to_ascii_lowercase()).unwrap_or_default();
            let negative = s.text(3) == Some("-") || s.text(2) == Some("=-");
            let digits = s.t.len().checked_sub(1).and_then(|last| s.text(last)).unwrap_or("0");
            Touch::Sets { name, value: format!("{}{digits}", if negative { "-" } else { "" }) }
        }
        _ => Touch::Nothing,
    }
}

fn refuse(why: &str) -> Verdict {
    Verdict::Refuse { why: why.to_owned() }
}

fn not_listed(s: &Toks<'_>) -> Verdict {
    let words: Vec<String> = (0..2).map_while(|i| s.word(i)).collect();
    Verdict::Refuse { why: format!("{} is not something a SQLite dump may contain", words.join(" ")) }
}

fn create(s: &Toks<'_>) -> Verdict {
    let mut i = 1;
    if s.is(i, "UNIQUE") {
        i += 1;
    }
    let virtual_table = s.is(i, "VIRTUAL") && s.is(i + 1, "TABLE");
    let kind_ok = virtual_table || (s.is(i, "INDEX")) || (!s.is(1, "UNIQUE") && (s.is(i, "TABLE") || s.is(i, "VIEW") || s.is(i, "TRIGGER")));
    if !kind_ok {
        return not_listed(s);
    }
    i += if virtual_table { 2 } else { 1 };
    if s.is(i, "IF") && s.is(i + 1, "NOT") && s.is(i + 2, "EXISTS") {
        i += 3;
    }
    // A qualified name would reach another schema: `temp`, or an attached database.
    if s.text(i + 1) == Some(".") {
        return refuse("a CREATE in another schema");
    }
    if s.name(i).is_none_or(|n| n.to_ascii_lowercase().starts_with("sqlite_")) {
        return refuse("a CREATE of one of SQLite's own names");
    }
    // An index or a trigger on a table of another schema than `main`.
    if (1..i).any(|k| s.is(k, "INDEX") || s.is(k, "TRIGGER")) {
        let end = (i..s.t.len()).find(|&k| s.is(k, "BEGIN")).unwrap_or(s.t.len());
        let on = (i + 1..end).find(|&k| s.depth(k) == 0 && s.is(k, "ON"));
        if on.is_some_and(|k| s.text(k + 2) == Some(".") && !s.name(k + 1).is_some_and(|n| n.eq_ignore_ascii_case("main"))) {
            return refuse("an index or a trigger on a table of another schema than main");
        }
    }
    // `CREATE TABLE … AS SELECT` fills the table from a query as it is made; a generated
    // column's `AS` is inside brackets.
    if s.is(1, "TABLE") && (i..s.t.len()).any(|k| s.depth(k) == 0 && s.is(k, "AS")) {
        return refuse("CREATE TABLE … AS, which runs a query as the table is made");
    }
    if virtual_table {
        let module = s.is(i + 1, "USING").then(|| s.name(i + 2)).flatten().map(|m| m.to_ascii_lowercase());
        if !module.is_some_and(|m| MODULES.contains(&m.as_str())) {
            return refuse("a virtual table of a module the import does not create");
        }
    }
    Verdict::Pass
}

/// `INSERT INTO <table> [(<columns>)] VALUES …`.
fn insert(s: &Toks<'_>) -> Verdict {
    if !s.is(1, "INTO") || s.text(3) == Some(".") {
        return not_listed(s);
    }
    let Some(table) = s.name(2).map(|n| n.to_ascii_lowercase()) else { return not_listed(s) };
    if table.starts_with("sqlite_") && !OWN_TABLES.contains(&table.as_str()) {
        return refuse("an INSERT into one of SQLite's own tables");
    }
    let mut i = 3;
    if s.text(i) == Some("(") {
        let Some(close) = s.close_of(i) else { return not_listed(s) };
        i = close + 1;
    }
    if !s.is(i, "VALUES") {
        return refuse("an INSERT other than INSERT … VALUES");
    }
    if literal_rows(s, i + 1) { Verdict::Pass } else { refuse("an INSERT whose values are not all literals") }
}

/// How deep the shell nests `replace(…)` in one value: once for `\n`, once for `\r`.
const REPLACES: u8 = 2;

/// The rows after `VALUES` hold literals only, in the forms the tools write: numbers (signed),
/// strings, blobs (`X'…'`), `NULL`; dbee's `CAST(<string or blob> AS TEXT)` for text that is not
/// UTF-8; the shell's `unistr('…')` for control characters, and its
/// `replace(<value>, '\n', char(10))` and `replace(<value>, '\r', char(13))` for line breaks,
/// nested at most [`REPLACES`] deep. Each `replace` only shortens its value, so no row grows
/// past the statement's own size. Anything else is refused.
fn literal_rows(s: &Toks<'_>, from: usize) -> bool {
    let mut i = from;
    loop {
        if s.text(i) != Some("(") {
            return false;
        }
        i += 1;
        loop {
            let Some(next) = value(s, i, REPLACES) else { return false };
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

/// The index after one value at `i`, in [`literal_rows`]'s forms; `None` when it is not one.
fn value(s: &Toks<'_>, i: usize, replaces: u8) -> Option<usize> {
    if matches!(s.text(i), Some("-" | "+")) && s.kind(i + 1) == Some(TokenKind::Number) {
        return Some(i + 2);
    }
    if matches!(s.kind(i), Some(TokenKind::String | TokenKind::Number)) || s.is(i, "NULL") {
        return Some(i + 1);
    }
    let string = |k: usize| s.kind(k) == Some(TokenKind::String);
    let call = |k: usize, f: &str| s.is(k, f) && s.text(k + 1) == Some("(");
    if call(i, "CAST") && string(i + 2) && s.is(i + 3, "AS") && (s.is(i + 4, "TEXT") || s.is(i + 4, "BLOB")) && s.text(i + 5) == Some(")") {
        return Some(i + 6);
    }
    if call(i, "UNISTR") && string(i + 2) && s.text(i + 3) == Some(")") {
        return Some(i + 4);
    }
    if call(i, "REPLACE") && replaces > 0 {
        let k = value(s, i + 2, replaces - 1)?;
        let shape = matches!((s.text(k + 1), s.text(k + 5)), (Some("'\\n'"), Some("10")) | (Some("'\\r'"), Some("13")));
        let framed =
            s.text(k) == Some(",") && s.text(k + 2) == Some(",") && call(k + 3, "CHAR") && s.text(k + 6) == Some(")") && s.text(k + 7) == Some(")");
        return (shape && framed).then_some(k + 8);
    }
    None
}

/// `PRAGMA foreign_keys=OFF` (framing), `PRAGMA user_version = n`, `PRAGMA application_id = n`.
fn pragma(s: &Toks<'_>) -> Verdict {
    let Some(name) = s.name(1).map(|n| n.to_ascii_lowercase()) else { return not_listed(s) };
    let n = s.t.len();
    // `=-1` is one operator token.
    let number_at = if s.text(3) == Some("-") { 4 } else { 3 };
    let equals = s.text(2) == Some("=") || (s.text(2) == Some("=-") && number_at == 3);
    let integer = equals && n == number_at + 1 && s.kind(number_at) == Some(TokenKind::Number);
    match name.as_str() {
        "foreign_keys" if s.text(2) == Some("=") && n == 4 && s.is(3, "OFF") => Verdict::Drop { why: FRAMING },
        "user_version" | "application_id" if integer && s.text(number_at).is_some_and(|t| t.bytes().all(|b| b.is_ascii_digit())) => {
            // SQLite stores a signed 32-bit integer, and 0 for a value outside it.
            let negative = number_at == 4 || s.text(2) == Some("=-");
            let value = s.text(number_at).and_then(|t| t.parse::<i64>().ok()).map(|v| if negative { -v } else { v });
            if value.is_some_and(|v| i32::try_from(v).is_ok()) {
                Verdict::Pass
            } else {
                Verdict::Refuse { why: format!("PRAGMA {name} is set to a number SQLite cannot store (it takes -2147483648 to 2147483647)") }
            }
        }
        _ => Verdict::Refuse { why: format!("PRAGMA {name} is not something a SQLite dump may contain") },
    }
}

/// A statement's significant tokens.
struct Toks<'a> {
    src: &'a str,
    t: Vec<Token>,
    depths: Vec<u32>,
    /// The statement has more tokens than [`STATEMENT_TOKENS`]: none is kept.
    over: bool,
}

impl<'a> Toks<'a> {
    fn new(src: &'a str) -> Toks<'a> {
        Toks::at_most(src, STATEMENT_TOKENS)
    }

    /// The statement's significant tokens when it has at most `max` tokens; none, and `over`, when
    /// it has more.
    fn at_most(src: &'a str, max: usize) -> Toks<'a> {
        let got = tokens_at_most(Dialect::Sqlite, src, max, significant);
        let over = got.is_none();
        let t = got.unwrap_or_default();
        let mut depth = 0u32;
        let mut depths = Vec::with_capacity(t.len());
        for tok in &t {
            let text = src.get(tok.range.clone()).unwrap_or("");
            if text == ")" {
                depth = depth.saturating_sub(1);
            }
            if text == "(" {
                depth = depth.saturating_add(1);
            }
            depths.push(depth);
        }
        Toks { src, t, depths, over }
    }

    fn text(&self, i: usize) -> Option<&'a str> {
        self.t.get(i).and_then(|t| self.src.get(t.range.clone()))
    }

    fn kind(&self, i: usize) -> Option<TokenKind> {
        self.t.get(i).map(|t| t.kind)
    }

    /// The parenthesis depth at token `i`, an opening one counted.
    fn depth(&self, i: usize) -> u32 {
        self.depths.get(i).copied().unwrap_or(0)
    }

    /// The token's word, upper case, when it is an unquoted word.
    fn word(&self, i: usize) -> Option<String> {
        matches!(self.kind(i)?, TokenKind::Keyword | TokenKind::Ident).then(|| self.text(i).map(str::to_ascii_uppercase)).flatten()
    }

    fn is(&self, i: usize, w: &str) -> bool {
        self.word(i).is_some_and(|x| x == w)
    }

    /// A name, quoted or not, as SQLite reads it.
    fn name(&self, i: usize) -> Option<String> {
        let text = self.text(i)?;
        match self.kind(i)? {
            TokenKind::Keyword | TokenKind::Ident => Some(text.to_owned()),
            TokenKind::QuotedIdent | TokenKind::String => unquoted(text, '\\'),
            _ => None,
        }
    }

    /// The table named at `i`, `main.` before it read as SQLite reads it, folded; another schema
    /// is kept in the name (`temp.t`), so that it never equals a table of `main`.
    fn on_table(&self, i: usize) -> Option<String> {
        let first = self.name(i)?.to_ascii_lowercase();
        if self.text(i + 1) != Some(".") {
            return Some(first);
        }
        let table = self.name(i + 2)?.to_ascii_lowercase();
        Some(if first == "main" { table } else { format!("{first}.{table}") })
    }

    fn name_is(&self, i: usize, name: &str) -> bool {
        self.name(i).is_some_and(|n| n.eq_ignore_ascii_case(name)) && self.text(i + 1) != Some(".")
    }

    /// The index of the `)` closing the `(` at `i`.
    fn close_of(&self, i: usize) -> Option<usize> {
        let open = self.depth(i);
        (i + 1..self.t.len()).find(|&k| self.text(k) == Some(")") && self.depth(k) == open.saturating_sub(1))
    }
}

#[cfg(test)]
mod tests;
