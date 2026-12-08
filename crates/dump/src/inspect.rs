//! What a dump file is, read without running any of it: its kind, the tool and server that made
//! it, and whether it is complete.
//!
//! A plain file is read once to its end (through gzip when its first bytes are gzip's): its first
//! [`HEAD`] bytes give the maker's header and the first line by which the file goes into a
//! database it names itself ([`NamedDatabase`]), its last bytes the maker's trailer; its
//! statements are not read. A PostgreSQL custom-format archive is read from its header and its
//! table of contents, which lie at its start; no tool runs.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use dbee_sql::Dialect;
use dbee_sql::export::{FILE_END, file_mark};

use crate::tools::ArchiveFormat;

/// The bytes read from a file at a time.
pub const CHUNK: usize = 64 << 10;
/// The first 16 bytes of every SQLite database file.
pub const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
/// The bytes of a plain file's start its header is read from.
pub const HEAD: usize = 64 << 10;
/// The most tables an archive's facts list; the counts go on past it.
pub const TABLES_KEPT: usize = 10_000;
/// The most table-of-contents entries read from an archive.
pub const TOC_MAX: u64 = 4_000_000;
/// The longest name or word kept from an archive's entry; longer ones are skipped.
const KEPT_TEXT: usize = 4096;
/// The longest string an archive's entry may hold (a function's body); a longer one ends the read.
const STRING_MAX: u64 = 1 << 30;
/// The PostgreSQL limit on a database name, in bytes.
pub const PG_NAME_BYTES: usize = 63;
/// The most table-of-contents entries [`toc`] keeps; an archive of more is not listed.
pub const TOC_ENTRIES_KEPT: u64 = 200_000;
/// The most dependencies, of all its entries together, [`toc`] keeps; an archive of more is not
/// listed.
pub const TOC_DEPS_KEPT: u64 = 4_000_000;

/// One entry of an archive's table of contents, as `pg_restore --use-list` names it by `id`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TocEntry {
    /// The dump id: what a line of a `--use-list` begins with.
    pub id: i64,
    /// What the entry makes or holds: `TABLE`, `TABLE DATA`, `INDEX`, `FK CONSTRAINT`, …
    pub desc: String,
    /// Its schema; empty for an object of none.
    pub namespace: String,
    /// Its name (a constraint's or a column default's as pg_dump tags it).
    pub tag: String,
    /// The dump ids of the entries it depends on.
    pub deps: Vec<i64>,
}

/// What a dump file holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    PgArchive,
    PgSql,
    MysqlSql,
    MariadbSql,
    SqliteSql,
    /// A SQLite database file, by its first 16 bytes ([`SQLITE_HEADER`]).
    SqliteDatabase,
    /// SQL that no known tool's header names.
    #[default]
    Sql,
}

/// Counts of what an archive makes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub tables: u64,
    pub views: u64,
    pub routines: u64,
    pub triggers: u64,
    /// Every entry of its table of contents.
    pub entries: u64,
}

/// What [`inspect`] read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inspected {
    pub kind: Kind,
    /// Gzip, by its first bytes.
    pub compressed: bool,
    /// `PostgreSQL`, `MySQL`, `MariaDB` or `SQLite`; `None` for unknown SQL.
    pub engine: Option<&'static str>,
    /// The source server's version, as the header says it.
    pub server_version: Option<String>,
    /// The source database, when the file names it.
    pub database: Option<String>,
    /// The tool that made it (`pg_dump`, `mysqldump`, `mariadb-dump`, `sqlite3`, `dbee`) and its
    /// version.
    pub tool: Option<(String, Option<String>)>,
    /// When it was made, `YYYY-MM-DD HH:MM:SS`, when the file says.
    pub made: Option<String>,
    /// An archive's format version.
    pub archive_format: Option<ArchiveFormat>,
    /// Whether the maker's trailer is there; `None` for a file without a known trailer.
    pub complete: Option<bool>,
    /// The file holds rows only: dbee's export of rows, by its first line.
    pub data_only: bool,
    /// The file holds nothing, or white space only (gunzipped, for gzip).
    pub empty: bool,
    /// The first line of a plain file's head by which the file goes into a database it names
    /// itself ([`named_database`]).
    pub names_database: Option<NamedDatabase>,
    /// An archive's tables, `(schema, name)`, at most [`TABLES_KEPT`].
    pub tables: Option<Vec<(String, String)>>,
    pub counts: Option<Counts>,
}

/// The most characters of a line a [`NamedDatabase`] keeps.
pub const NAMED_TEXT_MAX: usize = 120;

/// A line of a plain file's head by which the file goes into a database it names itself, not
/// into the one its client is started in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedDatabase {
    /// The line's number, from 1.
    pub line: u64,
    /// The line without the white space around it, its first [`NAMED_TEXT_MAX`] characters (`…`
    /// after a cut); bytes that are not UTF-8 as U+FFFD.
    pub text: String,
    pub by: NamedBy,
}

/// What on a [`NamedDatabase`]'s line names the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedBy {
    /// `-- Current Database:`, which `mysqldump` and `mariadb-dump` write before each database of
    /// a dump made with `--databases` or `--all-databases`.
    Mark,
    /// A line whose first word is `USE`.
    Use,
    /// A line whose first two words are `CREATE DATABASE` or `CREATE SCHEMA`.
    Create,
}

/// The first line of `head` that starts, after white space, with the dump tools' mark
/// `-- Current Database:`, or whose first word is `USE`, or whose first two words are
/// `CREATE DATABASE` or `CREATE SCHEMA` (ASCII letters in either case); a UTF-8 byte order mark
/// before the first line is passed over. Lines are looked at, not statements: a line inside a
/// string or a comment that starts so counts; a `USE` after another statement on its line, a
/// statement whose words are split over lines and one that names another database's table in
/// full do not.
fn named_database(head: &[u8]) -> Option<NamedDatabase> {
    /// `s`'s first word (ASCII letters and digits, `_`, `$`, the bytes of other characters) and
    /// what follows it.
    fn split_word(s: &[u8]) -> (&[u8], &[u8]) {
        let end = s.iter().position(|&b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80)).unwrap_or(s.len());
        s.split_at_checked(end).unwrap_or((s, &[]))
    }
    let is = |word: &[u8], of: &str| word.eq_ignore_ascii_case(of.as_bytes());
    let head = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    head.split(|&b| b == b'\n').zip(1u64..).find_map(|(line, number)| {
        let line = line.trim_ascii();
        let (first, rest) = split_word(line);
        let (second, _) = split_word(rest.trim_ascii_start());
        let by = if line.starts_with(b"-- Current Database:") {
            NamedBy::Mark
        } else if is(first, "USE") {
            NamedBy::Use
        } else if is(first, "CREATE") && (is(second, "DATABASE") || is(second, "SCHEMA")) {
            NamedBy::Create
        } else {
            return None;
        };
        let text = String::from_utf8_lossy(line);
        let text = match text.char_indices().nth(NAMED_TEXT_MAX) {
            Some((at, _)) => format!("{}…", text.get(..at).unwrap_or_default()),
            None => text.into_owned(),
        };
        Some(NamedDatabase { line: number, text, by })
    })
}

impl Inspected {
    /// Whose last line marks this file complete.
    fn maker(&self) -> Option<Maker> {
        match self.kind {
            Kind::PgSql => Some(Maker::PgDump),
            Kind::MysqlSql | Kind::MariadbSql => Some(Maker::MysqlDump),
            Kind::SqliteSql => Some(Maker::Sqlite3Shell),
            Kind::Sql if self.tool.as_ref().is_some_and(|(t, _)| t == "dbee") => Some(Maker::DbeeRows),
            Kind::PgArchive | Kind::SqliteDatabase | Kind::Sql => None,
        }
    }

    /// The source server's major version, when its version is known.
    pub fn server_major(&self) -> Option<u32> {
        let v = self.server_version.as_deref()?;
        v.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    }
}

/// The tool that made a dump file, by its last line: each tool ends a finished dump with its own
/// last line, and a file cut short (a full disk, a killed tool, a partial copy) lacks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Maker {
    /// `pg_dump` plain SQL, and `pg_restore -f -`: `-- PostgreSQL database dump complete`, then
    /// comment lines and, from 17.6 on, `\unrestrict <key>`.
    PgDump,
    /// `mysqldump` and `mariadb-dump`: `-- Dump completed` (with the date unless
    /// `--skip-dump-date`).
    MysqlDump,
    /// The sqlite3 shell's `.dump`: `COMMIT;`.
    Sqlite3Shell,
    /// dbee's own SQL file of rows (`-- dbee rows export (<engine>)` first):
    /// `-- dbee rows export complete`.
    DbeeRows,
}

/// How many of a file's last bytes [`complete`] needs.
const TAIL: usize = 4096;

/// Whether `tail`, a file's last bytes (at most [`TAIL`] are read), ends as a complete dump of
/// `maker` does: its last line that is not blank, a comment marker (`--`) or a psql
/// `\unrestrict` line is the tool's own.
fn complete(maker: Maker, tail: &[u8]) -> bool {
    let from = tail.len().saturating_sub(TAIL);
    let tail = tail.get(from..).unwrap_or(&[]);
    let text = String::from_utf8_lossy(tail);
    let mut lines = text.lines().map(|l| l.trim_end_matches('\r').trim_end()).rev().filter(|l| !l.is_empty());
    match maker {
        Maker::PgDump => lines.find(|l| *l != "--" && !l.starts_with("\\unrestrict ")).is_some_and(|l| l == "-- PostgreSQL database dump complete"),
        Maker::MysqlDump => lines.next().is_some_and(|l| l == "-- Dump completed" || l.starts_with("-- Dump completed on ")),
        Maker::Sqlite3Shell => lines.next() == Some("COMMIT;"),
        Maker::DbeeRows => lines.next() == FILE_END.strip_suffix('\n'),
    }
}

/// The table of contents of the custom-format archive at `path`, every entry in the archive's
/// order; `None` when it cannot be read whole (another format, an older or damaged archive, more
/// than [`TOC_ENTRIES_KEPT`] entries). An error is the file's own.
pub fn toc(path: &Path) -> Result<Option<Vec<TocEntry>>, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    Ok(toc_in(&mut BufReader::new(f)))
}

/// [`toc`] of the archive `r` reads.
fn toc_in(r: &mut impl Read) -> Option<Vec<TocEntry>> {
    toc_limited(r, TOC_DEPS_KEPT)
}

/// [`toc_in`], kept while all its entries together hold at most `deps_max` dependencies.
fn toc_limited(r: &mut impl Read, deps_max: u64) -> Option<Vec<TocEntry>> {
    let mut facts = Inspected::default();
    let mut a = Archive { r, int_size: 4, off_size: 8, version: (0, 0), entries: Some(Vec::new()), deps_kept: 0, deps_max };
    let read = a.read(&mut facts);
    read.and(a.entries)
}

/// Reads the file at `path`. An error is the file's own (it cannot be opened or read).
pub fn inspect(path: &Path) -> Result<Inspected, String> {
    inspect_until(path, &AtomicBool::new(false))
}

/// [`inspect`], ending with an error at the next piece read once `quit` is set.
pub fn inspect_until(path: &Path, quit: &AtomicBool) -> Result<Inspected, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    inspect_reader_until(BufReader::new(f), quit)
}

/// Reads a file's bytes from `r`, as [`inspect`] does.
pub fn inspect_reader(r: impl Read) -> Result<Inspected, String> {
    inspect_reader_until(r, &AtomicBool::new(false))
}

fn inspect_reader_until(mut r: impl Read, quit: &AtomicBool) -> Result<Inspected, String> {
    let mut magic = [0u8; 2];
    let n = read_full(&mut r, &mut magic).map_err(|e| e.to_string())?;
    let magic = magic.get(..n).unwrap_or(&[]).to_vec();
    let start = std::io::Cursor::new(magic.clone()).chain(r);
    if is_gzip(&magic) {
        let mut facts = read_plain_or_archive(flate2::read::MultiGzDecoder::new(start), quit)?;
        facts.compressed = true;
        Ok(facts)
    } else {
        read_plain_or_archive(start, quit)
    }
}

fn read_plain_or_archive(mut r: impl Read, quit: &AtomicBool) -> Result<Inspected, String> {
    let mut head = vec![0u8; HEAD];
    let mut cut = false;
    // A gzip stream that ends early: what came before it is all there is.
    let mut n = 0;
    while n < head.len() {
        match r.read(head.get_mut(n..).unwrap_or(&mut [])) {
            Ok(0) => break,
            Ok(k) => n = n.saturating_add(k),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => {
                cut = true;
                break;
            }
        }
    }
    head.truncate(n);
    if head.starts_with(b"PGDMP") {
        return Ok(archive(&mut std::io::Cursor::new(head).chain(r)));
    }
    // A database file is known by its head; the rest of it is not read.
    if head.starts_with(SQLITE_HEADER) {
        return Ok(Inspected { kind: Kind::SqliteDatabase, engine: Some("SQLite"), ..Inspected::default() });
    }
    let mut facts = header(&head);
    facts.names_database = named_database(&head);
    let blank = |bytes: &[u8]| bytes.iter().all(u8::is_ascii_whitespace);
    let mut empty = blank(&head);
    let mut tail: Vec<u8> = Vec::new();
    let take = |bytes: &[u8], tail: &mut Vec<u8>| {
        tail.extend_from_slice(bytes);
        if tail.len() > TAIL.saturating_mul(2) {
            tail.drain(..tail.len().saturating_sub(TAIL));
        }
    };
    take(&head, &mut tail);
    if !cut && n == HEAD {
        let mut buf = vec![0u8; CHUNK];
        loop {
            if quit.load(Ordering::Relaxed) {
                return Err("stopped".into());
            }
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(k) => {
                    let bytes = buf.get(..k).unwrap_or(&[]);
                    empty = empty && blank(bytes);
                    take(bytes, &mut tail);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    cut = true;
                    break;
                }
            }
        }
    }
    if matches!(facts.kind, Kind::MysqlSql | Kind::MariadbSql) {
        facts.made = mysql_made(&tail);
    }
    facts.complete = facts.maker().map(|m| !cut && complete(m, &tail));
    facts.empty = empty;
    Ok(facts)
}

/// The engine named by the first line dbee's INSERT writer gives a SQL file of rows
/// ([`file_mark`]). Only that exact line, and only as a file's first line, names dbee.
fn dbee_rows(line: &str) -> Option<&'static str> {
    [("PostgreSQL", Dialect::Postgres), ("MySQL", Dialect::MySql), ("SQLite", Dialect::Sqlite)]
        .into_iter()
        .find(|(_, d)| file_mark(*d).strip_suffix('\n') == Some(line))
        .map(|(engine, _)| engine)
}

/// The line the sqlite3 shell's `.dump` writes before its usual first one when the database has
/// a virtual table: the dump then writes the table into `sqlite_schema` under
/// `PRAGMA writable_schema`.
const SQLITE_SHELL_WARNING: &str = "/* WARNING: Script requires that SQLITE_DBCONFIG_DEFENSIVE be disabled */";

/// The maker's header, from a plain file's first bytes.
fn header(head: &[u8]) -> Inspected {
    let text = String::from_utf8_lossy(head);
    let mut facts = Inspected::default();
    let mut first = true;
    let mut sqlite_pragma = false;
    let mut shell_warning = false;
    for line in text.lines().take(200) {
        let line = line.trim_end_matches('\r');
        if first && !line.trim().is_empty() {
            // The shell's warning, once, comes before the line that names the maker.
            if line == SQLITE_SHELL_WARNING && !shell_warning {
                shell_warning = true;
                continue;
            }
            first = false;
            sqlite_pragma = line == "PRAGMA foreign_keys=OFF;";
            if let Some(engine) = dbee_rows(line).filter(|_| !shell_warning) {
                facts.engine = Some(engine);
                facts.tool = Some(("dbee".into(), None));
                facts.data_only = true;
                return facts;
            }
        }
        if line == "-- PostgreSQL database dump" {
            facts.kind = Kind::PgSql;
            facts.engine = Some("PostgreSQL");
        } else if let Some(v) = line.strip_prefix("-- Dumped from database version ") {
            facts.server_version = Some(first_word(v));
        } else if let Some(v) = line.strip_prefix("-- Dumped by pg_dump version ") {
            facts.tool = Some(("pg_dump".into(), Some(first_word(v))));
        } else if let Some(rest) = line.strip_prefix("-- MySQL dump ") {
            facts.kind = Kind::MysqlSql;
            facts.engine = Some("MySQL");
            facts.tool = Some(("mysqldump".into(), distrib(rest)));
        } else if let Some(rest) = line.strip_prefix("-- MariaDB dump ") {
            facts.kind = Kind::MariadbSql;
            facts.engine = Some("MariaDB");
            facts.tool = Some(("mariadb-dump".into(), distrib(rest)));
        } else if line.starts_with("-- Host: ") {
            if let Some((_, db)) = line.split_once("Database: ") {
                let db = db.trim();
                if !db.is_empty() {
                    facts.database = Some(cut_chars(db, KEPT_TEXT));
                }
            }
        } else if let Some(v) = line.strip_prefix("-- Server version") {
            let v = v.trim();
            if !v.is_empty() {
                if v.contains("MariaDB") {
                    facts.kind = Kind::MariadbSql;
                    facts.engine = Some("MariaDB");
                }
                facts.server_version = Some(first_word(v));
            }
        } else if line == "BEGIN TRANSACTION;" && sqlite_pragma && facts.kind == Kind::Sql {
            facts.kind = Kind::SqliteSql;
            facts.engine = Some("SQLite");
            facts.tool = Some(("sqlite3".into(), None));
        }
    }
    facts
}

/// `10.13  Distrib 8.0.40, for Linux (x86_64)` → `8.0.40`; `10.19  Distrib 10.11.6-MariaDB, …` →
/// `10.11.6-MariaDB`.
fn distrib(rest: &str) -> Option<String> {
    let (_, after) = rest.split_once("Distrib ")?;
    Some(cut_chars(after.split(',').next()?.trim(), 64))
}

/// A version's first word: `18.1 (Debian 18.1-1.pgdg13+2)` → `18.1`.
fn first_word(v: &str) -> String {
    cut_chars(v.split_whitespace().next().unwrap_or(""), 64)
}

fn cut_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// The date of MySQL's and MariaDB's last line, `-- Dump completed on 2026-12-05 21:00:00`. The
/// tools pad an hour below 10 with a space (`2026-12-06  0:05:03`); the date is given with a zero.
fn mysql_made(tail: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(tail);
    let line = text.lines().rev().find(|l| l.starts_with("-- Dump completed on "))?;
    let date = line.strip_prefix("-- Dump completed on ")?.trim();
    let padded = match (date.get(..10), date.get(10..12), date.get(12..)) {
        (Some(day), Some("  "), Some(time)) => format!("{day} 0{time}"),
        _ => date.to_owned(),
    };
    let date = padded.as_str();
    let ok = date.len() == 19
        && date.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else if i == 10 {
                b == b' '
            } else if matches!(i, 13 | 16) {
                b == b':'
            } else {
                b.is_ascii_digit()
            }
        });
    ok.then(|| date.to_owned())
}

// ---- the archive ---------------------------------------------------------------------------------

/// The custom-format archive's header and table of contents. What cannot be read stays unknown:
/// a damaged or newer archive still says what it is.
fn archive(r: &mut impl Read) -> Inspected {
    let mut facts = Inspected { kind: Kind::PgArchive, engine: Some("PostgreSQL"), ..Inspected::default() };
    let mut a = Archive { r, int_size: 4, off_size: 8, version: (0, 0), entries: None, deps_kept: 0, deps_max: TOC_DEPS_KEPT };
    let _ = a.read(&mut facts);
    facts
}

struct Archive<'r, R> {
    r: &'r mut R,
    int_size: u8,
    off_size: u8,
    version: (u8, u8),
    /// The entries read, when they are kept ([`toc`]).
    entries: Option<Vec<TocEntry>>,
    /// The dependencies `entries` holds, all entries together.
    deps_kept: u64,
    /// The most dependencies `entries` may hold ([`TOC_DEPS_KEPT`]).
    deps_max: u64,
}

/// `pg_backup` formats: 1 is custom, the one whose table of contents follows its header.
const CUSTOM: u8 = 1;

impl<R: Read> Archive<'_, R> {
    fn byte(&mut self) -> Option<u8> {
        let mut b = [0u8; 1];
        read_full(self.r, &mut b).ok().filter(|n| *n == 1)?;
        Some(b[0])
    }

    /// An int: a sign byte, then `int_size` bytes, least significant first.
    fn int(&mut self) -> Option<i64> {
        let sign = self.byte()?;
        let mut v: u64 = 0;
        for i in 0..self.int_size {
            let b = u64::from(self.byte()?);
            v |= b.checked_shl(u32::from(i).saturating_mul(8)).unwrap_or(0);
        }
        let v = i64::try_from(v).ok()?;
        Some(if sign == 0 { v } else { -v })
    }

    /// A string: its length as an int (negative: none), then its bytes. Kept up to
    /// [`KEPT_TEXT`] bytes; a longer one is read past and kept as empty.
    fn string(&mut self) -> Option<Option<String>> {
        let n = self.int()?;
        let Ok(n) = u64::try_from(n) else { return Some(None) };
        if n > STRING_MAX {
            return None;
        }
        let len = usize::try_from(n).ok()?;
        if len > KEPT_TEXT {
            let skipped = std::io::copy(&mut Read::take(&mut *self.r, n), &mut std::io::sink()).ok()?;
            return (skipped == n).then_some(Some(String::new()));
        }
        let mut buf = vec![0u8; len];
        (read_full(self.r, &mut buf).ok()? == buf.len()).then_some(())?;
        Some(Some(String::from_utf8_lossy(&buf).into_owned()))
    }

    fn at_least(&self, major: u8, minor: u8) -> bool {
        self.version >= (major, minor)
    }

    fn read(&mut self, facts: &mut Inspected) -> Option<()> {
        let mut magic = [0u8; 5];
        read_full(self.r, &mut magic).ok()?;
        let major = self.byte()?;
        let minor = self.byte()?;
        let _rev = self.byte()?;
        self.version = (major, minor);
        facts.archive_format = Some(ArchiveFormat { major, minor });
        // Every format dbee reads (1.12 and newer) has these.
        if !self.at_least(1, 12) {
            return None;
        }
        self.int_size = self.byte()?;
        self.off_size = self.byte()?;
        if !(1..=8).contains(&self.int_size) || !(1..=16).contains(&self.off_size) {
            return None;
        }
        let format = self.byte()?;
        if self.at_least(1, 15) {
            self.byte()?;
        } else {
            self.int()?;
        }
        let mut tm = [0i64; 7];
        for t in &mut tm {
            *t = self.int()?;
        }
        let [sec, min, hour, mday, mon, year, _dst] = tm;
        let ok = (0..=60).contains(&sec)
            && (0..60).contains(&min)
            && (0..24).contains(&hour)
            && (1..=31).contains(&mday)
            && (0..12).contains(&mon)
            && (0..=1100).contains(&year);
        if ok {
            facts.made = Some(format!("{:04}-{:02}-{:02} {hour:02}:{min:02}:{sec:02}", year.saturating_add(1900), mon.saturating_add(1), mday));
        }
        facts.database = self.string()?.filter(|d| !d.is_empty());
        facts.server_version = self.string()?.map(|v| first_word(&v));
        let tool = self.string()?.map(|v| first_word(&v));
        facts.tool = Some(("pg_dump".into(), tool));
        if format != CUSTOM || !self.at_least(1, 14) {
            return None;
        }
        self.toc(facts)
    }

    fn toc(&mut self, facts: &mut Inspected) -> Option<()> {
        let total = u64::try_from(self.int()?).ok()?;
        if self.entries.is_some() && total > TOC_ENTRIES_KEPT {
            self.entries = None;
            return None;
        }
        let entries = total.min(TOC_MAX);
        let mut counts = Counts { entries: total, ..Counts::default() };
        let mut tables = Vec::new();
        for _ in 0..entries {
            let id = self.int()?;
            self.int()?; // had dumper
            self.string()?; // table oid
            self.string()?; // oid
            let tag = self.string()?.unwrap_or_default();
            let desc = self.string()?.unwrap_or_default();
            self.int()?; // section
            self.string()?; // definition
            self.string()?; // drop statement
            self.string()?; // copy statement
            let namespace = self.string()?.unwrap_or_default();
            self.string()?; // tablespace
            self.string()?; // table access method
            if self.at_least(1, 16) {
                self.int()?; // relkind
            }
            self.string()?; // owner
            self.string()?; // with oids
            // Dependencies, up to a string that is none.
            let mut deps = 0u32;
            let mut ids = Vec::new();
            while let Some(dep) = self.string()? {
                deps = deps.saturating_add(1);
                if deps > 1_000_000 {
                    return None;
                }
                if self.entries.is_some() {
                    self.deps_kept = self.deps_kept.saturating_add(1);
                    if self.deps_kept > self.deps_max {
                        return None;
                    }
                    ids.push(dep.trim().parse::<i64>().ok()?);
                }
            }
            // Where the entry's data lies: a flag byte and the offset.
            for _ in 0..=self.off_size {
                self.byte()?;
            }
            if let Some(kept) = self.entries.as_mut() {
                kept.push(TocEntry { id, desc: desc.clone(), namespace: namespace.clone(), tag: tag.clone(), deps: ids });
            }
            match desc.as_str() {
                "TABLE" => {
                    counts.tables = counts.tables.saturating_add(1);
                    if tables.len() < TABLES_KEPT {
                        tables.push((namespace, tag));
                    }
                }
                "VIEW" | "MATERIALIZED VIEW" => counts.views = counts.views.saturating_add(1),
                "FUNCTION" | "PROCEDURE" | "AGGREGATE" => counts.routines = counts.routines.saturating_add(1),
                "TRIGGER" | "EVENT TRIGGER" => counts.triggers = counts.triggers.saturating_add(1),
                _ => {}
            }
        }
        facts.tables = Some(tables);
        facts.counts = Some(counts);
        Some(())
    }
}

/// Whether a file's first bytes are gzip's.
pub fn is_gzip(head: &[u8]) -> bool {
    head.starts_with(&[0x1f, 0x8b])
}

pub(crate) fn read_full(r: &mut (impl Read + ?Sized), buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(buf.get_mut(n..).unwrap_or(&mut [])) {
            Ok(0) => break,
            Ok(k) => n = n.saturating_add(k),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

// ---- the name a new database gets --------------------------------------------------------------

/// The name NEW DATABASE proposes: the file's database and the day it was made
/// (`shop_2026_12_04`), else the file's name without its extensions, else `imported`; lower case,
/// every character that is not a letter or a digit made `_`; cut to `max_bytes` on a character
/// boundary; and when `taken` holds it, `_2`, `_3`, … appended (inside the limit).
pub fn suggested_name(database: Option<&str>, made: Option<&str>, file_stem: Option<&str>, taken: &[String], max_bytes: usize) -> String {
    let day = made.and_then(|m| m.get(..10)).filter(|d| d.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
    let raw = match (database.filter(|d| !d.is_empty()), day) {
        (Some(db), Some(day)) => format!("{db}_{day}"),
        (Some(db), None) => db.to_owned(),
        (None, _) => file_stem.map(stem).filter(|s| !s.is_empty()).unwrap_or_else(|| "imported".into()),
    };
    let mut base = String::new();
    for c in raw.chars() {
        if c.is_alphanumeric() {
            base.extend(c.to_lowercase());
        } else {
            base.push('_');
        }
    }
    let fit = |s: &str, room: usize| -> String {
        let mut out = String::new();
        for c in s.chars() {
            if out.len().saturating_add(c.len_utf8()) > room {
                break;
            }
            out.push(c);
        }
        out
    };
    let first = fit(&base, max_bytes);
    if !taken.contains(&first) {
        return first;
    }
    for n in 2u32..=100_000 {
        let suffix = format!("_{n}");
        let name = format!("{}{suffix}", fit(&base, max_bytes.saturating_sub(suffix.len())));
        if !taken.contains(&name) {
            return name;
        }
    }
    first
}

/// A file name without its dump extensions: `shop.sql.gz` → `shop`.
fn stem(name: &str) -> String {
    let mut s = name;
    for ext in [".gz", ".sql", ".dump", ".backup", ".pgdump"] {
        if let Some(rest) = s.strip_suffix(ext) {
            s = rest;
        }
    }
    s.to_owned()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use proptest::prelude::*;

    use super::*;

    const PG_HEAD: &str = "--\n-- PostgreSQL database dump\n--\n\n-- Dumped from database version 18.1 (Debian 18.1-1.pgdg13+2)\n-- Dumped by pg_dump version 18.1\n\nSET statement_timeout = 0;\n";
    const PG_END: &str = "\n--\n-- PostgreSQL database dump complete\n--\n\n";

    fn read(bytes: &[u8]) -> Inspected {
        inspect_reader(bytes).unwrap()
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    /// A file of no bytes or of white space only is empty, gzipped too; a byte of anything else
    /// anywhere, past the head too, makes it not empty.
    #[test]
    fn a_file_of_nothing_or_white_space_is_empty() {
        for bytes in [b"".to_vec(), b" \n\t\r\n\n".to_vec(), gzip(b"\n\n"), gzip(b""), b"\n".repeat(HEAD + 10)] {
            assert!(read(&bytes).empty, "{bytes:?}");
        }
        let mut late = b"\n".repeat(HEAD + 10);
        late.push(b';');
        for bytes in [b"-- x\n".to_vec(), b" ;".to_vec(), gzip(b"\nSELECT 1;\n"), late] {
            assert!(!read(&bytes).empty, "{:?}", bytes.get(..20));
        }
    }

    /// The head of a dump `mariadb-dump` 13.0 made with `--databases shop`, to its first table.
    const MARIA_DATABASES: &str = "/*M!999999\\- enable the sandbox mode */ \n-- MariaDB dump 10.20-13.0.2-MariaDB, for debian-linux-gnu (x86_64)\n--\n\
        -- Host: 127.0.0.1    Database: shop\n-- ------------------------------------------------------\n-- Server version\t13.0.2-MariaDB-ubu2604\n\n\
        /*!40101 SET NAMES utf8mb4 */;\n\n--\n-- Current Database: `shop`\n--\n\n\
        CREATE DATABASE /*!32312 IF NOT EXISTS*/ `shop` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_uca1400_ai_ci */;\n\nUSE `shop`;\n\n\
        --\n-- Table structure for table `t`\n--\n";

    /// The first line of the head that makes the file go into a database it names: the dump
    /// tools' mark (`--databases`, also with `--no-create-db`, gzipped too), a `CREATE DATABASE`
    /// or `CREATE SCHEMA` (a dump without comments), a `USE` (any case, after white space, after
    /// a byte order mark, with a CRLF end, without a space before the name), by its number and
    /// its text, cut to [`NAMED_TEXT_MAX`] characters.
    #[test]
    fn the_first_head_line_that_names_a_database_of_the_file_s_own() {
        let mark = "-- Current Database: `shop`";
        let no_create = MARIA_DATABASES.replace(
            "CREATE DATABASE /*!32312 IF NOT EXISTS*/ `shop` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_uca1400_ai_ci */;\n",
            "",
        );
        let compact = "\nCREATE DATABASE /*!32312 IF NOT EXISTS*/ `shop` /*!40100 DEFAULT CHARACTER SET utf8mb4 */;\n\nUSE `shop`;\n";
        let late = [b"SELECT 1;\n".repeat(3000), b"Use x;\n".to_vec()].concat();
        let cases: Vec<(Vec<u8>, u64, NamedBy, &str)> = vec![
            (MARIA_DATABASES.as_bytes().to_vec(), 11, NamedBy::Mark, mark),
            (gzip(MARIA_DATABASES.as_bytes()), 11, NamedBy::Mark, mark),
            (no_create.into_bytes(), 11, NamedBy::Mark, mark),
            (compact.as_bytes().to_vec(), 2, NamedBy::Create, compact.lines().nth(1).unwrap()),
            (b"SELECT 1;\ncreate\tschema IF NOT EXISTS s;\n".to_vec(), 2, NamedBy::Create, "create\tschema IF NOT EXISTS s;"),
            (b"CREATE TABLE a (i int);\n\t  use shop;\r\nCREATE TABLE b (i int);\n".to_vec(), 2, NamedBy::Use, "use shop;"),
            (b"\xEF\xBB\xBFUSE`shop`;\n".to_vec(), 1, NamedBy::Use, "USE`shop`;"),
            (b"USE `\xff`;".to_vec(), 1, NamedBy::Use, "USE `\u{FFFD}`;"),
            (late, 3001, NamedBy::Use, "Use x;"),
        ];
        for (bytes, line, by, text) in cases {
            let named = read(&bytes).names_database;
            assert_eq!(
                named,
                Some(NamedDatabase { line, text: text.to_owned(), by }),
                "{:?}",
                String::from_utf8_lossy(bytes.get(..60).unwrap_or(&bytes))
            );
        }
        let long = format!("USE `{}`;\n", "x".repeat(300));
        let named = read(long.as_bytes()).names_database.unwrap();
        assert_eq!(named.text, format!("USE `{}…", "x".repeat(NAMED_TEXT_MAX - 5)));
    }

    /// Lines that only mention a database, or a word like `USE` past the start, name none; nor
    /// does a `USE` past the head, which is not read for it.
    #[test]
    fn lines_that_only_mention_a_database_name_none() {
        let past_head = format!("{}USE shop;\n", "\n".repeat(HEAD));
        for text in [
            "-- USE shop\n",
            "/* USE shop */\n",
            "INSERT INTO `use` VALUES (1);\n",
            "CREATE TABLE `database` (i int);\nCREATE TABLE t (v text);\n",
            "INSERT INTO t VALUES ('USE shop');\n",
            "INSERT INTO t VALUES\n('USE shop'),\n('CREATE DATABASE x');\n",
            "  USED int,\nuser_id int,\nCREATE DATABASES;\nCREATEDATABASE x;\n",
            "-- MySQL dump 10.13  Distrib 8.0.40, for Linux (x86_64)\n--\n-- Host: 127.0.0.1    Database: shop\n",
            past_head.as_str(),
        ] {
            assert_eq!(read(text.as_bytes()).names_database, None, "{:?}", text.get(..60.min(text.len())));
        }
    }

    #[test]
    fn header_and_trailer_of_a_plain_pg_dump() {
        let whole = format!(
            "{PG_HEAD}DROP TABLE public.t;\nCREATE TABLE public.t (a int);\nALTER TABLE public.t OWNER TO app;\nCOPY public.t (a) FROM stdin;\n1\n\\.\n{PG_END}"
        );
        let f = read(whole.as_bytes());
        assert_eq!(f.kind, Kind::PgSql);
        assert_eq!(f.engine, Some("PostgreSQL"));
        assert_eq!(f.server_version.as_deref(), Some("18.1"));
        assert_eq!(f.tool, Some(("pg_dump".into(), Some("18.1".into()))));
        assert_eq!(f.complete, Some(true));
        assert!(!f.data_only && !f.compressed, "{f:?}");

        // Its statements are not read: pg_dump's rows only are a dump like any other.
        let data = format!("{PG_HEAD}COPY public.t (a) FROM stdin;\n1\n\\.\nSELECT pg_catalog.setval('public.t_a_seq', 3, true);\n{PG_END}");
        let f = read(data.as_bytes());
        assert!(!f.data_only && f.complete == Some(true), "{f:?}");

        let cut = &whole[..whole.find("-- PostgreSQL database dump complete").unwrap()];
        assert_eq!(read(cut.as_bytes()).complete, Some(false));

        let z = read(&gzip(whole.as_bytes()));
        assert!(z.compressed && z.complete == Some(true), "{z:?}");
        // A gzip stream cut short: the file is not whole.
        let g = gzip(whole.as_bytes());
        assert_eq!(read(&g[..g.len() - 12]).complete, Some(false));
    }

    /// The first line dbee's INSERT writer gives a SQL file of rows names dbee as its maker and
    /// the engine it came from; the file is rows only. Anywhere but first, or with another word,
    /// the line is a comment like any other.
    #[test]
    fn dbee_rows_export_is_named_by_its_first_line() {
        let rows = |head: &str, body: &str| read(format!("{head}{body}").as_bytes());
        let pg = "INSERT INTO \"orders\" (\"id\", \"note\") VALUES\n  (CAST('1' AS integer), CAST('a' AS text));\n";
        let f = rows("-- dbee rows export (PostgreSQL)\n", pg);
        assert_eq!((f.kind, f.engine, f.tool.clone()), (Kind::Sql, Some("PostgreSQL"), Some(("dbee".into(), None))), "{f:?}");
        assert!(f.data_only && f.complete == Some(false), "without its last line it is not complete: {f:?}");
        let f = rows("-- dbee rows export (PostgreSQL)\n", &format!("{pg}-- dbee rows export complete\n"));
        assert_eq!((f.complete, f.maker()), (Some(true), Some(Maker::DbeeRows)), "{f:?}");
        let my = "SET time_zone = '+00:00';\nINSERT INTO `my``t` (`id`, `n`) VALUES\n  (1, 'it''s \\\\ x');\n";
        let f = rows("-- dbee rows export (MySQL)\n", my);
        assert_eq!((f.kind, f.engine, f.tool.clone()), (Kind::Sql, Some("MySQL"), Some(("dbee".into(), None))), "{f:?}");
        assert!(f.data_only, "{f:?}");
        let f = rows("-- dbee rows export (SQLite)\r\n", "INSERT INTO \"t\" (\"a\") VALUES\n  (X'00FF');\n");
        assert_eq!((f.engine, f.tool.clone()), (Some("SQLite"), Some(("dbee".into(), None))), "{f:?}");
        for not_ours in [
            "-- dbee rows export (Oracle)\n",
            "-- dbee rows export (PostgreSQL) \n",
            "\n-- x\n-- dbee rows export (PostgreSQL)\n",
            "-- dbee rows export\n",
        ] {
            let f = rows(not_ours, pg);
            assert_eq!((f.kind, f.engine, f.tool.clone()), (Kind::Sql, None, None), "{not_ours:?}: {f:?}");
        }
        // Not in a known dump's header either.
        let f = read(format!("{PG_HEAD}-- dbee rows export (MySQL)\nCREATE TABLE public.t (a int);\n{PG_END}").as_bytes());
        assert_eq!((f.kind, f.engine, f.tool.clone()), (Kind::PgSql, Some("PostgreSQL"), Some(("pg_dump".into(), Some("18.1".into())))), "{f:?}");
    }

    #[test]
    fn mysql_mariadb_sqlite_and_unknown_headers() {
        let my = "-- MySQL dump 10.13  Distrib 8.0.40, for Linux (x86_64)\n--\n-- Host: 127.0.0.1    Database: shop\n-- ------------------------------------------------------\n-- Server version\t8.0.40\n\nDROP TABLE IF EXISTS `t`;\nCREATE TABLE `t` (a int);\nINSERT INTO `t` VALUES (1);\n\n-- Dump completed on 2026-12-04 21:00:07\n";
        let f = read(my.as_bytes());
        assert_eq!((f.kind, f.engine), (Kind::MysqlSql, Some("MySQL")));
        assert_eq!(f.database.as_deref(), Some("shop"));
        assert_eq!(f.server_version.as_deref(), Some("8.0.40"));
        assert_eq!(f.tool, Some(("mysqldump".into(), Some("8.0.40".into()))));
        assert_eq!(f.made.as_deref(), Some("2026-12-04 21:00:07"));
        assert_eq!(f.complete, Some(true));
        assert!(!f.data_only);

        let maria = my
            .replace("-- MySQL dump 10.13  Distrib 8.0.40,", "-- MariaDB dump 10.19  Distrib 11.4.4-MariaDB,")
            .replace("8.0.40\n", "11.4.4-MariaDB-ubu2404\n");
        let f = read(maria.as_bytes());
        assert_eq!((f.kind, f.engine), (Kind::MariadbSql, Some("MariaDB")));
        assert_eq!(f.tool, Some(("mariadb-dump".into(), Some("11.4.4-MariaDB".into()))));
        // MySQL's tool against a MariaDB server: the server names the engine.
        let mixed = my.replace("8.0.40\n", "11.4.4-MariaDB\n");
        assert_eq!(read(mixed.as_bytes()).kind, Kind::MariadbSql);

        let shell = "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE TABLE t(a);\nINSERT INTO t VALUES(1);\nCOMMIT;\n";
        let f = read(shell.as_bytes());
        assert_eq!((f.kind, f.tool.clone()), (Kind::SqliteSql, Some(("sqlite3".into(), None))));
        assert_eq!(f.complete, Some(true));
        assert_eq!(f.maker(), Some(Maker::Sqlite3Shell));
        assert_eq!(read(&shell.as_bytes()[..shell.len() - 8]).complete, Some(false));

        let f = read(b"CREATE TABLE t (a int);\n");
        assert_eq!((f.kind, f.engine, f.complete), (Kind::Sql, None, None));
        assert_eq!(read(b"").kind, Kind::Sql);
    }

    /// The sqlite3 shell's `.dump` of a database with a virtual table (an FTS5 table here), as
    /// sqlite3 3.46 writes it: a warning comment before the shell's usual first line.
    #[test]
    fn sqlite_shell_dump_of_a_virtual_table_is_the_shells() {
        let warning = "/* WARNING: Script requires that SQLITE_DBCONFIG_DEFENSIVE be disabled */\n";
        let rest = "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nPRAGMA writable_schema=ON;\n\
            INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql)VALUES('table','ft','ft',0,'CREATE VIRTUAL TABLE ft USING fts5(body)');\n\
            CREATE TABLE IF NOT EXISTS 'ft_data'(id INTEGER PRIMARY KEY, block BLOB);\nINSERT INTO ft_data VALUES(1,X'0101');\n\
            CREATE TABLE IF NOT EXISTS 'ft_config'(k PRIMARY KEY, v) WITHOUT ROWID;\nINSERT INTO ft_config VALUES('version',4);\n\
            PRAGMA writable_schema=OFF;\nCOMMIT;\n";
        let f = read(format!("{warning}{rest}").as_bytes());
        assert_eq!((f.kind, f.tool.clone(), f.complete), (Kind::SqliteSql, Some(("sqlite3".into(), None)), Some(true)));
        assert_eq!(f.maker(), Some(Maker::Sqlite3Shell));
        // Only that comment, once, and only before the shell's own first line: a file of no known
        // tool stays one.
        for other in [
            format!("{warning}CREATE TABLE t(a);\nINSERT INTO t VALUES(1);\nCOMMIT;\n"),
            format!("/* made by hand */\n{rest}"),
            format!("{warning}{warning}{rest}"),
            format!("{warning}-- dbee rows export (SQLite)\nINSERT INTO t VALUES (1);\n"),
        ] {
            let f = read(other.as_bytes());
            assert_eq!((f.kind, f.tool.clone()), (Kind::Sql, None), "{other}");
        }
    }

    #[test]
    fn mysql_made_reads_an_hour_padded_with_a_space() {
        assert_eq!(mysql_made(b"\n-- Dump completed on 2026-12-06  0:05:03\n").as_deref(), Some("2026-12-06 00:05:03"));
        assert_eq!(mysql_made(b"\n-- Dump completed on 2026-12-05 21:00:07\n").as_deref(), Some("2026-12-05 21:00:07"));
        assert_eq!(mysql_made(b"\n-- Dump completed on 2026-12-06  x:05:03\n"), None);
    }

    /// A SQLite database file is known by its first 16 bytes: no maker, no trailer.
    #[test]
    fn a_sqlite_database_file_is_known_by_its_head() {
        let mut db = SQLITE_HEADER.to_vec();
        db.extend_from_slice(&[0u8; 4080]);
        let f = read(&db);
        assert_eq!((f.kind, f.engine, f.complete, f.tool.clone(), f.maker()), (Kind::SqliteDatabase, Some("SQLite"), None, None, None), "{f:?}");
        let f = read(&gzip(&db));
        assert_eq!((f.kind, f.compressed), (Kind::SqliteDatabase, true), "{f:?}");
        let f = read(b"SQLite format 3 is not a database\n");
        assert_eq!(f.kind, Kind::Sql, "{f:?}");
    }

    #[test]
    fn suggested_name_rules() {
        let none: [String; 0] = [];
        assert_eq!(suggested_name(Some("Shop-DB"), Some("2026-12-04 21:00:07"), None, &none, 63), "shop_db_2026_12_04");
        assert_eq!(suggested_name(Some("shop"), None, Some("x.sql"), &none, 63), "shop");
        assert_eq!(suggested_name(None, None, Some("Nightly Backup.sql.gz"), &none, 63), "nightly_backup");
        assert_eq!(suggested_name(None, None, None, &none, 63), "imported");
        let taken = ["shop_2026_12_04".to_owned(), "shop_2026_12_04_2".to_owned()];
        assert_eq!(suggested_name(Some("shop"), Some("2026-12-04 00:00:00"), None, &taken, 63), "shop_2026_12_04_3");
        // Cut to the limit on a character boundary, the suffix inside it.
        let long = "é".repeat(40);
        let name = suggested_name(Some(&long), None, None, &none, 63);
        assert_eq!(name, "é".repeat(31));
        assert!(name.len() <= 63);
        let name = suggested_name(Some(&long), None, None, std::slice::from_ref(&name), 63);
        assert_eq!(name, format!("{}_2", "é".repeat(30)));
        assert!(name.len() <= 63);
    }

    /// A custom-format archive (format 1.14) whose table of contents holds `entries`, each
    /// `(id, desc, tag, deps)` in schema `sc`.
    fn archive_of(entries: &[(i64, &str, &str, &[i64])]) -> Vec<u8> {
        let mut b = b"PGDMP\x01\x0e\x00\x04\x08\x01".to_vec();
        let int = |b: &mut Vec<u8>, v: i64| {
            b.push(u8::from(v < 0));
            b.extend_from_slice(&u32::try_from(v.unsigned_abs()).unwrap().to_le_bytes());
        };
        let string = |b: &mut Vec<u8>, s: Option<&str>| match s {
            Some(s) => {
                int(b, i64::try_from(s.len()).unwrap());
                b.extend_from_slice(s.as_bytes());
            }
            None => int(b, -1),
        };
        int(&mut b, 0); // compression
        for t in [0, 0, 12, 6, 11, 126, 0] {
            int(&mut b, t);
        }
        for s in ["shop", "18.1", "18.1"] {
            string(&mut b, Some(s));
        }
        int(&mut b, i64::try_from(entries.len()).unwrap());
        for (id, desc, tag, deps) in entries {
            int(&mut b, *id);
            int(&mut b, 1);
            string(&mut b, Some("0"));
            string(&mut b, Some("0"));
            string(&mut b, Some(tag));
            string(&mut b, Some(desc));
            int(&mut b, 2);
            for _ in 0..3 {
                string(&mut b, Some(""));
            }
            string(&mut b, Some("sc"));
            string(&mut b, None);
            string(&mut b, None);
            string(&mut b, Some("app"));
            string(&mut b, Some("false"));
            for d in *deps {
                string(&mut b, Some(&d.to_string()));
            }
            string(&mut b, None);
            b.extend_from_slice(&[0u8; 9]);
        }
        b
    }

    /// A table of contents is kept while its dependencies, all entries together, are at most the
    /// limit given; one more and it is not listed.
    #[test]
    fn a_table_of_contents_past_its_dependency_limit_is_not_listed() {
        let bytes = archive_of(&[(1, "SCHEMA", "sc", &[]), (2, "TABLE", "t", &[1]), (3, "INDEX", "t_i", &[1, 2]), (4, "TABLE DATA", "t", &[2])]);
        let kept = toc_limited(&mut bytes.as_slice(), 4).expect("listed at its limit");
        assert_eq!(kept.iter().map(|e| (e.id, e.deps.clone())).collect::<Vec<_>>(), [(1, vec![]), (2, vec![1]), (3, vec![1, 2]), (4, vec![2])]);
        assert_eq!(kept[2].desc, "INDEX");
        assert_eq!(toc_limited(&mut bytes.as_slice(), 3), None);
        assert_eq!(toc_in(&mut bytes.as_slice()).map(|t| t.len()), Some(4));
    }

    #[test]
    fn a_cut_file_is_incomplete_for_every_maker() {
        // Each file, and where its last line starts.
        let whole: [(Maker, &[u8], &str); 4] = [
            (
                Maker::DbeeRows,
                b"-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"a\") VALUES\n  (1);\n-- dbee rows export complete\n",
                "-- dbee rows export complete",
            ),
            (Maker::PgDump, b"COPY t FROM stdin;\n1\n\\.\n\n\n--\n-- PostgreSQL database dump complete\n--\n\n\\unrestrict abc\n\n", "-- PostgreSQL"),
            (Maker::MysqlDump, b"UNLOCK TABLES;\n/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;\n\n-- Dump completed on 2026-12-05 20:00:00\n", "-- Dump"),
            (Maker::Sqlite3Shell, b"INSERT INTO t VALUES(1);\r\nCOMMIT;\r\n", "COMMIT"),
        ];
        for (maker, file, last) in whole {
            assert!(complete(maker, file), "{maker:?}");
            let text = String::from_utf8_lossy(file);
            let at = text.rfind(last).unwrap();
            for end in 0..at + last.len() {
                assert!(!complete(maker, &file[..end]), "{maker:?} cut at {end}");
            }
        }
    }

    #[test]
    fn another_makers_last_line_is_not_complete() {
        assert!(!complete(Maker::PgDump, b"-- Dump completed on 2026-12-05\n"));
        assert!(!complete(Maker::MysqlDump, b"--\n-- PostgreSQL database dump complete\n--\n"));
        assert!(!complete(Maker::Sqlite3Shell, b"-- dbee rows export complete\n"));
        // The last line followed by more SQL is a file that went on.
        assert!(!complete(Maker::PgDump, b"-- PostgreSQL database dump complete\nDROP TABLE t;\n"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]
        /// Any bytes after an archive's magic: the table of contents is read or not, nothing panics.
        #[test]
        fn a_hostile_table_of_contents_never_panics(rest in proptest::collection::vec(any::<u8>(), 0..2000)) {
            let mut bytes = b"PGDMP".to_vec();
            bytes.extend(rest);
            let _ = toc_in(&mut bytes.as_slice());
        }

        /// Any bytes at a file's start and end: the read ends, nothing panics.
        #[test]
        fn hostile_head_and_tail_never_panic(head in proptest::collection::vec(any::<u8>(), 0..600), tail in proptest::collection::vec(any::<u8>(), 0..300), archive in any::<bool>(), gz in any::<bool>()) {
            let mut bytes = if archive { b"PGDMP\x01\x10\x00\x04\x08\x01".to_vec() } else { PG_HEAD.as_bytes().to_vec() };
            bytes.extend_from_slice(&head);
            bytes.extend_from_slice(&tail);
            let bytes = if gz { gzip(&bytes) } else { bytes };
            let _ = inspect_reader(bytes.as_slice());
        }
    }
}
