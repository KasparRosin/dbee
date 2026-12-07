//! The PostgreSQL allowlist: what `pg_dump` and `pg_restore -f -` write, and nothing else.
//!
//! Each statement is read as the server will read it, with the crate's lexer, and matched
//! against the forms named below; a statement that matches none is refused. Matching is on the
//! statement's significant tokens (comments and space skipped), so a word inside a string, a
//! dollar quote or a comment never decides anything.
//!
//! | Statement | Verdict |
//! |---|---|
//! | `SET <name> = <literal>` for the settings in [`SETTINGS`] | pass; dropped when the target does not know the name |
//! | `SET standard_conforming_strings` | `on` only; `off` is refused |
//! | `SET default_with_oids` | `false` only |
//! | `SET client_encoding` | `UTF8` dropped (the connection is UTF-8), any other refused |
//! | `SET SESSION AUTHORIZATION`, `RESET SESSION AUTHORIZATION` | pass with Keep owners, drop without |
//! | `SELECT pg_catalog.<f>(<literals>)`, `f` in [`FUNCTIONS`] | pass, literal arguments only |
//! | `CREATE`, `DROP`, `COMMENT ON`, `SECURITY LABEL … ON` an object of [`KINDS`] | pass; `CREATE SCHEMA` may become `IF NOT EXISTS` |
//! | `ALTER TABLE`/`VIEW`/`MATERIALIZED VIEW` with one of the actions `pg_dump` writes | pass |
//! | `ALTER SEQUENCE … OWNED BY`, `ALTER INDEX … ATTACH PARTITION`, `ALTER DOMAIN … ADD CONSTRAINT` | pass |
//! | any of these naming an object of the server's own, as its subject or as an object it ties that to | refuse |
//! | `ALTER … OWNER TO`, `ALTER DEFAULT PRIVILEGES`, `GRANT`/`REVOKE … ON` an object | pass with Keep owners, drop without |
//! | `COPY <table> [(<columns>)] FROM stdin` | pass: its data goes through `copy_in` |
//! | `INSERT INTO <table> [(<columns>)] [OVERRIDING SYSTEM VALUE] VALUES …` of literals (`--inserts`) | pass |
//! | `REFRESH MATERIALIZED VIEW` | pass |
//! | bare `BEGIN`, `COMMIT` | drop: the import's own transaction holds the whole file |
//! | `\restrict`, `\unrestrict` lines | drop: psql's, meaningless without it |
//! | everything else | refuse |

use crate::Dialect;
use crate::lexer::{STATEMENT_TOKENS, Token, TokenKind, significant, tokens_at_most};
use crate::refusal::unquoted;
use crate::splitter::{Line, Statement};

use super::Verdict;

/// The settings a dump may set, each to one literal.
pub const SETTINGS: &[&str] = &[
    "statement_timeout",
    "lock_timeout",
    "idle_in_transaction_session_timeout",
    "transaction_timeout",
    "check_function_bodies",
    "xmloption",
    "client_min_messages",
    "row_security",
    "default_tablespace",
    "default_table_access_method",
    "default_with_oids",
    "standard_conforming_strings",
];

/// The `pg_catalog` functions a dump may call, with literal arguments only.
pub const FUNCTIONS: &[&str] = &["set_config", "setval", "lo_create", "lo_open", "lowrite", "lo_close", "lo_from_bytea", "lo_unlink"];

/// The object kinds a dump may create, drop, comment on or label, longest first.
pub const KINDS: &[&[&str]] = &[
    &["TEXT", "SEARCH", "PARSER"],
    &["TEXT", "SEARCH", "DICTIONARY"],
    &["TEXT", "SEARCH", "TEMPLATE"],
    &["TEXT", "SEARCH", "CONFIGURATION"],
    &["MATERIALIZED", "VIEW"],
    &["OPERATOR", "CLASS"],
    &["OPERATOR", "FAMILY"],
    &["ACCESS", "METHOD"],
    &["LARGE", "OBJECT"],
    &["SCHEMA"],
    &["EXTENSION"],
    &["TYPE"],
    &["DOMAIN"],
    &["FUNCTION"],
    &["PROCEDURE"],
    &["AGGREGATE"],
    &["OPERATOR"],
    &["CAST"],
    &["COLLATION"],
    &["CONVERSION"],
    &["SEQUENCE"],
    &["TABLE"],
    &["VIEW"],
    &["INDEX"],
    &["TRIGGER"],
    &["RULE"],
    &["POLICY"],
    &["STATISTICS"],
    &["LANGUAGE"],
    &["TRANSFORM"],
];

/// [`Verdict::Drop`]'s reason for a setting the target server does not know; the executor names
/// the setting ([`setting_of`]) in its warnings.
pub const SETTING_UNKNOWN: &str = "a setting the target server does not know";
const FRAMING: &str = "the import's own transaction holds the whole file";
const OWNERS_OFF: &str = "Keep owners is off";
const ENCODING: &str = "the connection is UTF-8";
const RESTRICT: &str = "a psql command that means nothing without psql";

/// What the target is, for the verdicts that depend on it.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    /// Ownership and grants are kept: `OWNER TO`, `GRANT`, `SET SESSION AUTHORIZATION` run.
    pub keep_owners: bool,
    /// The file drops what it makes (`--clean`, [`Facts::has_drops`]).
    pub file_has_drops: bool,
    /// The schemas the target database has.
    pub schemas: &'a [String],
    /// The setting names the target server knows (`pg_settings`); `None` when not read.
    pub settings: Option<&'a [String]>,
    /// A file of rows replacing the rows of tables of one schema; `None` for a dump.
    pub rows: Option<Rows<'a>>,
}

/// What a file of rows may fill: the tables of one schema the import checked before it began.
/// Its statements are rows only (`INSERT … VALUES`, `COPY … FROM stdin`, the settings and
/// sequence values a dump sets); a table may be named alone, as dbee's own rows files name it,
/// and is then one of `tables`; named with a schema, that schema is `schema`. A value may be
/// `CAST(<literal> AS <type name>)`, as dbee's writer writes it.
#[derive(Clone, Copy, Debug)]
pub struct Rows<'a> {
    pub schema: &'a str,
    /// The tables' names as the server folds them.
    pub tables: &'a [String],
    /// The sequences of `schema` whose values the file may set, as the server folds their names.
    pub sequences: &'a [String],
}

/// Why a file of rows drops its `SET row_security = off`: the replace runs with it off already.
pub const ROW_SECURITY_OFF: &str = "the replace runs with row security off";

/// Why a file of rows drops a setting that bounds how long a statement or a lock may take: in a
/// replace, a timeout of the file's would end the import halfway on another session's lock,
/// where the user can see it wait and cancel it.
pub const TIMEOUT_DROPPED: &str = "a replace waits for other sessions' locks and is cancelled by the user, not by the file's timeout";

/// What a client command line gets.
pub fn line(l: &Line) -> Verdict {
    let text = String::from_utf8_lossy(&l.text);
    let word = text.split_whitespace().next().unwrap_or("");
    match word {
        "\\restrict" | "\\unrestrict" => Verdict::Drop { why: RESTRICT },
        "\\connect" | "\\c" => {
            Verdict::Refuse { why: "the file was made with --create or by pg_dumpall: it switches databases; export the database on its own".into() }
        }
        _ => Verdict::Refuse { why: format!("a psql command ({word}) is not run at import") },
    }
}

/// What a statement gets.
pub fn statement(st: &Statement, t: &Target<'_>) -> Verdict {
    checked_statement(st, t).0
}

/// What [`checked_statement`] answers: the verdict, the names it holds and its subjects.
type Checked = (Verdict, Vec<(String, String)>, Vec<Made>);

/// [`statement`]'s verdict, with every object name the statement holds as its subject or as an
/// object it ties that to, each as `(schema, name)` folded as the server folds names (a column's
/// as its table's), and the objects it acts on with their class ([`Made`]).
fn checked_statement(st: &Statement, t: &Target<'_>) -> Checked {
    let Ok(text) = std::str::from_utf8(&st.text) else {
        return (refuse("the statement is not UTF-8"), Vec::new(), Vec::new());
    };
    let s = Toks::new(text);
    if s.over {
        return (too_many_tokens(), Vec::new(), Vec::new());
    }
    let verdict = verdict_of(st, &s, t);
    (verdict, s.seen.into_inner(), s.subjects.into_inner())
}

/// An object a whole dump makes, as a replace of the open database matches the file's statements
/// against it: its class (`relation` for a table, view, materialized view, sequence, index or
/// foreign table, which share one namespace; `type` for a type or domain; `routine` for a
/// function, procedure or aggregate; `schema`; otherwise its kind's words in lower case, such as
/// `collation` or `extension`), its schema (empty for a schema and for what lives in none), its
/// name as the server folds it (a cast's as `(source as target)`), and a routine's argument types.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Made {
    pub class: String,
    pub schema: String,
    pub name: String,
    /// A routine's argument types, as [`routine_args`] reads them; `None` for every other class.
    pub args: Option<String>,
    /// For an index (of `CREATE INDEX` or of a key `ALTER TABLE … ADD CONSTRAINT` makes): the
    /// name of the relation it is on, which is in the index's schema; `None` for everything else.
    pub on: Option<String>,
}

impl Made {
    /// Whether this object lives in a schema (it is not a schema, an extension, a cast …).
    pub fn in_schema(&self) -> bool {
        !self.schema.is_empty()
    }
}

/// Why a replace of the open database refuses or rewrites a statement of a whole dump, else
/// [`statement`]'s verdict. `made` is what the file makes ([`makes`]): a statement naming
/// anything else (as its subject or as an object it ties that to) is refused, and so is a sequence
/// value set outside it and a large object. The subject of a statement must be of the class the
/// file makes under that name, and a routine of the same argument types, so that a drop never
/// reaches an object of another kind or an overload the file does not make. An object that lives
/// in no schema (an extension, a cast, a language …) is touched only when the file makes it, a
/// schema only when the file makes it or makes objects in it. `CASCADE` is refused (a foreign
/// key's `ON DELETE CASCADE` aside): it would take along objects the file does not make. A
/// schema is never dropped, since it may hold objects the file does not make: its `DROP SCHEMA`
/// is left out, and its `CREATE SCHEMA` made `IF NOT EXISTS` when the schema is there. Nor is an
/// extension the file makes: its `DROP EXTENSION` is left out, so that the database's keeps its
/// version and members (pg_dump makes it `IF NOT EXISTS`).
pub fn replace_statement(st: &Statement, t: &Target<'_>, made: &[Made]) -> Verdict {
    let Ok(text) = std::str::from_utf8(&st.text) else {
        return refuse("the statement is not UTF-8");
    };
    let s = Toks::new(text);
    if s.over {
        return too_many_tokens();
    }
    if s.words_are(0, &["DROP", "SCHEMA"]) {
        return Verdict::Drop { why: SCHEMA_KEPT };
    }
    if large_object(st) {
        return refuse("a large object, which a replace of the database does not change");
    }
    let outside = |schema: &str, name: &str| !made.iter().any(|m| m.in_schema() && m.schema == schema && m.name == name);
    if s.is(0, "SELECT") && s.is(3, "setval") {
        let Some(q) = s.value(5).as_deref().and_then(sequence_name) else {
            return refuse("a sequence named other than in two parts, as a dump names one");
        };
        if outside(&q.0, &q.1) {
            return Verdict::Refuse {
                why: format!("the sequence {}.{}, which the file does not make: a replace changes only what the file makes", q.0, q.1),
            };
        }
    }
    if (1..s.t.len()).any(|k| s.is(k, "CASCADE") && !(s.is(k - 1, "DELETE") || s.is(k - 1, "UPDATE"))) {
        return refuse("CASCADE, which would take along objects the file does not make: a replace changes only what the file makes");
    }
    // An existing schema is kept, so its CREATE becomes IF NOT EXISTS.
    let kept = Target { file_has_drops: false, ..*t };
    let (verdict, seen, subjects) = checked_statement(st, &kept);
    if !matches!(verdict, Verdict::Pass | Verdict::Rewrite { .. }) {
        return verdict;
    }
    if let Some((schema, name)) = seen.into_iter().find(|n| outside(&n.0, &n.1)) {
        return Verdict::Refuse { why: format!("{schema}.{name}, which the file does not make: a replace changes only what the file makes") };
    }
    if rights_on_a_kept_schema(&s, t.schemas, made) {
        return Verdict::Drop { why: SCHEMA_RIGHTS_KEPT };
    }
    for subject in subjects {
        if let Some(why) = not_made(&subject, made) {
            return Verdict::Refuse { why };
        }
    }
    if s.words_are(0, &["DROP", "EXTENSION"]) {
        return Verdict::Drop { why: EXTENSION_KEPT };
    }
    // What the file drops may be gone from the database already: the file makes it again.
    if verdict == Verdict::Pass
        && s.is(0, "DROP")
        && let Some(after) = object_kind(&s, 1)
        && !s.words_are(after, &["IF", "EXISTS"])
        && let Some(tok) = s.t.get(after)
    {
        let mut text = s.src.get(..tok.range.start).unwrap_or("").as_bytes().to_vec();
        text.extend_from_slice(b"IF EXISTS ");
        text.extend_from_slice(s.src.get(tok.range.start..).unwrap_or("").as_bytes());
        return Verdict::Rewrite { text, why: DROP_IF_EXISTS };
    }
    verdict
}

/// Why the subject of a statement is not an object the file makes, in words; `None` when it is.
fn not_made(subject: &Made, made: &[Made]) -> Option<String> {
    let shown = if subject.in_schema() { format!("{}.{}", subject.schema, subject.name) } else { subject.name.clone() };
    let ok = match subject.class.as_str() {
        "schema" => made.iter().any(|m| (m.class == "schema" && m.name == subject.name) || m.schema == subject.name),
        "routine" => {
            subject.args.is_some()
                && made.iter().any(|m| m.class == "routine" && m.schema == subject.schema && m.name == subject.name && m.args == subject.args)
        }
        _ => made.iter().any(|m| m.class == subject.class && m.schema == subject.schema && m.name == subject.name),
    };
    if ok {
        return None;
    }
    Some(match subject.class.as_str() {
        "schema" => format!("the schema {shown}, in which the file makes nothing: a replace changes only what the file makes"),
        "routine" => format!(
            "the routine {shown}({}), which the file does not make with these argument types: a replace changes only what the file makes",
            subject.args.as_deref().unwrap_or("")
        ),
        class => format!("the {class} {shown}, which the file does not make: a replace changes only what the file makes"),
    })
}

/// The class of objects the kind written at `kind` names (see [`Made`]); `kind` 0 for `COPY` and
/// `INSERT`, whose object is a table.
fn class_of(s: &Toks<'_>, kind: usize) -> String {
    if kind == 0 {
        return "relation".into();
    }
    let words: Vec<String> = match KINDS.iter().find(|k| s.words_are(kind, k)) {
        Some(k) => k.iter().map(|w| w.to_ascii_lowercase()).collect(),
        None => return String::new(),
    };
    match words.join(" ").as_str() {
        "table" | "view" | "materialized view" | "sequence" | "index" | "foreign table" => "relation".into(),
        "type" | "domain" => "type".into(),
        "function" | "procedure" | "aggregate" | "routine" => "routine".into(),
        other => other.to_owned(),
    }
}

/// A routine's argument types from the list after its name at `name` (`f(x integer, OUT y text
/// DEFAULT 1)`): each argument without its name, its `DEFAULT` and its mode, an `OUT` argument
/// left out of a function's (it does not tell overloads apart; a procedure's does), in lower case,
/// `, `-separated. `None` when no list follows the name.
fn routine_args(s: &Toks<'_>, kind: usize, name: usize) -> Option<String> {
    let open = s.skip_name(name)?;
    if s.text(open) != Some("(") {
        return None;
    }
    let close = s.close_of(open)?;
    let inner = s.depth(open) + 1;
    let procedure = s.is(kind, "PROCEDURE");
    let mut args = Vec::new();
    let mut start = open + 1;
    for k in open + 1..=close {
        if !(k == close || (s.depth(k) == inner && s.text(k) == Some(","))) {
            continue;
        }
        let mut toks: Vec<usize> = (start..k).collect();
        start = k + 1;
        if let Some(cut) = toks.iter().position(|&j| s.depth(j) == inner && (s.is(j, "DEFAULT") || s.text(j) == Some("="))) {
            toks.truncate(cut);
        }
        let mut out = false;
        if let Some(&first) = toks.first()
            && matches!(s.word(first).as_deref(), Some("IN" | "OUT" | "INOUT" | "VARIADIC"))
            && toks.len() > 1
        {
            out = s.is(first, "OUT");
            toks.remove(0);
        }
        if toks.len() > 1
            && let (Some(&first), Some(&second)) = (toks.first(), toks.get(1))
            && matches!(s.kind(first), Some(TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword))
            && !matches!(s.text(second), Some("." | "(" | "["))
            && !matches!(s.word(first).as_deref(), Some("DOUBLE" | "CHARACTER" | "CHAR" | "BIT" | "TIMESTAMP" | "TIME" | "INTERVAL" | "NATIONAL"))
        {
            toks.remove(0);
        }
        if toks.is_empty() || (out && !procedure) {
            continue;
        }
        // Written as the catalog writes an argument's type: words apart, `.` against what is
        // next to it, without a type modifier (the server ignores it: `numeric(10, 2)` is
        // `numeric`) and with one `[]` for an array of any dimensions (`integer[]`).
        let mut arg = String::new();
        let (mut parens, mut brackets, mut joined) = (0u32, 0u32, true);
        for &j in &toks {
            let text = s.text(j).unwrap_or("");
            match text {
                "(" => parens += 1,
                ")" => parens = parens.saturating_sub(1),
                "[" => {
                    if brackets == 0 && parens == 0 && !arg.ends_with("[]") {
                        arg.push_str("[]");
                    }
                    brackets += 1;
                }
                "]" => brackets = brackets.saturating_sub(1),
                _ if parens > 0 || brackets > 0 => {}
                "." => {
                    arg.push('.');
                    joined = true;
                }
                _ => {
                    if !joined {
                        arg.push(' ');
                    }
                    match s.kind(j) {
                        Some(TokenKind::QuotedIdent) => arg.push_str(text),
                        _ => arg.push_str(&text.to_ascii_lowercase()),
                    }
                    joined = false;
                }
            }
        }
        args.push(arg);
    }
    Some(args.join(", "))
}

/// The key a replace matches an object that lives in no schema by: a cast's `(source as target)`
/// in lower case, a transform's `for <type> language <language>`, else its name.
fn schemaless_key(s: &Toks<'_>, kind: usize, name: usize) -> Option<String> {
    let words =
        |from: usize, to: usize| -> String { (from..to).filter_map(|j| s.text(j)).map(str::to_ascii_lowercase).collect::<Vec<_>>().join(" ") };
    if s.is(kind, "CAST") {
        let open = (name..s.t.len()).find(|&k| s.text(k) == Some("("))?;
        let close = s.close_of(open)?;
        return Some(words(open, close + 1));
    }
    if s.is(kind, "TRANSFORM") {
        let language = (name..s.t.len()).find(|&k| s.is(k, "LANGUAGE"))?;
        return Some(words(name, language + 2));
    }
    s.name(name)
}

/// What a statement of a whole dump makes, as a replace of the open database lists it ([`Made`]):
/// the object of a `CREATE` (an index in its table's schema; nothing for a trigger, rule or
/// policy, which go with their table), a schema it creates, and the sequence of an identity
/// column (`ALTER TABLE … ADD GENERATED … AS IDENTITY (SEQUENCE NAME …)`).
pub fn makes(st: &Statement) -> Option<Made> {
    let text = std::str::from_utf8(&st.text).ok()?;
    let s = Toks::new(text);
    if s.is(0, "ALTER") && s.is(1, "TABLE") {
        if let Some(at) = (2..s.t.len()).find(|&k| s.words_are(k, &["SEQUENCE", "NAME"]) && (2..k).any(|j| s.words_are(j, &["AS", "IDENTITY"]))) {
            let schema = s.name(at + 2).filter(|_| s.text(at + 3) == Some("."))?;
            return Some(Made { class: "relation".into(), schema, name: s.name(at + 4)?, args: None, on: None });
        }
        return key_index(&s);
    }
    if !s.is(0, "CREATE") {
        return None;
    }
    let mut i = 1;
    loop {
        match s.word(i).as_deref() {
            Some("OR") if s.is(i + 1, "REPLACE") => i += 2,
            Some("UNIQUE" | "UNLOGGED" | "DEFAULT" | "TRUSTED" | "PROCEDURAL" | "CONSTRAINT") => i += 1,
            _ => break,
        }
    }
    let after = object_kind(&s, i)?;
    let mut name = after;
    if s.words_are(name, &["IF", "NOT", "EXISTS"]) {
        name += 3;
    }
    if ["TRIGGER", "RULE", "POLICY"].iter().any(|w| s.is(i, w)) {
        return None;
    }
    if s.is(i, "SCHEMA") {
        return Some(Made { class: "schema".into(), schema: String::new(), name: s.name(name)?, args: None, on: None });
    }
    if SCHEMALESS.iter().any(|k| s.words_are(i, k)) {
        return Some(Made { class: class_of(&s, i), schema: String::new(), name: schemaless_key(&s, i, name)?, args: None, on: None });
    }
    let (schema, object) = made(st)?;
    let class = class_of(&s, i);
    let args = if class == "routine" { routine_args(&s, i, name) } else { None };
    let on = if s.is(i, "INDEX") { index_on(&s, name) } else { None };
    Some(Made { class, schema, name: object, args, on })
}

/// The relation a `CREATE INDEX` whose name is at `name` is on (`ON [ONLY] <schema>.<relation>`),
/// without its schema.
fn index_on(s: &Toks<'_>, name: usize) -> Option<String> {
    let on = (name..s.t.len()).find(|&k| s.depth(k) == 0 && s.is(k, "ON"))?;
    let table = if s.is(on + 1, "ONLY") { on + 2 } else { on + 1 };
    s.name(table + 2).filter(|_| s.text(table + 1) == Some("."))
}

/// The kinds of object whose exact drop [`drop_of`] writes.
const DROPPABLE: &[&[&str]] = &[
    &["TABLE"],
    &["FOREIGN", "TABLE"],
    &["VIEW"],
    &["MATERIALIZED", "VIEW"],
    &["SEQUENCE"],
    &["INDEX"],
    &["TYPE"],
    &["DOMAIN"],
    &["COLLATION"],
    &["CONVERSION"],
    &["STATISTICS"],
    &["TEXT", "SEARCH", "CONFIGURATION"],
    &["TEXT", "SEARCH", "DICTIONARY"],
    &["TEXT", "SEARCH", "PARSER"],
    &["TEXT", "SEARCH", "TEMPLATE"],
    &["FUNCTION"],
    &["PROCEDURE"],
    &["AGGREGATE"],
    &["SCHEMA"],
    &["EXTENSION"],
];

/// `name` quoted as an identifier.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The statement that drops what statement `st` of a whole dump made without `--clean` makes, as
/// `pg_dump --clean --if-exists` writes it: `DROP <kind> IF EXISTS` of a `CREATE`'s object (a
/// routine with its argument types, a trigger, rule or policy on its table), `ALTER TABLE IF
/// EXISTS … DROP CONSTRAINT IF EXISTS` of a constraint `ALTER TABLE … ADD CONSTRAINT` adds, and
/// `… ALTER COLUMN … DROP DEFAULT` of a default `ALTER TABLE … ALTER COLUMN … SET DEFAULT` sets.
/// `Ok(None)` for a statement that makes nothing of its own to drop (rows, comments, grants, an
/// owner, a sequence's owning column, an identity, an attached partition …). `Err` with the
/// kind's words, in lower case, for a `CREATE` of an object whose exact drop this does not write
/// (an operator, a cast, a language, an event trigger …) and for one it cannot read.
pub fn drop_of(st: &Statement) -> Result<Option<String>, String> {
    let text = std::str::from_utf8(&st.text).map_err(|_| "statement that is not UTF-8".to_owned())?;
    let s = Toks::new(text);
    if s.words_are(0, &["ALTER", "TABLE"]) {
        return Ok(alter_table_undone(&s));
    }
    if !s.is(0, "CREATE") {
        return Ok(None);
    }
    let mut i = 1;
    loop {
        match s.word(i).as_deref() {
            Some("OR") if s.is(i + 1, "REPLACE") => i += 2,
            Some("UNIQUE" | "UNLOGGED" | "DEFAULT" | "TRUSTED" | "PROCEDURAL" | "CONSTRAINT") => i += 1,
            _ => break,
        }
    }
    let words = |from: usize, to: usize| (from..to).filter_map(|k| s.word(k)).collect::<Vec<_>>().join(" ");
    if let Some(on) = match s.word(i).as_deref() {
        Some("TRIGGER") => Some("TRIGGER"),
        Some("RULE") => Some("RULE"),
        Some("POLICY") => Some("POLICY"),
        _ => None,
    } {
        let p = on_table(st).ok_or_else(|| on.to_ascii_lowercase())?;
        return Ok(Some(format!("DROP {on} IF EXISTS {} ON {}.{};", quoted(&p.name), quoted(&p.schema), quoted(&p.table))));
    }
    let Some(kind) = DROPPABLE.iter().find(|k| s.words_are(i, k)) else {
        let others: [&[&str]; 3] = [&["EVENT", "TRIGGER"], &["FOREIGN", "DATA", "WRAPPER"], &["USER", "MAPPING"]];
        let after = object_kind(&s, i).or_else(|| others.iter().find(|k| s.words_are(i, k)).map(|k| i + k.len())).unwrap_or(i + 1);
        return Err(words(i, after).to_ascii_lowercase());
    };
    let kind_words = kind.join(" ");
    let cannot = || kind_words.to_ascii_lowercase();
    // An ordered-set aggregate's `ORDER BY` arguments are not written back here.
    if kind_words == "AGGREGATE" && (i..s.t.len()).any(|k| s.depth(k) > 0 && s.words_are(k, &["ORDER", "BY"])) {
        return Err("ordered-set aggregate".to_owned());
    }
    let m = makes(st).ok_or_else(cannot)?;
    let name = if m.in_schema() { format!("{}.{}", quoted(&m.schema), quoted(&m.name)) } else { quoted(&m.name) };
    if m.class == "routine" {
        let args = m.args.as_deref().ok_or_else(cannot)?;
        // A type read from a table (`%TYPE`, `%ROWTYPE`) is resolved when the drop runs, before
        // the file makes that table: the drop could take an overload the file does not make. A
        // table's row type written by its name is the same type object before and after, by name.
        // Outside double quotes: a quoted name may hold a percent sign.
        let unquoted: String = args.split('"').step_by(2).collect();
        if unquoted.contains('%') {
            let shown = if m.in_schema() { format!("{}.{}", m.schema, m.name) } else { m.name.clone() };
            return Err(format!("{} {shown}, whose argument types are read from a table (%TYPE or %ROWTYPE)", kind_words.to_ascii_lowercase()));
        }
        return Ok(Some(format!("DROP {kind_words} IF EXISTS {name}({args});")));
    }
    Ok(Some(format!("DROP {kind_words} IF EXISTS {name};")))
}

/// What undoes an `ALTER TABLE` of a whole dump made without `--clean`: the `DROP CONSTRAINT` of
/// a constraint it adds, the `DROP DEFAULT` of a column default it sets, keeping its `ONLY`.
fn alter_table_undone(s: &Toks<'_>) -> Option<String> {
    let mut i = 2;
    if s.words_are(i, &["IF", "EXISTS"]) {
        i += 2;
    }
    let only = s.is(i, "ONLY");
    if only {
        i += 1;
    }
    if name_parts(s, i) != 2 {
        return None;
    }
    let table = format!("{}.{}", quoted(&s.name(i)?), quoted(&s.name(i + 2)?));
    let only = if only { "ONLY " } else { "" };
    let at = i + 3;
    if s.words_are(at, &["ADD", "CONSTRAINT"]) {
        let name = s.name(at + 2)?;
        return Some(format!("ALTER TABLE IF EXISTS {only}{table} DROP CONSTRAINT IF EXISTS {};", quoted(&name)));
    }
    if s.words_are(at, &["ALTER", "COLUMN"]) && s.words_are(at + 3, &["SET", "DEFAULT"]) {
        let column = s.name(at + 2)?;
        return Some(format!("ALTER TABLE IF EXISTS {only}{table} ALTER COLUMN {} DROP DEFAULT;", quoted(&column)));
    }
    None
}

/// A part of a table that a statement of a whole dump makes and the table's `CREATE` does not.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TablePart {
    /// `trigger`, `rule`, `policy`, `constraint`, `comment` (the table's), `column comment`,
    /// `row security`, `forced row security` or `replica identity`.
    pub kind: &'static str,
    pub schema: String,
    pub table: String,
    /// A trigger's, rule's or policy's name, a column comment's column; empty for the others.
    pub name: String,
}

/// What statement `st` of a whole dump makes on a table, as [`TablePart`]: `CREATE TRIGGER`,
/// `CREATE RULE`, `CREATE POLICY`, `COMMENT ON TABLE` and `COMMENT ON COLUMN` (not `IS NULL`),
/// `ALTER TABLE … ENABLE` / `FORCE ROW LEVEL SECURITY` and `… REPLICA IDENTITY`; `None` for any
/// other statement and for a name without its schema.
pub fn on_table(st: &Statement) -> Option<TablePart> {
    let text = std::str::from_utf8(&st.text).ok()?;
    let s = Toks::new(text);
    let table_at = |i: usize| -> Option<(String, String)> {
        let schema = s.name(i).filter(|_| s.text(i + 1) == Some("."))?;
        Some((schema, s.name(i + 2)?))
    };
    let part = |kind: &'static str, (schema, table): (String, String), name: String| Some(TablePart { kind, schema, table, name });
    if s.is(0, "CREATE") {
        let mut i = 1;
        if s.words_are(i, &["OR", "REPLACE"]) {
            i += 2;
        }
        if s.is(i, "CONSTRAINT") {
            i += 1;
        }
        let (kind, on) = match s.word(i).as_deref() {
            Some("TRIGGER") => ("trigger", "ON"),
            Some("RULE") => ("rule", "TO"),
            Some("POLICY") => ("policy", "ON"),
            _ => return None,
        };
        let name = s.name(i + 1)?;
        let at = (i + 2..s.t.len()).find(|&k| s.depth(k) == 0 && s.is(k, on))?;
        let at = if s.is(at + 1, "ONLY") { at + 2 } else { at + 1 };
        return part(kind, table_at(at)?, name);
    }
    if s.words_are(0, &["COMMENT", "ON"]) {
        let is = (2..s.t.len()).rev().find(|&k| s.depth(k) == 0 && s.is(k, "IS"))?;
        if s.is(is + 1, "NULL") {
            return None;
        }
        if s.is(2, "TABLE") && is == 6 {
            return part("comment", table_at(3)?, String::new());
        }
        if s.is(2, "COLUMN") && is == 8 && s.text(6) == Some(".") {
            return part("column comment", table_at(3)?, s.name(7)?);
        }
        return None;
    }
    if s.words_are(0, &["ALTER", "TABLE"]) {
        let mut i = 2;
        if s.words_are(i, &["IF", "EXISTS"]) {
            i += 2;
        }
        if s.is(i, "ONLY") {
            i += 1;
        }
        let table = table_at(i)?;
        let what = i + 3;
        let kind = if s.words_are(what, &["ENABLE", "ROW", "LEVEL", "SECURITY"]) {
            "row security"
        } else if s.words_are(what, &["FORCE", "ROW", "LEVEL", "SECURITY"]) {
            "forced row security"
        } else if s.words_are(what, &["REPLICA", "IDENTITY"]) {
            "replica identity"
        } else {
            return None;
        };
        return part(kind, table, String::new());
    }
    None
}

/// The constraints statement `st` of a whole dump makes on a table, each named, as [`TablePart`]s
/// of kind `constraint`: those `CREATE TABLE <schema>.<table> (…)` declares with `CONSTRAINT
/// <name>` in its list, and the one `ALTER TABLE [IF EXISTS] [ONLY] <schema>.<table> ADD
/// CONSTRAINT <name>` adds; none for any other statement and for a table named without its schema.
pub fn constraints_made(st: &Statement) -> Vec<TablePart> {
    let Ok(text) = std::str::from_utf8(&st.text) else { return Vec::new() };
    let s = Toks::new(text);
    let table_at = |i: usize| -> Option<(String, String)> {
        if name_parts(&s, i) != 2 {
            return None;
        }
        Some((s.name(i)?, s.name(i + 2)?))
    };
    let part = |(schema, table): (String, String), name: String| TablePart { kind: "constraint", schema, table, name };
    if s.words_are(0, &["ALTER", "TABLE"]) {
        let mut i = 2;
        if s.words_are(i, &["IF", "EXISTS"]) {
            i += 2;
        }
        if s.is(i, "ONLY") {
            i += 1;
        }
        let made = table_at(i).zip(s.name(i + 5).filter(|_| s.words_are(i + 3, &["ADD", "CONSTRAINT"])));
        return made.map(|(table, name)| vec![part(table, name)]).unwrap_or_default();
    }
    if !s.is(0, "CREATE") {
        return Vec::new();
    }
    let mut i = 1;
    if s.is(i, "UNLOGGED") {
        i += 1;
    }
    if !s.is(i, "TABLE") {
        return Vec::new();
    }
    i += 1;
    if s.words_are(i, &["IF", "NOT", "EXISTS"]) {
        i += 3;
    }
    let Some(table) = table_at(i) else { return Vec::new() };
    let Some(open) = (i + 3..s.t.len()).find(|&k| s.depth(k) == 0 && s.text(k) == Some("(")) else { return Vec::new() };
    let Some(close) = s.close_of(open) else { return Vec::new() };
    let inner = s.depth(open) + 1;
    (open + 1..close)
        .filter(|&k| s.depth(k) == inner && s.is(k, "CONSTRAINT"))
        .filter_map(|k| s.name(k + 1))
        .map(|name| part(table.clone(), name))
        .collect()
}

/// The index a key makes with its table's `ALTER TABLE [IF EXISTS] [ONLY] <schema>.<table> ADD
/// CONSTRAINT <name> PRIMARY KEY | UNIQUE | EXCLUDE …` (as pg_dump writes a key): named as the
/// constraint, in the table's schema. `None` for any other statement.
fn key_index(s: &Toks<'_>) -> Option<Made> {
    let mut i = 2;
    if s.words_are(i, &["IF", "EXISTS"]) {
        i += 2;
    }
    if s.is(i, "ONLY") {
        i += 1;
    }
    if name_parts(s, i) != 2 {
        return None;
    }
    let schema = s.name(i)?;
    let at = i + 3;
    if !s.words_are(at, &["ADD", "CONSTRAINT"]) {
        return None;
    }
    let name = s.name(at + 2)?;
    let indexed = s.words_are(at + 3, &["PRIMARY", "KEY"]) || s.is(at + 3, "UNIQUE") || s.is(at + 3, "EXCLUDE");
    indexed.then_some(Made { class: "relation".into(), schema, name, args: None, on: s.name(i + 2) })
}

/// Why a replace of the open database drops an object only if it exists.
pub const DROP_IF_EXISTS: &str = "an object the file drops may be gone from the database already";

/// Why a replace of the open database leaves out a file's `DROP EXTENSION` of an extension it
/// makes.
pub const EXTENSION_KEPT: &str = "a replace keeps an extension the database has, with its version and members";

/// Why a replace of the open database leaves out a file's `DROP SCHEMA`.
pub const SCHEMA_KEPT: &str = "a replace keeps every schema, which may hold objects the file does not make";

/// Why a replace of the open database leaves out a file's `GRANT` or `REVOKE` on a schema it
/// keeps.
pub const SCHEMA_RIGHTS_KEPT: &str = "a replace keeps every schema the database has with the rights on it";

/// A `GRANT` or `REVOKE` on a schema a replace keeps: one the database has (`schemas`), or one
/// the file does not make, which the file's objects in it need the database to have.
fn rights_on_a_kept_schema(s: &Toks<'_>, schemas: &[String], made: &[Made]) -> bool {
    if !(s.is(0, "GRANT") || s.is(0, "REVOKE")) {
        return false;
    }
    let ends = |k: usize| s.depth(k) == 0 && (s.is(k, "TO") || s.is(k, "FROM"));
    let Some(on) = (0..s.t.len()).find(|&k| ends(k) || (s.depth(k) == 0 && s.is(k, "ON"))) else {
        return false;
    };
    if !(s.is(on, "ON") && s.is(on + 1, "SCHEMA")) {
        return false;
    }
    let kept = |n: &String| schemas.contains(n) || !made.iter().any(|m| m.class == "schema" && m.name == *n);
    (on + 2..s.t.len()).take_while(|&k| !ends(k)).filter_map(|k| s.name(k)).any(|n| kept(&n))
}

/// The object a `CREATE` statement makes in a schema, as `(schema, name)` folded as the server
/// folds names; an index in its table's schema. `None` for any other statement, and for a
/// `CREATE` of what lives in no schema or goes with its table (a schema itself, an extension, a
/// trigger, a rule, a policy).
pub fn made(st: &Statement) -> Option<(String, String)> {
    let text = std::str::from_utf8(&st.text).ok()?;
    let s = Toks::new(text);
    if !s.is(0, "CREATE") {
        return None;
    }
    let mut i = 1;
    loop {
        match s.word(i).as_deref() {
            Some("OR") if s.is(i + 1, "REPLACE") => i += 2,
            Some("UNIQUE" | "UNLOGGED" | "DEFAULT" | "TRUSTED" | "PROCEDURAL" | "CONSTRAINT") => i += 1,
            _ => break,
        }
    }
    let after = object_kind(&s, i)?;
    let mut name = after;
    if s.words_are(name, &["IF", "NOT", "EXISTS"]) {
        name += 3;
    }
    if s.is(i, "INDEX") {
        if s.is(name, "CONCURRENTLY") {
            name += 1;
        }
        let index = s.name(name)?;
        let on = (name..s.t.len()).find(|&k| s.depth(k) == 0 && s.is(k, "ON"))?;
        let table = if s.is(on + 1, "ONLY") { on + 2 } else { on + 1 };
        let schema = s.name(table).filter(|_| s.text(table + 1) == Some("."))?;
        return Some((schema, index));
    }
    if SCHEMALESS.iter().any(|k| s.words_are(i, k)) || ["SCHEMA", "TRIGGER", "RULE", "POLICY"].iter().any(|w| s.is(i, w)) {
        return None;
    }
    let schema = s.name(name).filter(|_| s.text(name + 1) == Some("."))?;
    Some((schema, s.name(name + 2)?))
}

/// [`statement`]'s verdict on the statement `s` reads.
fn verdict_of(st: &Statement, s: &Toks<'_>, t: &Target<'_>) -> Verdict {
    if s.t.is_empty() {
        return Verdict::Drop { why: "an empty statement" };
    }
    // `UESCAPE` after a quoted name or a string changes what it reads (`U&"pg_catalog" UESCAPE
    // '!'`), which the name readers here do not follow; pg_dump never writes one.
    if (1..s.t.len()).any(|k| s.word(k).as_deref() == Some("UESCAPE") && matches!(s.kind(k - 1), Some(TokenKind::QuotedIdent | TokenKind::String))) {
        return refuse("UESCAPE after a quoted name or a string, which a dump never writes");
    }
    if let Some(r) = &t.rows {
        return rows_statement(st, s, t, r);
    }
    match s.word(0).as_deref() {
        Some("SET") => set(s, t),
        Some("RESET") if s.words_are(1, &["SESSION", "AUTHORIZATION"]) && s.t.len() == 3 => owners(t),
        Some("SELECT") => select(s, t),
        Some("CREATE" | "ALTER") if !literal_bound(s) => {
            refuse("a partition bound other than literals, which the server evaluates as the statement runs")
        }
        Some("CREATE") => create(s, t),
        Some("ALTER") => alter(s, t),
        Some("DROP") => match object_kind(s, 1) {
            Some(after) => {
                let name = if s.words_are(after, &["IF", "EXISTS"]) { after + 2 } else { after };
                let name = if s.is(name, "CONCURRENTLY") { name + 1 } else { name };
                each_refused(s, 1, name, false).unwrap_or(Verdict::Pass)
            }
            None => not_listed(s),
        },
        Some("COMMENT") if s.is(1, "ON") => commented(s, 2),
        Some("SECURITY") if s.is(1, "LABEL") => {
            let on = if s.is(2, "FOR") { 4 } else { 2 };
            if s.is(on, "ON") { commented(s, on + 1) } else { not_listed(s) }
        }
        Some("GRANT" | "REVOKE") => grant(s, t),
        Some("COPY") => checked(s, 0, 1, false, copy(st, s)),
        Some("INSERT") => checked(s, 0, 2, false, insert(s, false)),
        Some("REFRESH") if s.words_are(1, &["MATERIALIZED", "VIEW"]) => {
            let name = if s.is(3, "CONCURRENTLY") { 4 } else { 3 };
            checked(s, 1, name, false, Verdict::Pass)
        }
        Some("BEGIN" | "COMMIT") if s.t.len() == 1 => Verdict::Drop { why: FRAMING },
        Some("BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "ABORT" | "START" | "SAVEPOINT" | "RELEASE" | "PREPARE") => {
            refuse("transaction control other than a bare BEGIN or COMMIT")
        }
        _ => not_listed(s),
    }
}

/// A statement of a file of rows: what [`statement`] passes of `INSERT`, `COPY`, `SET`,
/// `SELECT` and bare `BEGIN`/`COMMIT`, each `INSERT` or `COPY` into one of the tables `r` names.
fn rows_statement(st: &Statement, s: &Toks<'_>, t: &Target<'_>, r: &Rows<'_>) -> Verdict {
    match s.word(0).as_deref() {
        Some("INSERT") => rows_target(s, 2, r).unwrap_or_else(|| insert(s, true)),
        Some("COPY") => rows_target(s, 1, r).unwrap_or_else(|| copy(st, s)),
        // How a re-run's rows file reads dates and intervals, as the session that ran it did.
        Some("SET")
            if matches!(s.name(1).as_deref(), Some("datestyle" | "intervalstyle"))
                && s.t.len() == 4
                && (s.is(2, "TO") || s.text(2) == Some("="))
                && s.kind(3) == Some(TokenKind::String) =>
        {
            Verdict::Pass
        }
        // pg_dump writes `off`, which the replace has set already; anything else would hide rows
        // from the replace's DELETE.
        Some("SET") if matches!(s.name(1).as_deref(), Some("row_security")) => {
            if s.t.len() == 4 && (s.is(2, "TO") || s.text(2) == Some("=")) && s.value(3).is_some_and(|v| v.eq_ignore_ascii_case("off")) {
                Verdict::Drop { why: ROW_SECURITY_OFF }
            } else {
                refuse("row security set by the file to other than off, which would hide rows from the replace")
            }
        }
        Some("SET")
            if matches!(
                s.name(1).as_deref(),
                Some("lock_timeout" | "statement_timeout" | "idle_in_transaction_session_timeout" | "transaction_timeout")
            ) =>
        {
            Verdict::Drop { why: TIMEOUT_DROPPED }
        }
        Some("SET") => set(s, t),
        Some("SELECT") if s.is(3, "set_config") => select(s, t),
        // A sequence's value, as `--data-only` writes it: only a sequence of the rows' schema,
        // set once every row is in.
        Some("SELECT") if s.is(3, "setval") => {
            let Some((schema, name)) = s.value(5).as_deref().and_then(sequence_name) else {
                return refuse("a sequence named other than in two parts, as a dump names one");
            };
            if schema != r.schema {
                return Verdict::Refuse { why: format!("a sequence value set outside {}, the schema the rows go into", r.schema) };
            }
            if !r.sequences.contains(&name) {
                return Verdict::Refuse { why: format!("the sequence {name}, which the import did not check") };
            }
            match select(s, t) {
                Verdict::Pass => Verdict::Drop { why: SEQUENCE_AT_END },
                other => other,
            }
        }
        Some("BEGIN" | "COMMIT") if s.t.len() == 1 => Verdict::Drop { why: FRAMING },
        _ => refuse("a statement other than rows, in a file that holds rows only"),
    }
}

/// Why a file of rows drops a sequence's value where it stands: the import sets it once every
/// row is in, just before `COMMIT`, since a sequence keeps a value set in a transaction that
/// rolls back.
pub const SEQUENCE_AT_END: &str = "a sequence's value is set once every row is in";

/// A sequence named in a string as pg_dump writes it (`public.s`, `"My S"."s"`): its schema and
/// name, exactly two parts, folded as the server folds them; `None` for any other name.
fn sequence_name(v: &str) -> Option<(String, String)> {
    let (schema, rest) = name_part(v)?;
    let (name, end) = name_part(rest.strip_prefix('.')?)?;
    end.is_empty().then_some((schema, name))
}

/// The sequence a `SELECT pg_catalog.setval('<schema>.<name>', …)` sets, as `(schema, name)`
/// folded as the server folds them; `None` for any other statement or name.
pub fn rows_sequence(st: &Statement) -> Option<(String, String)> {
    let text = std::str::from_utf8(&st.text).ok()?;
    let s = Toks::new(text);
    (s.is(0, "SELECT") && s.is(3, "setval")).then(|| s.value(5).as_deref().and_then(sequence_name)).flatten()
}

/// Whether `name` is one of the server's own schemas (`pg_catalog`, `information_schema`,
/// `pg_toast`, any `pg_…`), which no file may write into.
pub fn is_system_schema(name: &str) -> bool {
    system_schema(name)
}

/// The first part of a dotted name in a string, folded as the server folds it, and what follows
/// it: a quoted part (`""` for a quote) or a plain one up to a `.` or a quote.
fn name_part(v: &str) -> Option<(String, &str)> {
    let Some(rest) = v.strip_prefix('"') else {
        let end = v.find(['.', '"']).unwrap_or(v.len());
        return (end > 0).then(|| (v.get(..end).unwrap_or_default().to_ascii_lowercase(), v.get(end..).unwrap_or_default()));
    };
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((at, c)) = chars.next() {
        if c != '"' {
            out.push(c);
        } else if rest.get(at + 1..).is_some_and(|r| r.starts_with('"')) {
            out.push('"');
            chars.next();
        } else {
            return (!out.is_empty()).then(|| (out, rest.get(at + 1..).unwrap_or_default()));
        }
    }
    None
}

/// Why the table a rows statement names at `i` is refused: not one of `r`'s tables, or named
/// with a schema other than `r`'s, or with more parts.
fn rows_target(s: &Toks<'_>, i: usize, r: &Rows<'_>) -> Option<Verdict> {
    let (schema, table) = match (s.name(i), s.text(i + 1) == Some("."), s.name(i + 2)) {
        (Some(schema), true, Some(table)) if name_parts(s, i) == 2 => (Some(schema), table),
        (Some(table), false, _) => (None, table),
        _ => return Some(refuse("a table named other than as the file's own tables are")),
    };
    if schema.is_some_and(|n| n != r.schema) {
        return Some(Verdict::Refuse { why: format!("a table outside {}, the schema the rows go into", r.schema) });
    }
    (!r.tables.contains(&table)).then(|| Verdict::Refuse { why: format!("the table {table}, which the import did not check") })
}

/// The table an `INSERT INTO` or a `COPY` names, as `(schema, table)` folded as the server folds
/// them (`None` for a name without its schema); `None` for any other statement or name.
pub fn rows_table(st: &Statement) -> Option<(Option<String>, String)> {
    let text = std::str::from_utf8(&st.text).ok()?;
    let s = Toks::new(text);
    let at = match s.word(0).as_deref() {
        Some("INSERT") if s.is(1, "INTO") => 2,
        Some("COPY") => 1,
        _ => return None,
    };
    match (s.name(at), s.text(at + 1) == Some(".")) {
        (Some(schema), true) => Some((Some(schema), s.name(at + 2)?)),
        (Some(table), false) => Some((None, table)),
        _ => None,
    }
}

/// A part of a table that a `--clean` dump drops on its own: a constraint (`ALTER TABLE [IF
/// EXISTS] [ONLY] <schema>.<table> DROP CONSTRAINT [IF EXISTS] <name>`, `table` set) or an index
/// (`DROP INDEX [IF EXISTS] <schema>.<name>`, `table` empty); names folded as the server folds
/// them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Part {
    pub schema: String,
    pub table: String,
    pub name: String,
}

/// The part a statement drops on its own, as [`Part`] describes the two forms; `None` for any
/// other statement, and for a name of other than two parts.
pub fn dropped_part(st: &Statement) -> Option<Part> {
    let text = std::str::from_utf8(&st.text).ok()?;
    let s = Toks::new(text);
    let end = |i: usize| i == s.t.len() || (s.text(i) == Some(";") && i + 1 == s.t.len());
    let if_exists = |i: usize| if s.words_are(i, &["IF", "EXISTS"]) { i + 2 } else { i };
    let two = |i: usize| -> Option<(String, String, usize)> {
        if name_parts(&s, i) != 2 {
            return None;
        }
        Some((s.name(i)?, s.name(i + 2)?, i + 3))
    };
    if s.words_are(0, &["DROP", "INDEX"]) {
        let (schema, name, after) = two(if_exists(2))?;
        return end(after).then_some(Part { schema, table: String::new(), name });
    }
    if !s.words_are(0, &["ALTER", "TABLE"]) {
        return None;
    }
    let mut i = if_exists(2);
    if s.is(i, "ONLY") {
        i += 1;
    }
    let (schema, table, i) = two(i)?;
    if !s.words_are(i, &["DROP", "CONSTRAINT"]) {
        return None;
    }
    let i = if_exists(i + 2);
    let name = s.name(i)?;
    end(i + 1).then_some(Part { schema, table, name })
}

/// Why a replace of the open database leaves out a file's DROP of a partition's copy of its
/// parent's constraint or index: the server refuses it alone, and the DROP of its table takes it.
pub const INHERITED_LEFT_OUT: &str = "a partition's copy of its parent's constraint or index goes with its table";

/// Whether the statement writes a large object as pg_dump does (`SELECT pg_catalog.lo_create(…)`,
/// `lo_open`, `lowrite`, `lo_close`, `lo_from_bytea`, `lo_unlink`).
pub fn large_object(st: &Statement) -> bool {
    let Ok(text) = std::str::from_utf8(&st.text) else { return false };
    let s = Toks::new(text);
    let lo = |i: usize| s.word(i).is_some_and(|f| f.starts_with("LO_") || f == "LOWRITE");
    s.is(0, "SELECT") && (lo(1) || lo(3))
}

/// The setting an allowlisted `SET` names, lower case: what a [`SETTING_UNKNOWN`] drop dropped.
pub fn setting_of(st: &Statement) -> Option<String> {
    let text = std::str::from_utf8(&st.text).ok()?;
    let s = Toks::new(text);
    (s.is(0, "SET") && s.t.len() >= 4).then(|| s.name(1)).flatten()
}

/// What the file's statements say about it as a whole, gathered statement by statement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// It drops objects before making them (`--clean`).
    pub has_drops: bool,
    /// It sets owners (`OWNER TO`, `SET SESSION AUTHORIZATION`).
    pub has_owners: bool,
    creates: bool,
    data: bool,
}

impl Facts {
    /// Takes one more statement into account.
    pub fn see(&mut self, st: &Statement) {
        let Ok(text) = std::str::from_utf8(&st.text) else { return };
        let s = Toks::new(text);
        match s.word(0).as_deref() {
            Some("DROP") => self.has_drops = true,
            Some("SELECT") if s.is(3, "lo_unlink") => self.has_drops = true,
            Some("CREATE") => self.creates = true,
            Some("COPY" | "INSERT") => self.data = true,
            Some("SELECT") if s.is(3, "setval") || s.is(3, "lo_create") || s.is(3, "lowrite") => self.data = true,
            Some("SET") if s.words_are(1, &["SESSION", "AUTHORIZATION"]) => self.has_owners = true,
            _ => {}
        }
        if s.is(0, "ALTER") && s.owner_to_at_end().is_some() {
            self.has_owners = true;
        }
    }

    /// Data only: rows and sequence values, no object made.
    pub fn data_only(&self) -> bool {
        self.data && !self.creates
    }
}

fn refuse(why: &str) -> Verdict {
    Verdict::Refuse { why: why.to_owned() }
}

/// The refusal of a statement of more tokens than [`STATEMENT_TOKENS`].
fn too_many_tokens() -> Verdict {
    Verdict::Refuse {
        why: format!("the statement has more than {STATEMENT_TOKENS} words, numbers, names and signs, more than dbee checks in one statement"),
    }
}

fn not_listed(s: &Toks<'_>) -> Verdict {
    let words: Vec<String> = (0..3).map_while(|i| s.word(i)).collect();
    Verdict::Refuse { why: format!("{} is not something a PostgreSQL dump may contain", words.join(" ")) }
}

fn owners(t: &Target<'_>) -> Verdict {
    if t.keep_owners { Verdict::Pass } else { Verdict::Drop { why: OWNERS_OFF } }
}

/// `SET <name> = <literal>` and `SET SESSION AUTHORIZATION <name>`.
fn set(s: &Toks<'_>, t: &Target<'_>) -> Verdict {
    if s.words_are(1, &["SESSION", "AUTHORIZATION"]) {
        return if s.t.len() == 4 && s.literal_or_name(3) { owners(t) } else { not_listed(s) };
    }
    let Some(name) = s.name(1) else { return not_listed(s) };
    let to = s.is(2, "TO") || s.text(2) == Some("=");
    let value = match s.t.len() {
        4 if to && s.literal_or_name(3) => s.value(3),
        _ => None,
    };
    let Some(value) = value else {
        return refuse("a SET other than one setting to one literal");
    };
    if name == "client_encoding" {
        let utf8 = matches!(value.to_ascii_lowercase().as_str(), "utf8" | "utf-8" | "unicode");
        return if utf8 {
            Verdict::Drop { why: ENCODING }
        } else {
            refuse("a client encoding other than UTF8: export the database with --encoding=UTF8")
        };
    }
    if !SETTINGS.contains(&name.as_str()) {
        return Verdict::Refuse { why: format!("SET {name} is not something a PostgreSQL dump may contain") };
    }
    let v = value.to_ascii_lowercase();
    if name == "standard_conforming_strings" && v != "on" {
        return refuse("standard_conforming_strings off changes how strings are read: only on is run");
    }
    if name == "default_with_oids" && !matches!(v.as_str(), "false" | "off") {
        return refuse("default_with_oids may only be false");
    }
    known(&name, t)
}

fn known(name: &str, t: &Target<'_>) -> Verdict {
    match t.settings {
        Some(names) if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) => Verdict::Drop { why: SETTING_UNKNOWN },
        _ => Verdict::Pass,
    }
}

/// `SELECT pg_catalog.<f>(<literal>, …)`, and `--clean --if-exists`'s
/// `SELECT pg_catalog.lo_unlink(oid) FROM pg_catalog.pg_largeobject_metadata WHERE oid = '<n>'`.
fn select(s: &Toks<'_>, t: &Target<'_>) -> Verdict {
    let qualified = s.is_name(1, "pg_catalog") && s.text(2) == Some(".");
    let Some(f) = s.name(3).filter(|f| qualified && FUNCTIONS.contains(&f.as_str())) else {
        return refuse("a SELECT other than a call of a listed pg_catalog function with literal arguments");
    };
    if s.text(4) != Some("(") {
        return not_listed(s);
    }
    let mut i = 5;
    let mut args = Vec::new();
    if s.text(i) == Some(")") {
        i += 1;
    } else {
        loop {
            let start = i;
            if s.text(i) == Some("-") && s.kind(i + 1) == Some(TokenKind::Number) {
                i += 1;
            }
            let literal = s.literal(i) || (f == "lo_unlink" && s.is_name(i, "oid") && s.text(i + 1) == Some(")"));
            if !literal {
                return refuse("a pg_catalog function called with something other than literal arguments");
            }
            args.push(start);
            i += 1;
            match s.text(i) {
                Some(",") => i += 1,
                Some(")") => {
                    i += 1;
                    break;
                }
                _ => return not_listed(s),
            }
        }
    }
    let metadata = f == "lo_unlink" && s.is_name(5, "oid") && {
        let tail = ["FROM", "pg_catalog", ".", "pg_largeobject_metadata", "WHERE", "oid", "="];
        tail.iter().enumerate().all(|(k, w)| s.text(i + k).is_some_and(|x| x.eq_ignore_ascii_case(w))) && s.literal(i + 7) && s.t.len() == i + 8
    };
    if !metadata && (s.t.len() != i || (f == "lo_unlink" && s.is_name(5, "oid"))) {
        return refuse("more than one pg_catalog function call");
    }
    if f == "set_config" {
        let search_path = args.first().and_then(|&a| s.value(a)).is_some_and(|v| v == "search_path");
        let session = args.get(2).is_some_and(|&a| s.is(a, "false"));
        if !(search_path && session && args.len() == 3) {
            return refuse("set_config of something other than search_path for the session");
        }
        // pg_dump empties the search path, so that every name in the file is read as written.
        if args.get(1).and_then(|&a| s.value(a)).is_none_or(|v| !v.is_empty()) {
            return refuse("a search path other than the empty one a dump sets");
        }
        return known("search_path", t);
    }
    Verdict::Pass
}

fn create(s: &Toks<'_>, t: &Target<'_>) -> Verdict {
    let mut i = 1;
    loop {
        match s.word(i).as_deref() {
            Some("OR") if s.is(i + 1, "REPLACE") => i += 2,
            Some("UNIQUE" | "UNLOGGED" | "DEFAULT" | "TRUSTED" | "PROCEDURAL" | "CONSTRAINT") => i += 1,
            _ => break,
        }
    }
    let Some(after) = object_kind(s, i) else { return not_listed(s) };
    let mut name = after;
    if s.words_are(name, &["IF", "NOT", "EXISTS"]) {
        name += 3;
    }
    if s.is(i, "INDEX") && s.is(name, "CONCURRENTLY") {
        name += 1;
    }
    if let Some(no) = target_refused(s, i, name, true).or_else(|| created_ties(s, i, after, name)) {
        return no;
    }
    if s.is(i, "SCHEMA") {
        // A schema as pg_dump makes it: its name alone; a schema element would run with it.
        let end = name + 1;
        let bare = s.t.len() == end || (t.keep_owners && s.is(end, "AUTHORIZATION") && s.name(end + 1).is_some() && s.t.len() == end + 2);
        if !bare {
            return refuse("a CREATE SCHEMA with more than its name, which a dump writes alone");
        }
    }
    if s.is(i, "FUNCTION") || s.is(i, "PROCEDURE") {
        let languages: Vec<usize> = (after..s.t.len()).filter(|&k| s.depth(k) == 0 && s.is(k, "LANGUAGE")).map(|k| k + 1).collect();
        if languages.iter().any(|&k| !plain_language(s, k)) {
            return refuse("a language written other than as a word or a plain quoted string, as a dump writes it");
        }
        if languages.iter().any(|&k| native(s, k)) {
            return refuse("a function written in C, which loads a library into the server: dbee does not import it");
        }
    }
    // `CREATE TABLE … AS` and `… AS EXECUTE` fill the table from a query as it is made; a column
    // list and a generated column's `AS` are inside brackets.
    let top = |w: &str| (after..s.t.len()).any(|k| s.depth(k) == 0 && s.is(k, w));
    if s.is(i, "TABLE") && (top("AS") || top("EXECUTE")) {
        return refuse("CREATE TABLE … AS, which runs a query as the table is made");
    }
    // A materialized view is made empty, as pg_dump writes it, and filled by its REFRESH.
    let n = s.t.len();
    if s.words_are(i, &["MATERIALIZED", "VIEW"]) && !(n >= 3 && s.words_are(n - 3, &["WITH", "NO", "DATA"]) && s.depth(n - 3) == 0) {
        return refuse("a materialized view filled as it is made; a dump makes it WITH NO DATA");
    }
    if s.is(i, "SCHEMA") && !t.file_has_drops && !s.is(after, "IF") {
        let exists = s.name(after).is_some_and(|n| t.schemas.contains(&n));
        if let (true, Some(tok)) = (exists, s.t.get(after)) {
            let mut text = s.src.get(..tok.range.start).unwrap_or("").as_bytes().to_vec();
            text.extend_from_slice(b"IF NOT EXISTS ");
            text.extend_from_slice(s.src.get(tok.range.start..).unwrap_or("").as_bytes());
            return Verdict::Rewrite { text, why: "the schema exists in the target and the file drops nothing" };
        }
    }
    Verdict::Pass
}

/// Why an object a new object of the kind at `kind` (named at `name`, its kind's words ending at
/// `after`) is tied to is refused, by the same check as the object itself: a table's parents and
/// the tables it references, copies (`LIKE`) or is typed by (`OF`); a constraint trigger's other
/// table; the table statistics are on; the tables a rule's action writes to.
fn created_ties(s: &Toks<'_>, kind: usize, after: usize, name: usize) -> Option<Verdict> {
    let top = |k: usize| s.depth(k) == 0;
    if s.is(kind, "TABLE") || s.words_are(kind, &["FOREIGN", "TABLE"]) {
        if let Some(no) = references(s, after) {
            return Some(no);
        }
        if let Some(end) = s.skip_name(name)
            && s.is(end, "OF")
            && let Some(no) = qualified(s, end + 1)
        {
            return Some(no);
        }
        for k in after..s.t.len() {
            // `LIKE` as an element of the column list, not inside an expression.
            let element = s.depth(k) == 1 && k > 0 && matches!(s.text(k - 1), Some("(" | ","));
            let at = if element && s.is(k, "LIKE") {
                Some(k + 1)
            } else if top(k) && s.words_are(k, &["PARTITION", "OF"]) {
                Some(k + 2)
            } else {
                None
            };
            if let Some(no) = at.and_then(|at| qualified(s, at)) {
                return Some(no);
            }
            if top(k) && s.is(k, "INHERITS") && s.text(k + 1) == Some("(") {
                let mut j = k + 2;
                loop {
                    if let Some(no) = qualified(s, j) {
                        return Some(no);
                    }
                    match s.skip_name(j) {
                        Some(next) if s.text(next) == Some(",") => j = next + 1,
                        _ => break,
                    }
                }
            }
        }
        return None;
    }
    if s.is(kind, "TRIGGER") || s.is(kind, "STATISTICS") {
        let from = (after..s.t.len()).find(|&k| top(k) && s.is(k, "FROM"))?;
        return qualified(s, from + 1);
    }
    if s.is(kind, "RULE") {
        let action = (after..s.t.len()).find(|&k| top(k) && s.is(k, "DO"))?;
        for k in action + 1..s.t.len() {
            let starts = matches!(s.text(k - 1), Some("(" | ";")) || s.is(k - 1, "DO") || s.is(k - 1, "INSTEAD") || s.is(k - 1, "ALSO");
            if !starts {
                continue;
            }
            let mut table = if s.words_are(k, &["INSERT", "INTO"]) || s.words_are(k, &["DELETE", "FROM"]) {
                k + 2
            } else if s.is(k, "UPDATE") {
                k + 1
            } else {
                continue;
            };
            if s.is(table, "ONLY") {
                table += 1;
            }
            if let Some(no) = qualified(s, table) {
                return Some(no);
            }
        }
    }
    None
}

/// Why a table a `REFERENCES` from `from` on names is refused.
fn references(s: &Toks<'_>, from: usize) -> Option<Verdict> {
    (from..s.t.len()).filter(|&k| s.is(k, "REFERENCES")).find_map(|k| qualified(s, k + 1))
}

/// Whether a partition bound (`FOR VALUES …` outside brackets, to the statement's end) holds only
/// what pg_dump writes in one: literals, `MINVALUE`, `MAXVALUE`, a hash bound's `MODULUS` and
/// `REMAINDER`. True when there is no bound.
fn literal_bound(s: &Toks<'_>) -> bool {
    let Some(at) = (0..s.t.len()).find(|&k| s.depth(k) == 0 && s.words_are(k, &["FOR", "VALUES"])) else { return true };
    (at + 2..s.t.len()).all(|k| match s.text(k) {
        Some("(" | ")" | ",") => true,
        Some("-" | "+") => s.kind(k + 1) == Some(TokenKind::Number),
        _ => match s.kind(k) {
            Some(TokenKind::String | TokenKind::Number) => true,
            _ => matches!(
                s.word(k).as_deref(),
                Some("IN" | "FROM" | "TO" | "WITH" | "MODULUS" | "REMAINDER" | "MINVALUE" | "MAXVALUE" | "NULL" | "TRUE" | "FALSE")
            ),
        },
    })
}

/// The actions of `ALTER TABLE`, `ALTER VIEW` and `ALTER MATERIALIZED VIEW` a dump writes.
fn table_action(s: &Toks<'_>, i: usize) -> bool {
    let w = |k: usize| s.word(i + k);
    let column = if s.is(i + 1, "COLUMN") { i + 3 } else { i + 2 };
    match w(0).as_deref() {
        Some("ADD") => s.is(i + 1, "CONSTRAINT"),
        Some("DROP") => s.is(i + 1, "CONSTRAINT"),
        Some("ALTER") => {
            let a = s.word(column);
            let b = s.word(column + 1);
            matches!(
                (a.as_deref(), b.as_deref()),
                (Some("SET"), Some("DEFAULT" | "STATISTICS" | "STORAGE" | "COMPRESSION" | "NOT"))
                    | (Some("DROP"), Some("DEFAULT" | "IDENTITY" | "NOT"))
                    | (Some("ADD"), Some("GENERATED"))
            ) || (a.as_deref() == Some("SET") && s.text(column + 1) == Some("("))
        }
        Some("ATTACH") => s.is(i + 1, "PARTITION"),
        Some("ENABLE" | "DISABLE") => {
            matches!(w(1).as_deref(), Some("TRIGGER" | "RULE" | "ROW"))
                || (matches!(w(1).as_deref(), Some("ALWAYS" | "REPLICA")) && matches!(w(2).as_deref(), Some("TRIGGER" | "RULE")))
        }
        Some("FORCE") => s.words_are(i + 1, &["ROW", "LEVEL", "SECURITY"]),
        Some("CLUSTER") => s.is(i + 1, "ON"),
        Some("REPLICA") => s.is(i + 1, "IDENTITY"),
        Some("SET") => s.text(i + 1) == Some("("),
        Some("INHERIT") => true,
        _ => false,
    }
}

fn alter(s: &Toks<'_>, t: &Target<'_>) -> Verdict {
    if s.words_are(1, &["DEFAULT", "PRIVILEGES"]) {
        // The schemas it applies in are checked as any schema a statement names.
        let schemas = (3..s.t.len()).find(|&k| s.depth(k) == 0 && s.words_are(k, &["IN", "SCHEMA"]));
        return schemas.and_then(|k| each_refused(s, k + 1, k + 2, false)).unwrap_or_else(|| owners(t));
    }
    let Some(mut i) = object_kind(s, 1) else { return not_listed(s) };
    let table = s.is(1, "TABLE") || s.is(1, "VIEW") || s.words_are(1, &["MATERIALIZED", "VIEW"]);
    if s.words_are(i, &["IF", "EXISTS"]) {
        i += 2;
    }
    if table && s.is(i, "ONLY") {
        i += 1;
    }
    if let Some(no) = target_refused(s, 1, i, false) {
        return no;
    }
    let Some(i) = subject_end(s, i) else { return not_listed(s) };
    if let Some(no) = altered_ties(s, i, table) {
        return no;
    }
    if s.owner_to_at_end() == Some(i) {
        return owners(t);
    }
    if table {
        if s.top_level_comma(i) {
            return refuse("an ALTER TABLE with several actions");
        }
        return if table_action(s, i) { Verdict::Pass } else { not_listed(s) };
    }
    let ok = (s.is(1, "SEQUENCE") && s.words_are(i, &["OWNED", "BY"]))
        || (s.is(1, "INDEX") && (s.words_are(i, &["ATTACH", "PARTITION"]) || (s.words_are(i, &["ALTER", "COLUMN"]) && s.is(i + 3, "SET"))))
        || (s.is(1, "DOMAIN") && s.words_are(i, &["ADD", "CONSTRAINT"]));
    if ok { Verdict::Pass } else { not_listed(s) }
}

/// Why an object an `ALTER` whose action starts at `i` ties its subject to is refused: a parent
/// (`INHERIT`), a partition (`ATTACH PARTITION`), the column owning a sequence (`OWNED BY`, named
/// `schema.table.column`), a referenced table.
fn altered_ties(s: &Toks<'_>, i: usize, table: bool) -> Option<Verdict> {
    if table && s.is(i, "INHERIT") {
        return qualified(s, i + 1);
    }
    if (table || s.is(1, "INDEX")) && s.words_are(i, &["ATTACH", "PARTITION"]) {
        return qualified(s, i + 2);
    }
    if s.is(1, "SEQUENCE") && s.words_are(i, &["OWNED", "BY"]) && !s.is(i + 2, "NONE") {
        return qualified_parts(s, i + 2, 3, 3);
    }
    if table { references(s, i) } else { None }
}

/// The index after the object an `ALTER` names at `i`: a dotted name, a large object's number,
/// an operator's symbol; then a routine's or an operator's argument list and an operator class's
/// `USING <method>`.
fn subject_end(s: &Toks<'_>, i: usize) -> Option<usize> {
    let mut i = if s.words_are(1, &["LARGE", "OBJECT"]) && s.kind(i) == Some(TokenKind::Number) {
        i + 1
    } else if s.is(1, "OPERATOR") && !s.is(2, "CLASS") && !s.is(2, "FAMILY") {
        (i..s.t.len()).find(|&k| s.text(k) == Some("("))?
    } else {
        s.skip_name(i)?
    };
    if s.text(i) == Some("(") {
        i = s.close_of(i)? + 1;
    }
    if s.is(i, "USING") && s.name(i + 1).is_some() {
        i += 2;
    }
    Some(i)
}

/// `GRANT`/`REVOKE` on an object; a role granted to a role (no `ON`) is refused.
fn grant(s: &Toks<'_>, t: &Target<'_>) -> Verdict {
    let to = s.t.iter().enumerate().position(|(k, _)| s.depth(k) == 0 && (s.is(k, "TO") || s.is(k, "FROM")));
    let on = s.t.iter().enumerate().position(|(k, _)| s.depth(k) == 0 && s.is(k, "ON"));
    let Some(on) = on.filter(|on| to.is_none_or(|to| *on < to)) else {
        return refuse("a grant of a role to a role");
    };
    if matches!(s.word(on + 1).as_deref(), Some("DATABASE" | "TABLESPACE" | "FOREIGN" | "PARAMETER" | "ALL")) {
        return not_listed(s);
    }
    // Without Keep owners nothing of it runs but a REVOKE from PUBLIC alone: it names no role,
    // and only narrows what everyone may do with an object the file makes. Not on a schema:
    // pg_dump writes PUBLIC's rights on one that gives PUBLIC rights by default (`public`) as a
    // REVOKE from PUBLIC and a GRANT to PUBLIC together, and the GRANT is left out, so the REVOKE
    // is too.
    let last = s.t.len().saturating_sub(1);
    let end = if s.is(last, "CASCADE") || s.is(last, "RESTRICT") { last } else { s.t.len() };
    let from_public = s.is(0, "REVOKE")
        && !s.is(on + 1, "SCHEMA")
        && to.is_some_and(|k| s.is(k, "FROM") && s.is(k + 1, "PUBLIC") && k + 2 == end);
    if !t.keep_owners && !from_public {
        return owners(t);
    }
    // pg_dump names the kind of every object it grants on.
    let Some(name) = object_kind(s, on + 1) else {
        return refuse("a GRANT or REVOKE that does not name the kind of its object");
    };
    each_refused(s, on + 1, name, false).unwrap_or_else(|| if from_public { Verdict::Pass } else { owners(t) })
}

/// `COMMENT ON` and `SECURITY LABEL … ON` the object at `at`: one of [`KINDS`], a column
/// (`schema.table.column`) or a constraint (`name ON [DOMAIN] schema.object`).
fn commented(s: &Toks<'_>, at: usize) -> Verdict {
    if s.is(at, "COLUMN") {
        return qualified_parts(s, at + 1, 3, 3).unwrap_or(Verdict::Pass);
    }
    if s.is(at, "CONSTRAINT") {
        let Some(on) = (at + 1..s.t.len()).find(|&k| s.depth(k) == 0 && s.is(k, "ON")) else { return not_listed(s) };
        let object = if s.is(on + 1, "DOMAIN") { on + 2 } else { on + 1 };
        return qualified(s, object).unwrap_or(Verdict::Pass);
    }
    match object_kind(s, at) {
        Some(name) => checked(s, at, name, false, Verdict::Pass),
        None => not_listed(s),
    }
}

/// `verdict`, unless the object named at `name` (of the kind at `kind`) is refused.
fn checked(s: &Toks<'_>, kind: usize, name: usize, creating: bool, verdict: Verdict) -> Verdict {
    target_refused(s, kind, name, creating).unwrap_or(verdict)
}

/// The kinds that live in no schema: their own rules apply.
const SCHEMALESS: &[&[&str]] = &[&["EXTENSION"], &["LANGUAGE"], &["CAST"], &["ACCESS", "METHOD"], &["LARGE", "OBJECT"], &["TRANSFORM"]];

/// Why the object a statement acts on (named at `name`, of the kind written at `kind`; `kind`
/// 0 for `COPY` and `INSERT`, whose object is a table) may not be touched; `None` when it may.
/// An object that lives in a schema is named with its schema, as pg_dump writes every name (it
/// empties the search path), and that schema is not one of the server's own (`pg_catalog`,
/// `information_schema`, `pg_toast`, any `pg_…`). A schema itself is not one of those. A trigger,
/// policy, rule or (made) index is named alone and checked through the table it is on.
fn target_refused(s: &Toks<'_>, kind: usize, name: usize, creating: bool) -> Option<Verdict> {
    if SCHEMALESS.iter().any(|k| s.words_are(kind, k)) {
        if let Some(key) = schemaless_key(s, kind, name) {
            s.subjects.borrow_mut().push(Made { class: class_of(s, kind), schema: String::new(), name: key, args: None, on: None });
        }
        return None;
    }
    if s.is(kind, "SCHEMA") {
        return match s.name(name) {
            Some(n) if system_schema(&n) => Some(Verdict::Refuse { why: format!("the schema {n}, which is the server's own") }),
            Some(n) => {
                s.subjects.borrow_mut().push(Made { class: "schema".into(), schema: String::new(), name: n, args: None, on: None });
                None
            }
            None => Some(not_listed(s)),
        };
    }
    let on_table = s.is(kind, "TRIGGER") || s.is(kind, "POLICY") || s.is(kind, "RULE") || (creating && s.is(kind, "INDEX"));
    if on_table {
        let on = (name..s.t.len()).find(|&k| s.depth(k) == 0 && s.is(k, "ON"))?;
        let mut table = on + 1;
        if s.is(kind, "RULE") && creating {
            // `CREATE RULE r AS ON <event> TO <table>`.
            table = (on + 1..s.t.len()).find(|&k| s.depth(k) == 0 && s.is(k, "TO"))? + 1;
        }
        if s.is(table, "ONLY") {
            table += 1;
        }
        return qualified(s, table);
    }
    let no = qualified(s, name);
    if no.is_none()
        && let (Some(schema), Some(object)) = (s.name(name), s.name(name + 2))
    {
        let class = class_of(s, kind);
        let args = if class == "routine" { routine_args(s, kind, name) } else { None };
        if !class.is_empty() {
            s.subjects.borrow_mut().push(Made { class, schema, name: object, args, on: None });
        }
    }
    no
}

/// Why the name at `i` is refused as the target of a statement: not written with its schema, of
/// more than two parts, or in one of the server's own schemas.
fn qualified(s: &Toks<'_>, i: usize) -> Option<Verdict> {
    qualified_parts(s, i, 2, 2)
}

/// [`qualified`] for a name of `least` to `most` parts (a column's is `schema.table.column`).
/// The server reads `<database>.<schema>.<object>` as the current database's object, so a longer
/// name than a dump writes is refused whatever its first part is; and a column's first part is
/// its table's schema only when it has all three.
fn qualified_parts(s: &Toks<'_>, i: usize, least: usize, most: usize) -> Option<Verdict> {
    let Some(schema) = s.name(i).filter(|_| s.text(i + 1) == Some(".")) else {
        return Some(refuse("an object named without its schema; a dump names every object with its schema"));
    };
    let parts = name_parts(s, i);
    if parts > most {
        return Some(refuse("a name of more parts than a dump writes (its schema and its name)"));
    }
    if parts < least {
        return Some(refuse("a column named without its table's schema; a dump names it schema.table.column"));
    }
    if system_schema(&schema) {
        return Some(Verdict::Refuse { why: format!("an object in {schema}, a schema of the server's own") });
    }
    // An operator's name is a symbol, kept as written.
    let object = s.name(i + 2).or_else(|| s.text(i + 2).map(str::to_owned)).unwrap_or_default();
    s.seen.borrow_mut().push((schema, object));
    None
}

/// How many dotted parts the name at `i` has.
fn name_parts(s: &Toks<'_>, i: usize) -> usize {
    let mut parts = 1;
    let mut k = i + 1;
    while s.text(k) == Some(".") && s.text(k + 1).is_some() {
        parts += 1;
        k += 2;
    }
    parts
}

/// Why one of the objects of a comma list starting at `name` (`a, b` in `GRANT … ON TABLE a, b`,
/// `DROP TABLE a, b`; a routine's with its arguments) is refused as the target of the kind at
/// `kind`; `None` when none is.
fn each_refused(s: &Toks<'_>, kind: usize, name: usize, creating: bool) -> Option<Verdict> {
    let mut i = name;
    loop {
        if let Some(no) = target_refused(s, kind, i, creating) {
            return Some(no);
        }
        let read = s.skip_name(i).and_then(|next| if s.text(next) == Some("(") { s.close_of(next).map(|c| c + 1) } else { Some(next) });
        let Some(next) = read else {
            // An item that is not a plain name (an operator, a large object's number) cannot be
            // stepped over, so the items after it would go unchecked: a dump names one object.
            return list_after(s, i).then(|| refuse("a list whose items are not all plain names; a dump names one object at a time"));
        };
        if s.text(next) != Some(",") || s.depth(next) != s.depth(i) {
            return None;
        }
        i = next + 1;
    }
}

/// Whether a `,` at the depth of `i` follows it before the list ends (`TO`, `FROM`, `CASCADE`,
/// `RESTRICT` or the statement's end).
fn list_after(s: &Toks<'_>, i: usize) -> bool {
    let d = s.depth(i);
    (i..s.t.len())
        .filter(|&k| s.depth(k) == d)
        .take_while(|&k| !(s.is(k, "TO") || s.is(k, "FROM") || s.is(k, "CASCADE") || s.is(k, "RESTRICT")))
        .any(|k| s.text(k) == Some(","))
}

/// `pg_catalog`, `information_schema`, `pg_toast` and every other schema whose name starts `pg_`.
fn system_schema(name: &str) -> bool {
    name.starts_with("pg_") || name == "information_schema"
}

/// The language at `i` is written as pg_dump writes one: a word, or a plain `'…'` string.
fn plain_language(s: &Toks<'_>, i: usize) -> bool {
    match s.kind(i) {
        Some(TokenKind::Keyword | TokenKind::Ident) => true,
        Some(TokenKind::String) => s.text(i).is_some_and(|x| x.starts_with('\'')),
        _ => false,
    }
}

/// The language named at `i` (a word or a string) is `c` or `internal`.
fn native(s: &Toks<'_>, i: usize) -> bool {
    s.value(i).is_some_and(|l| l.eq_ignore_ascii_case("c") || l.eq_ignore_ascii_case("internal"))
}

/// `COPY <table> [(<columns>)] FROM stdin`.
fn copy(st: &Statement, s: &Toks<'_>) -> Verdict {
    let Some(mut i) = s.skip_name(1) else { return not_listed(s) };
    if s.text(i) == Some("(") {
        let Some(close) = s.close_of(i) else { return not_listed(s) };
        i = close + 1;
    }
    if st.copy_from_stdin && s.words_are(i, &["FROM", "STDIN"]) && s.t.len() == i + 2 {
        Verdict::Pass
    } else {
        refuse("a COPY other than COPY … FROM stdin")
    }
}

/// `INSERT INTO <table> [(<columns>)] [OVERRIDING SYSTEM VALUE] VALUES …`, as `--inserts` writes.
fn insert(s: &Toks<'_>, casts: bool) -> Verdict {
    let Some(mut i) = s.is(1, "INTO").then(|| s.skip_name(2)).flatten() else { return not_listed(s) };
    if s.text(i) == Some("(") {
        let Some(close) = s.close_of(i) else { return not_listed(s) };
        i = close + 1;
    }
    if s.words_are(i, &["OVERRIDING", "SYSTEM", "VALUE"]) {
        i += 3;
    }
    let plain = s.is(i, "VALUES") && !(i..s.t.len()).any(|k| s.depth(k) == 0 && (s.is(k, "ON") || s.is(k, "RETURNING") || s.is(k, "SELECT")));
    if !plain {
        return refuse("an INSERT other than INSERT … VALUES");
    }
    if literal_rows(s, i + 1, casts) { Verdict::Pass } else { refuse("an INSERT whose values are not all literals") }
}

/// The rows after `VALUES` hold literals only, as `--inserts` writes them: `(value, …), …`, each
/// value a number (signed), a string (`E'…'`, `B'…'`, `X'…'` too), `NULL`, `DEFAULT`, `true`,
/// `false` or a typed literal (`date '…'`), followed by casts to a type name (`::numeric(5,2)[]`),
/// and then only `,` or `)`. A function call, a subquery, an operator, a second expression or a
/// column reference is something the server would evaluate, and is refused.
fn literal_rows(s: &Toks<'_>, from: usize, casts: bool) -> bool {
    let mut i = from;
    loop {
        if s.text(i) != Some("(") {
            return false;
        }
        i += 1;
        loop {
            let value = if casts { cast_value(s, i).or_else(|| literal_value(s, i)) } else { literal_value(s, i) };
            let Some(next) = value else { return false };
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

/// The index after one literal value at `i` and its casts; `None` when it is not one.
fn literal_value(s: &Toks<'_>, mut i: usize) -> Option<usize> {
    if matches!(s.text(i), Some("-" | "+")) && s.kind(i + 1) == Some(TokenKind::Number) {
        i += 1;
    }
    match s.kind(i)? {
        TokenKind::String | TokenKind::Number => i += 1,
        TokenKind::Keyword | TokenKind::Ident => {
            let text = s.text(i)?;
            if ["NULL", "DEFAULT", "TRUE", "FALSE"].iter().any(|w| text.eq_ignore_ascii_case(w)) {
                i += 1;
            } else if s.kind(i + 1) == Some(TokenKind::String) {
                i += 2;
            } else {
                return None;
            }
        }
        _ => return None,
    }
    loop {
        // `::`, which the lexer may hand out as two `:`.
        let after = match (s.text(i), s.text(i + 1)) {
            (Some("::"), _) => i + 1,
            (Some(":"), Some(":")) => i + 2,
            _ => return Some(i),
        };
        i = type_name(s, after)?;
    }
}

/// The index after `CAST(<literal> AS <type name>)` at `i`, as dbee's writer writes a value: the
/// literal a string, a number (signed) or `NULL`, `TRUE`, `FALSE`; the type name in the shape the
/// writer checks its type names against (words, quoted names, dots, a modifier of numbers,
/// array brackets). Nothing nested, no call.
fn cast_value(s: &Toks<'_>, i: usize) -> Option<usize> {
    if !(s.is(i, "CAST") && s.text(i + 1) == Some("(")) {
        return None;
    }
    let close = s.close_of(i + 1)?;
    let mut k = i + 2;
    if matches!(s.text(k), Some("-" | "+")) && s.kind(k + 1) == Some(TokenKind::Number) {
        k += 1;
    }
    let literal = matches!(s.kind(k), Some(TokenKind::String | TokenKind::Number)) || ["NULL", "TRUE", "FALSE"].iter().any(|w| s.is(k, w));
    if !literal || !s.is(k + 1, "AS") || k + 2 >= close {
        return None;
    }
    // A collation is no part of a type name the writer writes.
    if (k + 2..close).any(|j| s.is(j, "COLLATE")) {
        return None;
    }
    let from = s.t.get(k + 2)?.range.start;
    let to = s.t.get(close)?.range.start;
    let name = s.src.get(from..to)?.trim();
    crate::dialect::postgres_type_name(name).then_some(close + 1)
}

/// The type names of more than one word a cast may name.
const TYPE_WORDS: &[&[&str]] = &[
    &["DOUBLE", "PRECISION"],
    &["CHARACTER", "VARYING"],
    &["BIT", "VARYING"],
    &["TIMESTAMP", "WITH", "TIME", "ZONE"],
    &["TIMESTAMP", "WITHOUT", "TIME", "ZONE"],
    &["TIME", "WITH", "TIME", "ZONE"],
    &["TIME", "WITHOUT", "TIME", "ZONE"],
];

/// The index after a cast's type name at `i`: one of [`TYPE_WORDS`], or a name, optionally
/// schema-qualified, either quoted; then a modifier of numbers in brackets and `[]`s.
fn type_name(s: &Toks<'_>, mut i: usize) -> Option<usize> {
    let part = |k: usize| matches!(s.kind(k), Some(TokenKind::Keyword | TokenKind::Ident | TokenKind::QuotedIdent));
    if let Some(words) = TYPE_WORDS.iter().find(|w| s.words_are(i, w)) {
        i += words.len();
    } else {
        if !part(i) {
            return None;
        }
        i += 1;
        if s.text(i) == Some(".") {
            if !part(i + 1) {
                return None;
            }
            i += 2;
        }
    }
    if s.text(i) == Some("(") {
        let close = s.close_of(i)?;
        if !(i + 1..close).all(|k| s.kind(k) == Some(TokenKind::Number) || s.text(k) == Some(",")) {
            return None;
        }
        i = close + 1;
    }
    while s.text(i) == Some("[") && s.text(i + 1) == Some("]") {
        i += 2;
    }
    Some(i)
}

/// The index after an object kind of [`KINDS`] at `i`, if one is there.
fn object_kind(s: &Toks<'_>, i: usize) -> Option<usize> {
    KINDS.iter().find(|k| s.words_are(i, k)).map(|k| i + k.len())
}

/// A statement's significant tokens.
struct Toks<'a> {
    src: &'a str,
    t: Vec<Token>,
    /// The parenthesis depth before each token.
    depths: Vec<u32>,
    /// The statement has more tokens than [`STATEMENT_TOKENS`]: none is kept.
    over: bool,
    /// Every name [`qualified_parts`] accepted, as `(schema, object)`.
    seen: std::cell::RefCell<Vec<(String, String)>>,
    /// The object each statement acts on, as [`target_refused`] accepted it, with its class.
    subjects: std::cell::RefCell<Vec<Made>>,
}

impl<'a> Toks<'a> {
    fn new(src: &'a str) -> Toks<'a> {
        Toks::at_most(src, STATEMENT_TOKENS)
    }

    /// The statement's significant tokens when it has at most `max` tokens; none, and `over`, when
    /// it has more.
    fn at_most(src: &'a str, max: usize) -> Toks<'a> {
        let got = tokens_at_most(Dialect::Postgres, src, max, significant);
        let over = got.is_none();
        let t = got.unwrap_or_default();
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
        Toks { src, t, depths, over, seen: std::cell::RefCell::new(Vec::new()), subjects: std::cell::RefCell::new(Vec::new()) }
    }

    fn text(&self, i: usize) -> Option<&'a str> {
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

    /// A name at `i` as the server folds it: unquoted lower case, quoted as written.
    fn name(&self, i: usize) -> Option<String> {
        match self.kind(i)? {
            TokenKind::Keyword | TokenKind::Ident => self.text(i).map(str::to_ascii_lowercase),
            TokenKind::QuotedIdent => self.text(i).and_then(|x| unquoted(x, '\\')),
            _ => None,
        }
    }

    fn is_name(&self, i: usize, n: &str) -> bool {
        self.name(i).is_some_and(|x| x == n)
    }

    fn literal(&self, i: usize) -> bool {
        matches!(self.kind(i), Some(TokenKind::String | TokenKind::Number)) || self.is(i, "true") || self.is(i, "false")
    }

    fn literal_or_name(&self, i: usize) -> bool {
        self.literal(i) || matches!(self.kind(i), Some(TokenKind::Keyword | TokenKind::Ident | TokenKind::QuotedIdent))
    }

    /// A literal's or a word's value: a string's text without its quotes.
    fn value(&self, i: usize) -> Option<String> {
        match self.kind(i)? {
            TokenKind::String => self.text(i).filter(|x| x.starts_with('\'')).and_then(|x| unquoted(x, '\\')),
            TokenKind::Number | TokenKind::Keyword | TokenKind::Ident => self.text(i).map(str::to_owned),
            TokenKind::QuotedIdent => self.name(i),
            _ => None,
        }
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

    fn top_level_comma(&self, from: usize) -> bool {
        (from..self.t.len()).any(|k| self.depth(k) == 0 && self.text(k) == Some(","))
    }

    /// The index of `OWNER` when the statement ends with `OWNER TO <one role>`.
    fn owner_to_at_end(&self) -> Option<usize> {
        let n = self.t.len();
        let i = n.checked_sub(3)?;
        (self.words_are(i, &["OWNER", "TO"]) && self.depth(i) == 0 && self.name(i + 2).is_some()).then_some(i)
    }
}

#[cfg(test)]
mod tests;
