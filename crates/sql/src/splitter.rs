//! The statements of a dump file, from its bytes in chunks: what an import runs, one
//! statement per protocol message, through dbee's own driver.
//!
//! The statement scan is the lexer's ([`crate::lexer`]), restarted at each statement's end, so
//! that how the bytes arrive never changes the statements: a chunk may end anywhere, inside a
//! character, a quote, a dollar-quote tag, a comment or a `\r\n`.
//!
//! - **Bytes.** A MySQL file holds raw bytes inside string literals when made without
//!   `--hex-blob`. The lexer reads a copy of the text in which every byte at or above 0x80 is a
//!   `q`: the lexer reads such bytes as an identifier's, so the tokens are the same, and no word
//!   the statement scan compares with holds a `q`. A Postgres or SQLite statement that is not
//!   UTF-8 is refused ([`SplitError::Encoding`]).
//! - **The reading comes from the server.** MySQL's `NO_BACKSLASH_ESCAPES` and `ANSI_QUOTES` are
//!   the caller's to set ([`Splitter::set_reading`]) after each statement, from what the server
//!   reports; the splitter never guesses them from the file. Nothing after the statement handed
//!   out last is lexed with the old reading.
//! - **Client commands** the import interprets itself: MySQL's `DELIMITER`; a line a client reads
//!   as its own command is a [`Piece::Line`] (psql's and mysql's `\…`, mariadb-dump's
//!   `/*M!999999\- …*/`, the sqlite3 shell's `.…`), for the dump filter to drop or refuse.
//! - **COPY.** After a Postgres `COPY … FROM stdin;` the lines up to one that is exactly `\.`
//!   followed by `\n` or `\r\n` are data ([`Piece::CopyData`]), never lexed.
//! - **Bounds.** Memory is bounded by the longest statement, line command or COPY line, each at
//!   most [`Splitter::CAP`]; more is an error, not an allocation.

use crate::Dialect;
use crate::lexer::{BODY_TOKENS, Reading, STATEMENT_TOKENS, Scan, ScanFrom, Token, TokenKind, code, scan_one, tokenize_with};
use crate::refusal::unquoted;

/// A piece of a dump file, in file order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    /// A statement, without its terminator, leading comments or trailing whitespace.
    Statement(Statement),
    /// A line at a statement's start that a client reads as its own command (`\restrict …`,
    /// `\connect …`, `/*M!999999\- enable the sandbox mode */`, `.headers on`), its line break
    /// excluded. Never SQL: the dump filter drops or refuses it.
    Line(Line),
    /// Whole lines of a `COPY … FROM stdin` (each with its line break), as many as arrived: for
    /// `copy_in`, as they are. The end marker is never part of them.
    CopyData { data: Vec<u8>, offset: u64 },
    /// The `\.` line that ends the COPY data: the `copy_in` is complete.
    CopyEnd { line: u64, offset: u64 },
}

/// One statement, as the server will get it, and what the dump filter reads first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    /// The bytes from its first significant token to its last (comments inside kept).
    pub text: Vec<u8>,
    /// The line it starts on, from 1.
    pub line: u64,
    /// Its first byte's offset in the file.
    pub offset: u64,
    /// The keywords it starts with (executable comment marks skipped), upper case, at most
    /// [`KEYWORDS`]: `["CREATE", "TABLE"]`, `["SET"]`, `["INSERT", "INTO"]`.
    pub keywords: Vec<String>,
    /// Every dotted name outside strings and comments, in order (`public.t`, `` `db`.`t` ``,
    /// `a.b.c`), executable comments' included. At most [`NAMES`].
    pub names: Vec<Name>,
    /// A `;` outside strings and comments that did not end it: inside a body (`BEGIN … END`),
    /// an executable comment, or before a MySQL `DELIMITER` other than `;`. Where the server
    /// reads it as code outside a body, it refuses the statement (one statement per message).
    pub inner_semicolon: bool,
    /// A Postgres `COPY … FROM STDIN`: [`Piece::CopyData`] follow, then [`Piece::CopyEnd`].
    pub copy_from_stdin: bool,
}

/// A name as written, in parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    pub parts: Vec<NamePart>,
}

/// One part of a [`Name`]: unquoted text, with a quoted part's quotes removed and its doubled
/// quotes made single. Bytes that are not UTF-8 are U+FFFD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamePart {
    pub text: String,
    pub quoted: bool,
}

/// A client command line ([`Piece::Line`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub text: Vec<u8>,
    pub line: u64,
    pub offset: u64,
}

/// The keywords a [`Statement`] keeps.
pub const KEYWORDS: usize = 8;
/// The names a [`Statement`] keeps; more is [`SplitError::TooManyNames`].
pub const NAMES: usize = 65_536;
/// The most COPY data one [`Piece::CopyData`] holds, unless a single line is longer.
const COPY_PIECE: usize = 1 << 20;
/// A statement this long or shorter is scanned again as soon as any byte arrives; a longer one
/// when its bytes have doubled, so that a long statement costs a linear number of scans.
const RESCAN: usize = 64 << 10;

/// Why the splitter stopped. After an error every call returns it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitError {
    /// A statement, a client command line or a COPY data line is longer than the cap.
    TooLong { line: u64, cap: usize },
    /// The file ends inside something.
    Cut { line: u64, what: Cut },
    /// A Postgres or SQLite statement or command line that is not UTF-8.
    Encoding { line: u64 },
    /// A NUL the server cannot take, which would cut the statement short there: any in Postgres
    /// and SQLite, one outside a string literal in MySQL.
    Nul { line: u64 },
    /// Something after `COPY … FROM stdin;` on its line.
    CopyLine { line: u64 },
    /// A `DELIMITER` that is not ASCII.
    Delimiter { line: u64 },
    /// A statement with more than [`NAMES`] dotted names.
    TooManyNames { line: u64 },
    /// A statement of more tokens than dbee checks in one statement ([`STATEMENT_TOKENS`]), or
    /// more read ahead at once than it keeps ([`BODY_TOKENS`]): `cap`, the one passed.
    TooManyTokens { line: u64, cap: usize },
    /// [`Splitter::push`] after [`Splitter::finish`].
    Finished,
}

/// What a file ends inside of ([`SplitError::Cut`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// A statement without its terminator: also one inside a string, a quoted name, a dollar
    /// quote, an executable comment or a body that never closes.
    Statement,
    /// A comment that never closes, after the last statement.
    Comment,
    /// COPY data without its `\.` line.
    CopyData,
}

impl std::fmt::Display for SplitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SplitError::TooLong { line, cap } => write!(f, "line {line}: a statement or line longer than {} MiB", cap >> 20),
            SplitError::Cut { line, what: Cut::Statement } => write!(f, "line {line}: the file ends inside this statement"),
            SplitError::Cut { line, what: Cut::Comment } => write!(f, "line {line}: the file ends inside a comment"),
            SplitError::Cut { line, what: Cut::CopyData } => write!(f, "line {line}: the file ends inside COPY data, before its \\. line"),
            SplitError::Encoding { line } => write!(f, "line {line}: the statement is not UTF-8"),
            SplitError::Nul { line } => write!(f, "line {line}: the statement holds a NUL character"),
            SplitError::CopyLine { line } => write!(f, "line {line}: text after COPY … FROM stdin; on its line"),
            SplitError::Delimiter { line } => write!(f, "line {line}: a DELIMITER that is not ASCII"),
            SplitError::TooManyNames { line } => write!(f, "line {line}: the statement names more than {NAMES} qualified names"),
            SplitError::TooManyTokens { line, cap } => {
                write!(f, "line {line}: the statement has more than {cap} words, numbers, names and signs, more than dbee checks in one statement")
            }
            SplitError::Finished => f.write_str("more bytes after the end of the file"),
        }
    }
}

impl std::error::Error for SplitError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Sql,
    /// After `COPY … FROM stdin;`: the rest of its line, then data.
    CopyHeader,
    Copy,
}

/// Splits a dump file into [`Piece`]s, incrementally.
///
/// ```text
/// loop { push(chunk)?; while let Some(p) = next_piece()? { run p; set_reading(..) } }
/// finish(); while let Some(p) = next_piece()? { … }
/// ```
///
/// Call [`Splitter::next_piece`] until it gives `None` before each [`Splitter::push`]: what was
/// pushed and not taken counts against the cap.
pub struct Splitter {
    dialect: Dialect,
    reading: Reading,
    cap: usize,
    /// The most tokens of one statement, and the most kept at once ([`STATEMENT_TOKENS`],
    /// [`BODY_TOKENS`]).
    tokens: usize,
    body_tokens: usize,
    /// The file's bytes from `offset` on; those before `start` are handed out.
    buf: Vec<u8>,
    /// `buf` with every byte at or above 0x80 a `q`: what the lexer reads.
    shadow: String,
    start: usize,
    /// The file offset of `buf[0]`.
    offset: u64,
    /// The line `buf[start]` is on.
    line: u64,
    delimiter: Option<String>,
    mode: Mode,
    finished: bool,
    /// Scan again once `buf` is this long (or at the end).
    rescan_at: usize,
    /// COPY data: no line break in `buf[start..copy_seen]`.
    copy_seen: usize,
    /// The line the COPY data starts on.
    copy_line: u64,
    failed: Option<SplitError>,
}

impl Splitter {
    /// The longest statement, client command line or COPY line.
    pub const CAP: usize = 256 << 20;

    /// A splitter reading as a fresh session of `d` does ([`Reading::of`]).
    pub fn new(d: Dialect) -> Splitter {
        Splitter {
            dialect: d,
            reading: Reading::of(d),
            cap: Splitter::CAP,
            tokens: STATEMENT_TOKENS,
            body_tokens: BODY_TOKENS,
            buf: Vec::new(),
            shadow: String::new(),
            start: 0,
            offset: 0,
            line: 1,
            delimiter: None,
            mode: Mode::Sql,
            finished: false,
            rescan_at: 0,
            copy_seen: 0,
            copy_line: 0,
            failed: None,
        }
    }

    /// The same with a lower cap (tests).
    pub fn with_cap(mut self, cap: usize) -> Splitter {
        self.cap = cap;
        self
    }

    /// The same with lower caps of tokens, for a statement and for those kept at once (tests).
    pub fn with_tokens(mut self, statement: usize, body: usize) -> Splitter {
        self.tokens = statement;
        self.body_tokens = body;
        self
    }

    /// How quotes are read from the next statement on: the session's state as the server reports
    /// it after the statement handed out last (MySQL: `NO_BACKSLASH_ESCAPES`, `ANSI_QUOTES`).
    pub fn set_reading(&mut self, reading: Reading) {
        if reading != self.reading {
            self.reading = reading;
            self.rescan_at = 0;
        }
    }

    pub fn reading(&self) -> Reading {
        self.reading
    }

    /// The bytes handed out so far, as pieces or as the space and comments between them.
    pub fn consumed(&self) -> u64 {
        self.offset.saturating_add(self.start as u64)
    }

    /// The next bytes of the file.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), SplitError> {
        if self.finished {
            return Err(SplitError::Finished);
        }
        if self.buf.len().saturating_sub(self.start).saturating_add(chunk.len()) > self.cap.saturating_mul(2) {
            return Err(self.fail(SplitError::TooLong { line: self.line, cap: self.cap }));
        }
        if self.start > 0 && self.start >= self.buf.len() / 2 {
            self.buf.drain(..self.start);
            self.shadow.drain(..self.start);
            self.offset = self.offset.saturating_add(self.start as u64);
            self.rescan_at = self.rescan_at.saturating_sub(self.start);
            self.copy_seen = self.copy_seen.saturating_sub(self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(chunk);
        self.shadow.extend(chunk.iter().map(|&b| if b < 0x80 { char::from(b) } else { 'q' }));
        Ok(())
    }

    /// The file has no more bytes.
    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// The next piece, or `None` when more bytes are needed (or, after [`Splitter::finish`], when
    /// the file is done).
    pub fn next_piece(&mut self) -> Result<Option<Piece>, SplitError> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        let got = loop {
            let step = match self.mode {
                Mode::Sql => self.sql(),
                Mode::CopyHeader => self.copy_header(),
                Mode::Copy => self.copy(),
            };
            match step {
                Ok(Some(Step::Piece(p))) => break Ok(Some(p)),
                Ok(Some(Step::Again)) => continue,
                Ok(None) => break Ok(None),
                Err(e) => break Err(e),
            }
        };
        got.map_err(|e| self.fail(e))
    }

    fn fail(&mut self, e: SplitError) -> SplitError {
        self.failed = Some(e.clone());
        e
    }

    /// Hands out the bytes up to `to`, counting their lines.
    fn advance(&mut self, to: usize) {
        let to = to.min(self.buf.len()).max(self.start);
        let lines = self.buf.get(self.start..to).map_or(0, |b| b.iter().filter(|&&c| c == b'\n').count());
        self.line = self.line.saturating_add(lines as u64);
        self.start = to;
    }

    fn at(&self, i: usize) -> u64 {
        self.offset.saturating_add(i as u64)
    }

    /// Too much is waiting for its end: the statement or line at `start` is over the cap.
    fn over_cap(&self) -> Result<(), SplitError> {
        if self.buf.len().saturating_sub(self.start) > self.cap {
            return Err(SplitError::TooLong { line: self.first_line(), cap: self.cap });
        }
        Ok(())
    }

    /// The line the statement or line at `start` starts on, past the space before it.
    fn first_line(&self) -> u64 {
        let rest = self.buf.get(self.start..).unwrap_or_default();
        let space = rest.iter().take_while(|c| c.is_ascii_whitespace()).filter(|&&c| c == b'\n').count();
        self.line.saturating_add(space as u64)
    }

    fn sql(&mut self) -> Result<Option<Step>, SplitError> {
        let more = !self.finished;
        if more && self.buf.len() < self.rescan_at {
            return Ok(None);
        }
        let d = self.dialect;
        let how = ScanFrom {
            reading: self.reading,
            delimiter: self.delimiter.as_deref(),
            more,
            client_lines: true,
            tokens: self.tokens,
            body_tokens: self.body_tokens,
        };
        let mut meta = Meta::new();
        let (buf, shadow) = (&self.buf, self.shadow.as_str());
        let scan = scan_one(d, shadow, self.start, &how, &mut |t| meta.see(buf, shadow, t));
        match scan {
            Scan::TooMany { cap } => Err(SplitError::TooManyTokens { line: self.first_line(), cap }),
            Scan::More { lead } => {
                // Whitespace and comments before the statement are handed out: kept for no cap.
                self.advance(lead);
                self.over_cap()?;
                let waiting = self.buf.len().saturating_sub(self.start);
                let next = if waiting <= RESCAN { self.buf.len().saturating_add(1) } else { self.start.saturating_add(waiting.saturating_mul(2)) };
                // Never wait past the cap: the statement may end before it.
                self.rescan_at = next.min(self.start.saturating_add(self.cap).saturating_add(1));
                Ok(None)
            }
            Scan::Empty => {
                // Only space and comments are left, and the file has ended.
                let rest = self.shadow.get(self.start..).unwrap_or_default();
                let mut probe = String::with_capacity(rest.len().saturating_add(2));
                probe.push_str(rest);
                probe.push_str("\n;");
                let open =
                    tokenize_with(d, &probe, self.reading).last().is_none_or(|t| t.kind != TokenKind::Semicolon || t.range.start + 1 != probe.len());
                if open {
                    let at = rest.find("/*").map_or(self.buf.len(), |p| self.start.saturating_add(p));
                    self.advance(at);
                    return Err(SplitError::Cut { line: self.line, what: Cut::Comment });
                }
                self.advance(self.buf.len());
                Ok(None)
            }
            Scan::Line { range, end, delimiter: Some(new) } => {
                self.advance(range.start);
                let new = match new {
                    Some(r) => {
                        let bytes = self.buf.get(r.clone()).unwrap_or_default();
                        if !bytes.is_ascii() || bytes.is_empty() {
                            return Err(SplitError::Delimiter { line: self.line });
                        }
                        Some(self.shadow.get(r).unwrap_or_default().to_owned())
                    }
                    None => None,
                };
                self.delimiter = new;
                self.advance(end);
                self.rescan_at = 0;
                Ok(Some(Step::Again))
            }
            Scan::Line { range, end, delimiter: None } => {
                self.advance(range.start);
                let text = self.buf.get(range.clone()).unwrap_or_default().to_vec();
                if d != Dialect::MySql && std::str::from_utf8(&text).is_err() {
                    return Err(SplitError::Encoding { line: self.line });
                }
                let line = Line { text, line: self.line, offset: self.at(range.start) };
                self.advance(end);
                self.rescan_at = 0;
                Ok(Some(Step::Piece(Piece::Line(line))))
            }
            Scan::Statement { range, end, terminated } => {
                self.advance(range.start);
                let line = self.line;
                if !terminated {
                    return Err(SplitError::Cut { line, what: Cut::Statement });
                }
                let text = self.buf.get(range.clone()).unwrap_or_default().to_vec();
                if d != Dialect::MySql && std::str::from_utf8(&text).is_err() {
                    return Err(SplitError::Encoding { line });
                }
                if text.contains(&0)
                    && (d != Dialect::MySql || nul_outside_literal(d, self.shadow.get(range.clone()).unwrap_or_default(), self.reading))
                {
                    return Err(SplitError::Nul { line });
                }
                if meta.too_many {
                    return Err(SplitError::TooManyNames { line });
                }
                meta.flush();
                let copy = d == Dialect::Postgres && meta.copy_from_stdin && meta.keywords.first().is_some_and(|k| k == "COPY");
                let statement = Statement {
                    text,
                    line,
                    offset: self.at(range.start),
                    keywords: meta.keywords,
                    names: meta.names,
                    inner_semicolon: meta.semicolon,
                    copy_from_stdin: copy,
                };
                self.advance(end);
                self.rescan_at = 0;
                if copy {
                    self.mode = Mode::CopyHeader;
                }
                Ok(Some(Step::Piece(Piece::Statement(statement))))
            }
        }
    }

    /// The rest of the `COPY … FROM stdin;` line: nothing but spaces.
    fn copy_header(&mut self) -> Result<Option<Step>, SplitError> {
        let rest = self.buf.get(self.start..).unwrap_or_default();
        let Some(p) = rest.iter().position(|&c| c == b'\n') else {
            if self.finished {
                return Err(SplitError::Cut { line: self.line, what: Cut::CopyData });
            }
            self.over_cap()?;
            return Ok(None);
        };
        if !rest.get(..p).unwrap_or_default().iter().all(|c| matches!(c, b' ' | b'\t' | b'\r')) {
            return Err(SplitError::CopyLine { line: self.line });
        }
        self.advance(self.start.saturating_add(p).saturating_add(1));
        self.mode = Mode::Copy;
        self.copy_seen = self.start;
        self.copy_line = self.line;
        Ok(Some(Step::Again))
    }

    fn copy(&mut self) -> Result<Option<Step>, SplitError> {
        let mut at = self.start;
        loop {
            let from = at.max(self.copy_seen);
            let Some(nl) = self.buf.get(from..).and_then(|r| r.iter().position(|&c| c == b'\n')).map(|p| from.saturating_add(p)) else {
                self.copy_seen = self.buf.len();
                break;
            };
            let line = self.buf.get(at..=nl).unwrap_or_default();
            if line == b"\\.\n" || line == b"\\.\r\n" {
                if at > self.start {
                    break;
                }
                self.advance(at);
                let end = Piece::CopyEnd { line: self.line, offset: self.at(at) };
                self.advance(nl.saturating_add(1));
                self.mode = Mode::Sql;
                self.rescan_at = 0;
                return Ok(Some(Step::Piece(end)));
            }
            if nl.saturating_sub(at) >= self.cap {
                self.advance(at);
                return Err(SplitError::TooLong { line: self.line, cap: self.cap });
            }
            at = nl.saturating_add(1);
            self.copy_seen = at;
            if at.saturating_sub(self.start) >= COPY_PIECE {
                break;
            }
        }
        if at > self.start {
            let data = self.buf.get(self.start..at).unwrap_or_default().to_vec();
            let offset = self.at(self.start);
            self.advance(at);
            return Ok(Some(Step::Piece(Piece::CopyData { data, offset })));
        }
        if self.finished {
            return Err(SplitError::Cut { line: self.copy_line, what: Cut::CopyData });
        }
        self.over_cap()?;
        Ok(None)
    }
}

enum Step {
    Piece(Piece),
    /// Something was consumed without a piece: look again.
    Again,
}

/// A NUL in `sql` outside a string literal, read as `reading` says.
fn nul_outside_literal(d: Dialect, sql: &str, reading: Reading) -> bool {
    tokenize_with(d, sql, reading).iter().any(|t| t.kind != TokenKind::String && sql.get(t.range.clone()).is_some_and(|s| s.contains('\0')))
}

/// What a statement's tokens say, gathered as the scan reads them.
struct Meta {
    keywords: Vec<String>,
    /// The leading keywords are over.
    words_done: bool,
    names: Vec<Name>,
    name: Vec<NamePart>,
    dot: bool,
    too_many: bool,
    semicolon: bool,
    /// The last word was `FROM`.
    from: bool,
    copy_from_stdin: bool,
}

impl Meta {
    fn new() -> Meta {
        Meta {
            keywords: Vec::new(),
            words_done: false,
            names: Vec::new(),
            name: Vec::new(),
            dot: false,
            too_many: false,
            semicolon: false,
            from: false,
            copy_from_stdin: false,
        }
    }

    fn see(&mut self, buf: &[u8], shadow: &str, t: &Token) {
        if !code(t) {
            return;
        }
        let word = matches!(t.kind, TokenKind::Keyword | TokenKind::Ident);
        let text = shadow.get(t.range.clone()).unwrap_or_default();
        if !self.words_done {
            if t.kind == TokenKind::Keyword && self.keywords.len() < KEYWORDS {
                self.keywords.push(text.to_ascii_uppercase());
            } else {
                self.words_done = true;
            }
        }
        if t.kind == TokenKind::Semicolon {
            self.semicolon = true;
        }
        let stdin = word && text.eq_ignore_ascii_case("stdin");
        self.copy_from_stdin |= self.from && stdin;
        self.from = word && text.eq_ignore_ascii_case("from");
        if word || t.kind == TokenKind::QuotedIdent {
            let raw = buf.get(t.range.clone()).unwrap_or_default();
            let raw = String::from_utf8_lossy(raw);
            let text = if word { Some(raw.into_owned()) } else { unquoted(&raw, '\\') };
            let part = NamePart { text: text.unwrap_or_default(), quoted: !word };
            if !self.dot {
                self.flush();
            }
            self.name.push(part);
            self.dot = false;
        } else if t.kind == TokenKind::Other && text == "." && !self.name.is_empty() && !self.dot {
            self.dot = true;
        } else {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let name = std::mem::take(&mut self.name);
        self.dot = false;
        if name.len() >= 2 {
            if self.names.len() >= NAMES {
                self.too_many = true;
            } else {
                self.names.push(Name { parts: name });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const NBE: Reading = Reading { backslash_escapes: false, ansi_quotes: false };

    /// Every piece of `input` pushed in the chunks `cuts` makes (offsets into it, any order),
    /// reading as `reading`; consecutive COPY data joined, as its pieces follow the chunks.
    fn split_cut(d: Dialect, input: &[u8], reading: Reading, cuts: &[usize]) -> Result<Vec<Piece>, SplitError> {
        let mut cuts: Vec<usize> = cuts.iter().map(|&c| c.min(input.len())).collect();
        cuts.push(input.len());
        cuts.sort_unstable();
        let mut s = Splitter::new(d);
        s.set_reading(reading);
        let mut out = Vec::new();
        let mut at = 0;
        for c in cuts {
            s.push(&input[at..c])?;
            at = c;
            while let Some(p) = s.next_piece()? {
                out.push(p);
            }
        }
        s.finish();
        while let Some(p) = s.next_piece()? {
            out.push(p);
        }
        Ok(joined(out))
    }

    fn joined(pieces: Vec<Piece>) -> Vec<Piece> {
        let mut out: Vec<Piece> = Vec::new();
        for p in pieces {
            if let (Some(Piece::CopyData { data, .. }), Piece::CopyData { data: more, .. }) = (out.last_mut(), &p) {
                data.extend_from_slice(more);
                continue;
            }
            out.push(p);
        }
        out
    }

    fn split(d: Dialect, input: &[u8]) -> Result<Vec<Piece>, SplitError> {
        split_cut(d, input, Reading::of(d), &[])
    }

    /// Statement texts, lossy.
    fn texts(pieces: &[Piece]) -> Vec<String> {
        pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Statement(s) => Some(String::from_utf8_lossy(&s.text).into_owned()),
                _ => None,
            })
            .collect()
    }

    fn statement(p: &Piece) -> &Statement {
        match p {
            Piece::Statement(s) => s,
            other => panic!("not a statement: {other:?}"),
        }
    }

    fn fragments() -> impl Strategy<Value = Vec<u8>> {
        let parts: &[&[u8]] = &[
            b"select 1",
            b"x",
            b" ",
            b"\n",
            b"\r\n",
            b"\r",
            b";",
            b";;",
            b"'",
            b"\"",
            b"`",
            b"[",
            b"]",
            b"\\",
            b"$$",
            b"$a$",
            b"$",
            b"/*",
            b"*/",
            b"/*!40101 ",
            b"/*M!100100 ",
            b"--",
            b"-- ",
            b"#",
            b"E'",
            b"X'0a'",
            b"DELIMITER ;;\n",
            b"DELIMITER //\n",
            b"DELIMITER ;\n",
            b"//",
            b"CREATE TRIGGER t AFTER INSERT ON a FOR EACH ROW BEGIN ",
            b"CREATE PROCEDURE p() BEGIN ",
            b"END",
            b"IF x THEN ",
            b"END IF",
            b"CASE ",
            b"COPY t FROM stdin;\n",
            b"\\.\n",
            b"\\.\r\n",
            b"\\restrict k\n",
            b".dump\n",
            b"a.b",
            b"\"q\".\"r\"",
            "é".as_bytes(),
            b"\xff",
            b"\xc3",
            b"\x00",
            b"1e+",
            b"0x",
            b"U&'",
            b"(",
            b")",
            b",",
        ];
        proptest::collection::vec(proptest::sample::select(parts.to_vec()), 0..40).prop_map(|v| v.concat())
    }

    fn readings() -> impl Strategy<Value = (Dialect, Reading)> {
        (proptest::sample::select(Dialect::ALL.to_vec()), any::<bool>(), any::<bool>()).prop_map(|(d, b, a)| {
            let r = if d == Dialect::MySql { Reading { backslash_escapes: b, ansi_quotes: a } } else { Reading::of(d) };
            (d, r)
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

        /// Any bytes, cut into chunks anywhere: the same pieces as the whole input, and for text
        /// that is only statements, the whole-input lexer's statements.
        #[test]
        fn split_any_chunking_equals_whole_input_lexer((d, r) in readings(), input in fragments(), cuts in proptest::collection::vec(any::<usize>(), 0..8)) {
            let whole = split_cut(d, &input, r, &[]);
            let cuts: Vec<usize> = cuts.iter().map(|c| c % (input.len() + 1)).collect();
            prop_assert_eq!(&split_cut(d, &input, r, &cuts), &whole);
            if let (Ok(pieces), Ok(text)) = (&whole, std::str::from_utf8(&input))
                && pieces.iter().all(|p| matches!(p, Piece::Statement(s) if !s.copy_from_stdin))
            {
                let lexer: Vec<&str> = crate::lexer::statements_with(d, text, r).into_iter().filter_map(|x| text.get(x)).collect();
                prop_assert_eq!(texts(pieces), lexer);
            }
        }

        /// Every single cut, and one byte at a time.
        #[test]
        fn split_at_every_position((d, r) in readings(), input in fragments().prop_filter("short", |v| v.len() < 120)) {
            let whole = split_cut(d, &input, r, &[]);
            for c in 0..=input.len() {
                prop_assert_eq!(&split_cut(d, &input, r, &[c]), &whole, "cut at {}", c);
            }
            let every: Vec<usize> = (0..input.len()).collect();
            prop_assert_eq!(&split_cut(d, &input, r, &every), &whole);
        }

        #[test]
        fn never_panics_on_any_bytes((d, r) in readings(), input in proptest::collection::vec(any::<u8>(), 0..300), cuts in proptest::collection::vec(any::<usize>(), 0..8)) {
            let _ = split_cut(d, &input, r, &cuts);
        }
    }

    #[test]
    fn mysql_raw_non_utf8_inside_literals() {
        let input = b"INSERT INTO t VALUES ('\xff\xfe;\x80'),(_binary '\xc3''\\';');\nSELECT `n\xe9;`;\n";
        let pieces = split(Dialect::MySql, input).unwrap();
        assert_eq!(pieces.len(), 2, "{pieces:?}");
        assert_eq!(statement(&pieces[0]).text, &input[..input.iter().position(|&b| b == b'\n').unwrap() - 1]);
        assert_eq!(statement(&pieces[1]).text, b"SELECT `n\xe9;`");
        assert_eq!(split(Dialect::Sqlite, input), Err(SplitError::Encoding { line: 1 }));
        // PostgreSQL reads `'\xc3''\\'` as one string, and the `;` after it is inside a bracket, so
        // the statement runs on into a string the text never closes.
        assert_eq!(split(Dialect::Postgres, input), Err(SplitError::Cut { line: 1, what: Cut::Statement }));
    }

    #[test]
    fn executable_comments_read_as_code() {
        let input = "/*!40101 SET NAMES utf8mb4 */;\n/*M!100616 SET @x = 1 */;\n\
            CREATE /*!50017 DEFINER=`r`@`h`*/ /*!50003 TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN SET NEW.a = 1; SET NEW.b = 2; END */;\n\
            /*!40101 SET @a = 1; DROP TABLE keep */;\nSELECT 1 /*!, 2 */;\n";
        let pieces = split(Dialect::MySql, input.as_bytes()).unwrap();
        let t = texts(&pieces);
        assert_eq!(t.len(), 5, "{t:?}");
        assert_eq!(t[0], "/*!40101 SET NAMES utf8mb4 */");
        assert_eq!(statement(&pieces[0]).keywords[0], "SET");
        assert_eq!(statement(&pieces[1]).keywords, ["SET"]);
        assert!(t[2].ends_with("END */") && statement(&pieces[2]).inner_semicolon);
        assert_eq!(statement(&pieces[2]).keywords[0], "CREATE");
        // The `;` inside reaches the server as code in one message, which it refuses.
        assert_eq!(t[3], "/*!40101 SET @a = 1; DROP TABLE keep */");
        assert!(statement(&pieces[3]).inner_semicolon);
        assert_eq!(t[4], "SELECT 1 /*!, 2 */");
        // mariadb-dump's sandbox line is a client command, not part of the next statement.
        let sandbox = split(Dialect::MySql, b"/*M!999999\\- enable the sandbox mode */ \n-- x\n/*!40101 SET @a = 1 */;\n").unwrap();
        assert_eq!(sandbox[0], Piece::Line(Line { text: b"/*M!999999\\- enable the sandbox mode */ ".to_vec(), line: 1, offset: 0 }));
        assert_eq!(texts(&sandbox), ["/*!40101 SET @a = 1 */"]);
    }

    /// The file sets `NO_BACKSLASH_ESCAPES` through a variable; the server reports it, the
    /// executor passes it on, and the next statement is read as the server reads it.
    #[test]
    fn lexing_state_from_the_server_changes_the_next_statement() {
        let input = b"SET sql_mode = @m;\nINSERT INTO t VALUES ('\\'); USE target; DROP TABLE keep; -- ');\n";
        let mut s = Splitter::new(Dialect::MySql);
        s.push(input).unwrap();
        s.finish();
        assert_eq!(texts(&[s.next_piece().unwrap().unwrap()]), ["SET sql_mode = @m"]);
        s.set_reading(NBE);
        let mut rest = Vec::new();
        while let Some(p) = s.next_piece().unwrap() {
            rest.push(p);
        }
        assert_eq!(texts(&rest), ["INSERT INTO t VALUES ('\\')", "USE target", "DROP TABLE keep"]);
        // Without the server's word, one INSERT: the default reading.
        assert_eq!(texts(&split(Dialect::MySql, input).unwrap())[1], "INSERT INTO t VALUES ('\\'); USE target; DROP TABLE keep; -- ')");
        // ANSI_QUOTES: "…" is a name, and a backslash in it is plain.
        let ansi = b"SELECT \"a\\\"; SELECT 2; -- \";\n";
        assert_eq!(texts(&split(Dialect::MySql, ansi).unwrap()), ["SELECT \"a\\\"; SELECT 2; -- \""]);
        let read = split_cut(Dialect::MySql, ansi, Reading { backslash_escapes: true, ansi_quotes: true }, &[]).unwrap();
        assert_eq!(texts(&read), ["SELECT \"a\\\"", "SELECT 2"]);
    }

    #[test]
    fn dollar_quotes_and_comments_across_chunks() {
        let input = "CREATE FUNCTION f() RETURNS int AS $fn$ SELECT 1; $x$ ; $fn$ LANGUAGE sql;\n\
            /* a /* ; nested */ ; still */ SELECT E'\\';', $$;$$, 'it''s;';\r\n-- c;\r\nSELECT \"a;b\".\"c\";\n";
        let want =
            ["CREATE FUNCTION f() RETURNS int AS $fn$ SELECT 1; $x$ ; $fn$ LANGUAGE sql", "SELECT E'\\';', $$;$$, 'it''s;'", "SELECT \"a;b\".\"c\""];
        let every: Vec<usize> = (0..input.len()).collect();
        let pieces = split_cut(Dialect::Postgres, input.as_bytes(), Reading::of(Dialect::Postgres), &every).unwrap();
        assert_eq!(texts(&pieces), want);
        assert_eq!(statement(&pieces[2]).line, 4);
        // A chunk ending inside a dollar tag, a comment's opening, a character and a `\r\n`.
        for cut in ["$f", "/", "\r", "é"] {
            let text = "SELECT $fn$é;$fn$; /* x */ SELECT 'é';\r\nSELECT 2;";
            let at = text.find(cut).map_or(0, |p| p + 1);
            let got = split_cut(Dialect::Postgres, text.as_bytes(), Reading::of(Dialect::Postgres), &[at]).unwrap();
            assert_eq!(texts(&got), ["SELECT $fn$é;$fn$", "SELECT 'é'", "SELECT 2"], "{cut:?}");
        }
    }

    #[test]
    fn mysql_delimiter_and_sqlite_trigger_bodies() {
        let mysql = "DELIMITER ;;\n/*!50003 CREATE*/ /*!50020 DEFINER=`root`@`%`*/ /*!50003 PROCEDURE `p`()\nBEGIN\n  SELECT 1;\n  SELECT 2;\nEND */;;\nDELIMITER ;\nSELECT 3;\n";
        let pieces = split(Dialect::MySql, mysql.as_bytes()).unwrap();
        assert_eq!(texts(&pieces).len(), 2, "{pieces:?}");
        assert!(texts(&pieces)[0].ends_with("END */"));
        assert_eq!(statement(&pieces[0]).line, 2);
        assert_eq!(texts(&pieces)[1], "SELECT 3");
        assert_eq!(statement(&pieces[1]).line, 8);
        let sqlite = "CREATE TABLE a(x);\nCREATE TRIGGER t AFTER INSERT ON a BEGIN\n  UPDATE b SET n = CASE WHEN 1 THEN 1 END;\n  DELETE FROM c;\nEND;\nINSERT INTO a VALUES(1);\n";
        let pieces = split(Dialect::Sqlite, sqlite.as_bytes()).unwrap();
        assert_eq!(texts(&pieces).len(), 3, "{pieces:?}");
        assert!(texts(&pieces)[1].starts_with("CREATE TRIGGER") && texts(&pieces)[1].ends_with("END"));
        // A DELIMITER is not SQL in the other dialects, and a shell command is a line.
        assert_eq!(
            split(Dialect::Sqlite, b".mode insert\nSELECT 1;").unwrap()[0],
            Piece::Line(Line { text: b".mode insert".to_vec(), line: 1, offset: 0 })
        );
    }

    #[test]
    fn copy_data_ends_at_backslash_dot_lf_or_crlf() {
        for nl in ["\n", "\r\n"] {
            let input = format!("COPY public.t (a, b) FROM stdin;{nl}1\tx;{nl}\\.x{nl}2\t\\.{nl}'{nl}\\.{nl}SELECT 1;{nl}");
            let pieces = split(Dialect::Postgres, input.as_bytes()).unwrap();
            assert_eq!(pieces.len(), 4, "{pieces:?}");
            let copy = statement(&pieces[0]);
            assert!(copy.copy_from_stdin);
            assert_eq!(
                copy.names,
                [Name { parts: vec![NamePart { text: "public".into(), quoted: false }, NamePart { text: "t".into(), quoted: false }] }]
            );
            let Piece::CopyData { data, .. } = &pieces[1] else { panic!("{pieces:?}") };
            assert_eq!(String::from_utf8_lossy(data), format!("1\tx;{nl}\\.x{nl}2\t\\.{nl}'{nl}"));
            assert!(matches!(pieces[2], Piece::CopyEnd { line: 6, .. }), "{pieces:?}");
            assert_eq!(texts(&pieces), ["COPY public.t (a, b) FROM stdin", "SELECT 1"]);
        }
        // `\.` with anything after it on its line is data; the file ending first is a cut.
        assert_eq!(split(Dialect::Postgres, b"COPY t FROM stdin;\n\\. \n"), Err(SplitError::Cut { line: 2, what: Cut::CopyData }));
        assert_eq!(split(Dialect::Postgres, b"COPY t FROM stdin;\n\\."), Err(SplitError::Cut { line: 2, what: Cut::CopyData }));
        assert_eq!(split(Dialect::Postgres, b"COPY t FROM stdin; SELECT 1;\n\\.\n"), Err(SplitError::CopyLine { line: 1 }));
        // COPY to a file or from a program is no data mode: the filter refuses it.
        assert!(!statement(&split(Dialect::Postgres, b"COPY t FROM '/etc/passwd';").unwrap()[0]).copy_from_stdin);
    }

    #[test]
    fn statement_over_256_mib_refused() {
        assert_eq!(Splitter::CAP, 256 << 20);
        let mut s = Splitter::new(Dialect::MySql);
        s.push(b"SELECT 1;\nINSERT INTO t VALUES ('").unwrap();
        assert!(s.next_piece().unwrap().is_some());
        let chunk = vec![b'a'; 1 << 20];
        let mut pushed = 0usize;
        let err = loop {
            if let Err(e) = s.push(&chunk) {
                break e;
            }
            pushed += chunk.len();
            match s.next_piece() {
                Ok(None) => {}
                Ok(Some(p)) => panic!("{p:?}"),
                Err(e) => break e,
            }
            assert!(pushed <= Splitter::CAP + (2 << 20), "still reading after {pushed} bytes");
        };
        assert_eq!(err, SplitError::TooLong { line: 2, cap: Splitter::CAP });
        assert_eq!(s.next_piece(), Err(err));
        // A line command and a COPY line too.
        let small = |d: Dialect, input: &[u8]| {
            let mut s = Splitter::new(d).with_cap(64);
            s.push(input).and_then(|()| s.next_piece().and_then(|_| s.next_piece()))
        };
        assert!(matches!(small(Dialect::Postgres, &[b"\\restrict ".as_slice(), &[b'k'; 100]].concat()), Err(SplitError::TooLong { .. })));
        assert!(matches!(small(Dialect::Postgres, &[b"COPY t FROM stdin;\n".as_slice(), &[b'1'; 100]].concat()), Err(SplitError::TooLong { .. })));
    }

    /// A push far over the cap is refused before the buffer grows for it.
    #[test]
    fn a_push_far_over_the_cap_is_refused_before_it_allocates() {
        let mut s = Splitter::new(Dialect::Postgres).with_cap(64);
        s.push(b"SELECT 1").unwrap();
        let (len, capacity) = (s.buf.len(), s.buf.capacity());
        assert!(matches!(s.push(&[b'x'; 100_000]), Err(SplitError::TooLong { .. })));
        assert_eq!((s.buf.len(), s.buf.capacity()), (len, capacity), "nothing reserved for the refused bytes");
    }

    /// The next piece after pushing `head`, `fill` to `bytes` bytes in pieces, and `tail`, or the
    /// error that came first; and how many bytes were pushed by then.
    fn after_fill(d: Dialect, head: &[u8], fill: &[u8], bytes: usize, tail: &[u8]) -> (Result<Vec<Piece>, SplitError>, usize) {
        let mut s = Splitter::new(d);
        let mut got = Vec::new();
        let mut take = |s: &mut Splitter| -> Result<(), SplitError> {
            while let Some(p) = s.next_piece()? {
                got.push(p);
            }
            Ok(())
        };
        let chunk = fill.repeat((64 << 10) / fill.len());
        let mut pushed = 0usize;
        let mut step = || -> Result<(), SplitError> {
            s.push(head)?;
            take(&mut s)?;
            while pushed < bytes {
                s.push(&chunk)?;
                pushed += chunk.len();
                take(&mut s)?;
            }
            s.push(tail)?;
            s.finish();
            take(&mut s)
        };
        let r = step();
        (r.map(|()| got), pushed)
    }

    /// A statement of more tokens than dbee checks in one statement is refused by its line while
    /// it is read, by the time its bytes are twice the cap (the splitter looks again each time the
    /// waiting bytes double): `1,` is two tokens in two bytes.
    #[test]
    fn a_statement_of_too_many_tokens_is_refused_by_its_line() {
        for d in [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite] {
            let (got, pushed) = after_fill(d, b"SELECT 1;\n\nSELECT ", b"1,", 40 << 20, b"1;\n");
            let e = got.map(|p| p.len()).unwrap_err();
            assert!(e.to_string().starts_with("line 3: the statement has more than"), "{d:?}: {e}");
            assert!(pushed < 40 << 20, "{d:?}: read to the end ({pushed} bytes) before refusing");
        }
        // A statement of up to 16 MiB of one-byte tokens passes.
        let (got, _) = after_fill(Dialect::MySql, b"INSERT INTO t VALUES ", b"(1),", 16 << 20, b"(1);\n");
        assert_eq!(got.map(|p| p.len()), Ok(1));
    }

    /// Comments and blank lines before a statement count against no cap and are not kept: half a
    /// million comment lines in a row, before a statement, on each dialect.
    #[test]
    fn comments_before_a_statement_count_against_no_cap() {
        for d in [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite] {
            let (got, _) = after_fill(d, b"SELECT 1;\n", b"-- c\n\n", 500_000 * 6, b"CREATE TABLE t (a int);\n");
            assert_eq!(got.map(|p| p.len()), Ok(2), "{d:?}");
            // Nor against the cap of bytes: 3 MiB of comments before a statement under a 1 MiB cap.
            let mut s = Splitter::new(d).with_cap(1 << 20);
            let mut n = 0;
            let chunk = b"/* c */ -- c\n".repeat(5000);
            for _ in 0..(3 << 20) / chunk.len() {
                s.push(&chunk).unwrap();
                while s.next_piece().unwrap().is_some() {
                    n += 1;
                }
            }
            s.push(b"SELECT 1;\n").unwrap();
            s.finish();
            while s.next_piece().unwrap().is_some() {
                n += 1;
            }
            assert_eq!(n, 1, "{d:?}");
        }
    }

    /// An SQL-standard body as long as a real one (pg_dump 14 writes 250,000 statements in about
    /// 2.5 MiB) is one statement; a MySQL routine and a SQLite trigger of as many statements too.
    #[test]
    fn a_body_as_long_as_a_statement_may_be_is_one_statement() {
        let bodies: [(Dialect, &[u8], &[u8], &[u8]); 3] = [
            (
                Dialect::Postgres,
                b"CREATE FUNCTION public.f() RETURNS integer\n    LANGUAGE sql\n    BEGIN ATOMIC\n",
                b" SELECT 1;\n",
                b" SELECT 7;\nEND;\n",
            ),
            (Dialect::MySql, b"CREATE PROCEDURE p() BEGIN\n", b"  IF 1 THEN SELECT 1; END IF;\n", b"END;\n"),
            (Dialect::Sqlite, b"CREATE TRIGGER t AFTER INSERT ON x BEGIN\n", b" SELECT 1;\n", b"END;\n"),
        ];
        for (d, head, fill, tail) in bodies {
            let (got, _) = after_fill(d, head, fill, 250_000 * fill.len(), tail);
            assert_eq!(got.map(|p| p.iter().filter(|p| matches!(p, Piece::Statement(_))).count()), Ok(1), "{d:?}");
        }
    }

    /// A body is capped as a statement is: one of more tokens than a statement may have is
    /// refused while it is read, not at the end of the file.
    #[test]
    fn a_body_of_too_many_tokens_is_refused_while_it_is_read() {
        let bodies: [(Dialect, &[u8]); 3] = [
            (Dialect::Postgres, b"CREATE FUNCTION f("),
            (Dialect::MySql, b"CREATE PROCEDURE p() BEGIN "),
            (Dialect::Sqlite, b"CREATE TRIGGER t AFTER INSERT ON x BEGIN "),
        ];
        for (d, head) in bodies {
            let (got, pushed) = after_fill(d, head, b";", 40 << 20, b"");
            let e = got.map(|p| p.len()).unwrap_err();
            assert!(e.to_string().starts_with("line 1: the statement has more than"), "{d:?}: {e}");
            assert!(pushed < 40 << 20, "{d:?}: read to the end ({pushed} bytes) before refusing");
        }
    }

    /// The caps are counted exactly: whitespace and comments count, a statement of as many tokens
    /// as the cap passes.
    #[test]
    fn the_token_caps_are_exact() {
        let run = |s: Splitter, input: &[u8]| {
            let mut s = s;
            s.push(input).and_then(|()| {
                s.finish();
                let mut n = 0;
                while s.next_piece()?.is_some() {
                    n += 1;
                }
                Ok(n)
            })
        };
        // `SELECT 1, 2;`: SELECT, space, 1, comma, space, 2, semicolon.
        assert_eq!(run(Splitter::new(Dialect::Postgres).with_tokens(7, 7), b"SELECT 1, 2;"), Ok(1));
        assert_eq!(run(Splitter::new(Dialect::Postgres).with_tokens(6, 7), b"SELECT 1, 2;"), Err(SplitError::TooManyTokens { line: 1, cap: 6 }));
        let body = b"SELECT 1;\n\nCREATE FUNCTION f() RETURNS int BEGIN ATOMIC SELECT 1; END;";
        assert_eq!(run(Splitter::new(Dialect::Postgres).with_tokens(100, 100), body), Ok(2));
        // A body is capped as any statement is, not by the tokens kept at once.
        let long = format!("SELECT 1;\n\nCREATE FUNCTION f() RETURNS int BEGIN ATOMIC {} END;", "SELECT 1; ".repeat(50));
        assert_eq!(run(Splitter::new(Dialect::Postgres).with_tokens(1000, 40), long.as_bytes()), Ok(2));
        assert_eq!(run(Splitter::new(Dialect::Postgres).with_tokens(60, 40), long.as_bytes()), Err(SplitError::TooManyTokens { line: 3, cap: 60 }));
        // Whitespace and comments before a statement count against neither cap.
        let lead = format!("{}SELECT 1, 2;", "-- c\n\n".repeat(50));
        assert_eq!(run(Splitter::new(Dialect::Postgres).with_tokens(7, 7), lead.as_bytes()), Ok(1));
        // A literal is one token however long: 20 MiB of it pass, and COPY data is no statement.
        let (got, _) = after_fill(Dialect::Postgres, b"SELECT '", b"x", 20 << 20, b"';\n");
        assert_eq!(got.map(|p| p.len()), Ok(1));
        let (got, _) = after_fill(Dialect::Postgres, b"COPY t FROM stdin;\n", b"1\n", 20 << 20, b"\\.\n");
        assert!(got.is_ok_and(|p| p.len() > 20), "COPY data is handed out in pieces");
    }

    #[test]
    fn cut_final_statement_is_reported() {
        assert_eq!(split(Dialect::Postgres, b"SELECT 1;\n\nSELECT 2"), Err(SplitError::Cut { line: 3, what: Cut::Statement }));
        assert_eq!(texts(&split(Dialect::Postgres, b"SELECT 1;\n -- done\n").unwrap()), ["SELECT 1"]);
        assert_eq!(split(Dialect::Postgres, b"SELECT 1;\n/* /* */ x\n"), Err(SplitError::Cut { line: 2, what: Cut::Comment }));
        assert_eq!(split(Dialect::MySql, b"DELIMITER ;;\nSELECT 1;\n"), Err(SplitError::Cut { line: 2, what: Cut::Statement }));
        assert_eq!(
            split(Dialect::Sqlite, b"CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1;\n"),
            Err(SplitError::Cut { line: 1, what: Cut::Statement })
        );
        // Nothing is handed out of a statement before its end arrives.
        let mut s = Splitter::new(Dialect::Postgres);
        s.push(b"SELECT 1; SELECT 'a;").unwrap();
        assert!(s.next_piece().unwrap().is_some());
        assert_eq!(s.next_piece(), Ok(None));
        s.push(b"b'").unwrap();
        assert_eq!(s.next_piece(), Ok(None));
        // The quote is decided once what follows it is known (`''` would continue the string):
        // a few bytes more, or the end of the file.
        s.push(b";").unwrap();
        assert_eq!(s.next_piece(), Ok(None));
        s.finish();
        assert_eq!(texts(&[s.next_piece().unwrap().unwrap()]), ["SELECT 'a;b'"]);
    }

    #[test]
    fn statements_carry_keywords_names_and_line() {
        let input = "-- head\n\nCREATE TABLE public.\"T \"\"x\"\"\" (a int);\nSELECT pg_catalog.set_config('search_path', '', false);\n";
        let pieces = split(Dialect::Postgres, input.as_bytes()).unwrap();
        let (create, set) = (statement(&pieces[0]), statement(&pieces[1]));
        assert_eq!((create.line, create.offset), (3, 9));
        assert_eq!(create.keywords, ["CREATE", "TABLE"]);
        assert_eq!(create.names[0].parts[1], NamePart { text: "T \"x\"".into(), quoted: true });
        assert_eq!(set.keywords, ["SELECT"]);
        assert_eq!(set.names[0].parts.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(), ["pg_catalog", "set_config"]);
        let my = split(Dialect::MySql, b"INSERT INTO `db`.`t``x` VALUES (1);\nUSE other;\n").unwrap();
        assert_eq!(statement(&my[0]).keywords, ["INSERT", "INTO"]);
        assert_eq!(statement(&my[0]).names[0].parts[1].text, "t`x");
        assert_eq!(statement(&my[1]).line, 2);
        let lite = split(Dialect::Sqlite, b"INSERT INTO [a b].c VALUES(1);").unwrap();
        assert_eq!(statement(&lite[0]).names[0].parts[0], NamePart { text: "a b".into(), quoted: true });
    }

    #[test]
    fn psql_backslash_commands_are_lines() {
        let input = b"\\restrict abc\nSET x = 1;\n\\connect other\r\n\\unrestrict abc\n";
        let pieces = split(Dialect::Postgres, input).unwrap();
        let lines: Vec<&[u8]> = pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Line(l) => Some(l.text.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(lines, [b"\\restrict abc".as_slice(), b"\\connect other", b"\\unrestrict abc"]);
        assert_eq!(texts(&pieces), ["SET x = 1"]);
    }

    // ---- hostile files ------------------------------------------------------------------------

    #[test]
    fn hostile_quote_that_never_closes() {
        let input = b"SELECT 'abc; DROP TABLE t;\nSELECT 1;\n";
        assert_eq!(split(Dialect::Postgres, input), Err(SplitError::Cut { line: 1, what: Cut::Statement }));
        let mut s = Splitter::new(Dialect::MySql);
        s.push(input).unwrap();
        assert_eq!(s.next_piece(), Ok(None));
    }

    #[test]
    fn hostile_dollar_tag_that_never_closes() {
        assert_eq!(split(Dialect::Postgres, b"SELECT $x$ ; DROP TABLE t; $y$;\n"), Err(SplitError::Cut { line: 1, what: Cut::Statement }));
    }

    #[test]
    fn hostile_backslash_dot_inside_a_string() {
        let pieces = split(Dialect::Postgres, b"SELECT E'\\.\n', '\n\\.\n';\nSELECT 1;\n").unwrap();
        assert_eq!(texts(&pieces), ["SELECT E'\\.\n', '\n\\.\n'", "SELECT 1"]);
        // Outside COPY, a `\.` line is a client command for the filter to refuse.
        assert!(matches!(&split(Dialect::Postgres, b"\\.\nSELECT 1;").unwrap()[0], Piece::Line(_)));
    }

    #[test]
    fn hostile_delimiter_that_makes_semicolon_ordinary() {
        let pieces = split(Dialect::MySql, b"DELIMITER //\nINSERT INTO t VALUES (1); DROP TABLE keep//\n").unwrap();
        assert_eq!(texts(&pieces), ["INSERT INTO t VALUES (1); DROP TABLE keep"]);
        assert!(statement(&pieces[0]).inner_semicolon);
        assert_eq!(split(Dialect::MySql, b"DELIMITER \xe9\nSELECT 1\xe9"), Err(SplitError::Delimiter { line: 1 }));
    }

    #[test]
    fn hostile_executable_comment_that_never_closes() {
        assert_eq!(split(Dialect::MySql, b"/*!40101 SET @a = 1; DROP TABLE keep;\n"), Err(SplitError::Cut { line: 1, what: Cut::Statement }));
    }

    #[test]
    fn hostile_nul_byte() {
        assert_eq!(split(Dialect::Postgres, b"SELECT 1\0; SELECT 2;"), Err(SplitError::Nul { line: 1 }));
        assert_eq!(split(Dialect::Sqlite, b"SELECT 'a\0';"), Err(SplitError::Nul { line: 1 }));
        assert_eq!(texts(&split(Dialect::MySql, b"SELECT 'a\0b';").unwrap()), ["SELECT 'a\0b'"]);
        assert_eq!(split(Dialect::MySql, b"SELECT 1 \0;"), Err(SplitError::Nul { line: 1 }));
    }

    #[test]
    fn hostile_100_mb_line() {
        let big = 100 << 20;
        let mut line = b"INSERT INTO t VALUES ('".to_vec();
        line.resize(big, b'x');
        line.extend_from_slice(b"'); SELECT 2;");
        let mut s = Splitter::new(Dialect::MySql);
        let mut got = Vec::new();
        for chunk in line.chunks(64 << 10) {
            s.push(chunk).unwrap();
            while let Some(p) = s.next_piece().unwrap() {
                got.push(p);
            }
        }
        s.finish();
        while let Some(p) = s.next_piece().unwrap() {
            got.push(p);
        }
        assert_eq!(got.len(), 2);
        assert_eq!(statement(&got[0]).text.len(), big + 2);
        // As COPY data, the line passes whole.
        let mut copy = b"COPY t FROM stdin;\n".to_vec();
        copy.resize(big, b'y');
        copy.extend_from_slice(b"\n\\.\n");
        let pieces = split(Dialect::Postgres, &copy).unwrap();
        assert!(matches!(&pieces[1], Piece::CopyData { data, .. } if data.len() == big - 19 + 1), "{:?}", pieces.len());
    }
}
