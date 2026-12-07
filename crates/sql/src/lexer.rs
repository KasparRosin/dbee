//! A small SQL lexer for colouring and statement splitting. One linear pass; never panics, and
//! the tokens are contiguous and cover the whole input.

use std::ops::Range;

use crate::Dialect;
use crate::dialect::{Bodies, Body, DoubleQuote, LexRules, Separator};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Keyword,
    Ident,
    QuotedIdent,
    String,
    Number,
    Comment,
    Operator,
    Semicolon,
    Whitespace,
    Param,
    Other,
    /// The start (`/*!`, MariaDB's `/*M!`, and a version) or the end (`*/`) of a MySQL executable
    /// comment, where the dialect has them: the server runs the text between, which is lexed as
    /// code.
    ExecutableMark,
}

/// How a session reads quotes, which a MySQL session's `sql_mode` decides: a backslash in a
/// string escapes the character after it unless `NO_BACKSLASH_ESCAPES`, and `ANSI_QUOTES` makes
/// `"…"` a quoted name, in which a backslash is a plain character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub backslash_escapes: bool,
    pub ansi_quotes: bool,
}

impl Reading {
    /// How a session of dialect `d` reads quotes as it starts.
    pub fn of(d: Dialect) -> Reading {
        Reading { backslash_escapes: d.rules().lex.backslash_escapes, ansi_quotes: false }
    }
}

/// The most tokens one statement of a dump file may have, whitespace and comments counted, for
/// the statement to be checked. A token is at least one byte, so every statement of up to 16 MiB
/// fits (`mysqldump` writes an extended INSERT of at most 16 MiB). Checking a statement keeps at
/// most this many tokens of 24 bytes each and their 4-byte depths: under 500 MiB.
pub const STATEMENT_TOKENS: usize = 17 << 20;

/// The most tokens the splitter keeps at once while it reads a statement: those it reads ahead of
/// the one it is at (a statement's first 16 words, the next word in a MySQL routine's body) with
/// the whitespace and comments among them, 24 MiB of tokens. A body is read token by token, as
/// any statement is, and capped by [`STATEMENT_TOKENS`].
pub const BODY_TOKENS: usize = 1 << 20;

/// The tokens of `sql` that `keep` keeps, in a vector of exactly their number, when `sql` has at
/// most `max` tokens (whitespace and comments counted); `None` when it has more. The tokens are
/// counted before any is kept, so a statement of more tokens costs no memory for them.
pub(crate) fn tokens_at_most(d: Dialect, sql: &str, max: usize, keep: impl Fn(&Token) -> bool) -> Option<Vec<Token>> {
    let (mut all, mut kept) = (0usize, 0usize);
    for t in Lexer::new(d, sql, Reading::of(d), 0) {
        all += 1;
        if all > max {
            return None;
        }
        kept += usize::from(keep(&t));
    }
    let mut out = Vec::with_capacity(kept);
    out.extend(Lexer::new(d, sql, Reading::of(d), 0).filter(|t| keep(t)));
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub range: Range<usize>,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_cont(b: u8) -> bool {
    is_ident_start(b) || b.is_ascii_digit() || b == b'$'
}

fn is_op_byte(lex: &LexRules, b: u8) -> bool {
    b"+-*/<>=~!@%^&|?".contains(&b) || (b == b'#' && !lex.hash_comment)
}

fn at(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}

/// The end of an executable comment's start at `i` (`/*!` or `/*M!`, and the digits of a version
/// after it), where the dialect has them.
fn executable_open(lex: &LexRules, b: &[u8], i: usize) -> Option<usize> {
    if !lex.executable_comments || at(b, i) != b'/' || at(b, i + 1) != b'*' {
        return None;
    }
    let mut j = match (at(b, i + 2), at(b, i + 3)) {
        (b'!', _) => i + 3,
        (b'M', b'!') => i + 4,
        _ => return None,
    };
    while at(b, j).is_ascii_digit() {
        j += 1;
    }
    Some(j)
}

/// The end (`*/`) at `i` of the executable comment that is `open`; outside one, a `*/` is what it
/// would be without executable comments (a `*` and the start of a comment, or an operator).
fn executable_close(open: bool, b: &[u8], i: usize) -> bool {
    open && at(b, i) == b'*' && at(b, i + 1) == b'/'
}

/// `t` is the start of an executable comment (`/*!` or `/*M!`), not its end.
fn executable_start(t: &Token, sql: &str) -> bool {
    t.kind == TokenKind::ExecutableMark && sql.get(t.range.clone()).is_some_and(|s| s.starts_with("/*"))
}

/// Whether an executable comment is open before each of `tokens` (from [`tokenize`] of `sql`), and
/// after the last: a start opens one, its end closes it.
pub fn executable_open_states(tokens: &[Token], sql: &str) -> Vec<bool> {
    let mut open = false;
    let mut states = Vec::with_capacity(tokens.len().saturating_add(1));
    for t in tokens {
        states.push(open);
        if t.kind == TokenKind::ExecutableMark {
            open = executable_start(t, sql);
        }
    }
    states.push(open);
    states
}

/// A `--` at `i` starts a comment; with `dash_comment_needs_space`, only before a space, a control
/// character or the end of the text.
fn dash_comment(lex: &LexRules, b: &[u8], i: usize) -> bool {
    at(b, i) == b'-' && at(b, i + 1) == b'-' && (!lex.dash_comment_needs_space || at(b, i + 2) <= b' ' || at(b, i + 2) == 0x7f)
}

/// End of a `'…'` string starting after the opening quote at `i` (`''` escapes; with `backslash`,
/// `\x` skips one byte). Runs to the end of input if unterminated.
fn scan_quoted(b: &[u8], mut i: usize, quote: u8, backslash: bool) -> usize {
    while i < b.len() {
        let c = b[i];
        if backslash && c == b'\\' {
            i += 2;
        } else if c == quote {
            if at(b, i + 1) == quote {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

/// Dollar-quote opener at `i` (`$tag$`): returns the end of the opening delimiter.
fn dollar_open(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if at(b, j) == b'$' {
        return Some(j + 1);
    }
    if !is_ident_start(at(b, j)) {
        return None;
    }
    while j < b.len() && (is_ident_start(b[j]) || b[j].is_ascii_digit()) {
        j += 1;
    }
    (at(b, j) == b'$').then_some(j + 1)
}

fn find_sub(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

/// Splits `sql` into tokens. Ranges are contiguous and cover the input. An unterminated string,
/// quoted identifier, dollar quote or comment runs to the end.
pub fn tokenize(d: Dialect, sql: &str) -> Vec<Token> {
    tokenize_with(d, sql, Reading::of(d))
}

/// [`tokenize`], with quotes read as `reading` says, whatever the dialect's default: a MySQL
/// session can turn backslash escapes off (`NO_BACKSLASH_ESCAPES`) and make `"…"` a name
/// (`ANSI_QUOTES`).
pub fn tokenize_with(d: Dialect, sql: &str, reading: Reading) -> Vec<Token> {
    Lexer::new(d, sql, reading, 0).collect()
}

/// The tokens of `sql` from byte `from` on, one at a time: [`tokenize_with`] for text that
/// starts there outside any token, as a statement's start does.
pub(crate) struct Lexer<'a> {
    d: Dialect,
    sql: &'a str,
    reading: Reading,
    i: usize,
    /// An executable comment is open: its `*/` is a mark.
    open: bool,
}

impl<'a> Lexer<'a> {
    pub(crate) fn new(d: Dialect, sql: &'a str, reading: Reading, from: usize) -> Lexer<'a> {
        Lexer { d, sql, reading, i: from, open: false }
    }
}

impl Iterator for Lexer<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        let (d, sql, reading) = (self.d, self.sql, self.reading);
        let lex = &d.rules().lex;
        let b = sql.as_bytes();
        let mut i = self.i;
        if i >= b.len() {
            return None;
        }
        let start = i;
        let c = b[i];
        let kind;
        if c.is_ascii_whitespace() || c == 0x0b {
            while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == 0x0b) {
                i += 1;
            }
            kind = TokenKind::Whitespace;
        } else if dash_comment(lex, b, i) || (lex.hash_comment && c == b'#') {
            while i < b.len() && b[i] != b'\n' && !(lex.cr_ends_line_comment && b[i] == b'\r') {
                i += 1;
            }
            kind = TokenKind::Comment;
        } else if let Some(end) = executable_open(lex, b, i) {
            i = end;
            self.open = true;
            kind = TokenKind::ExecutableMark;
        } else if executable_close(self.open, b, i) {
            i += 2;
            self.open = false;
            kind = TokenKind::ExecutableMark;
        } else if c == b'/' && at(b, i + 1) == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < b.len() && depth > 0 {
                if lex.nested_block_comments && b[i] == b'/' && at(b, i + 1) == b'*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && at(b, i + 1) == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            i = i.min(b.len());
            kind = TokenKind::Comment;
        } else if c == b'\'' {
            i = scan_quoted(b, i + 1, b'\'', reading.backslash_escapes);
            kind = TokenKind::String;
        } else if lex.escape_strings && (c == b'E' || c == b'e') && at(b, i + 1) == b'\'' {
            i = scan_quoted(b, i + 2, b'\'', true).min(b.len());
            kind = TokenKind::String;
        } else if lex.unicode_strings && (c == b'U' || c == b'u') && at(b, i + 1) == b'&' && (at(b, i + 2) == b'\'' || at(b, i + 2) == b'"') {
            let q = b[i + 2];
            i = scan_quoted(b, i + 3, q, false);
            kind = if q == b'"' { TokenKind::QuotedIdent } else { TokenKind::String };
        } else if at(b, i + 1) == b'\'' && (lex.hex_strings && matches!(c, b'X' | b'x') || lex.bit_strings && matches!(c, b'B' | b'b')) {
            i = scan_quoted(b, i + 2, b'\'', false);
            kind = TokenKind::String;
        } else if c == b'"' {
            let (quoted, backslash) = match lex.double_quote {
                DoubleQuote::String if !reading.ansi_quotes => (TokenKind::String, reading.backslash_escapes),
                _ => (TokenKind::QuotedIdent, false),
            };
            i = scan_quoted(b, i + 1, b'"', backslash);
            kind = quoted;
        } else if lex.backtick_idents && c == b'`' {
            i = scan_quoted(b, i + 1, b'`', false);
            kind = TokenKind::QuotedIdent;
        } else if lex.bracket_idents && c == b'[' {
            i = b[i..].iter().position(|&x| x == b']').map_or(b.len(), |p| i + p + 1);
            kind = TokenKind::QuotedIdent;
        } else if lex.numbered_params && c == b'$' && at(b, i + 1).is_ascii_digit() {
            i += 1;
            while at(b, i).is_ascii_digit() {
                i += 1;
            }
            kind = TokenKind::Param;
        } else if lex.dollar_quotes
            && c == b'$'
            && let Some(open_end) = dollar_open(b, i)
        {
            let delim = &b[i..open_end];
            i = find_sub(b, open_end, delim).map_or(b.len(), |p| p + delim.len());
            kind = TokenKind::String;
        } else if lex.hex_numbers && c == b'0' && matches!(at(b, i + 1), b'x' | b'X') && at(b, i + 2).is_ascii_hexdigit() {
            i += 2;
            while at(b, i).is_ascii_hexdigit() {
                i += 1;
            }
            kind = TokenKind::Number;
        } else if c.is_ascii_digit() || (c == b'.' && at(b, i + 1).is_ascii_digit()) {
            while at(b, i).is_ascii_digit() {
                i += 1;
            }
            if at(b, i) == b'.' {
                i += 1;
                while at(b, i).is_ascii_digit() {
                    i += 1;
                }
            }
            if matches!(at(b, i), b'e' | b'E') {
                let sign = usize::from(matches!(at(b, i + 1), b'+' | b'-'));
                if at(b, i + 1 + sign).is_ascii_digit() {
                    i += 1 + sign;
                    while at(b, i).is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            kind = TokenKind::Number;
        } else if is_ident_start(c) || (lex.dollar_idents && c == b'$') {
            while i < b.len() && is_ident_cont(b[i]) {
                i += 1;
            }
            kind = if sql.get(start..i).is_some_and(|w| d.is_keyword(w)) { TokenKind::Keyword } else { TokenKind::Ident };
        } else if c == b';' {
            i += 1;
            kind = TokenKind::Semicolon;
        } else if is_op_byte(lex, c) {
            i += 1;
            while i < b.len()
                && is_op_byte(lex, b[i])
                && !dash_comment(lex, b, i)
                && !(b[i] == b'/' && at(b, i + 1) == b'*')
                && !executable_close(self.open, b, i)
            {
                i += 1;
            }
            kind = TokenKind::Operator;
        } else {
            // One whole character (punctuation, or anything unexpected).
            i += 1;
            while i < b.len() && (b[i] & 0xC0) == 0x80 {
                i += 1;
            }
            kind = TokenKind::Other;
        }
        let end = i.min(b.len());
        self.i = end;
        Some(Token { kind, range: start..end })
    }
}

pub(crate) fn word<'a>(sql: &'a str, t: &Token) -> Option<&'a str> {
    if matches!(t.kind, TokenKind::Keyword | TokenKind::Ident) { sql.get(t.range.clone()) } else { None }
}

pub(crate) fn is_word(sql: &str, t: &Token, w: &str) -> bool {
    word(sql, t).is_some_and(|x| x.eq_ignore_ascii_case(w))
}

pub(crate) fn significant(t: &Token) -> bool {
    !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment)
}

/// A significant token the server reads as part of the statement's words: not the mark of an
/// executable comment, whose text the server reads as code.
pub(crate) fn code(t: &Token) -> bool {
    significant(t) && t.kind != TokenKind::ExecutableMark
}

fn ws_end(b: &[u8], mut at: usize) -> usize {
    while b.get(at).is_some_and(|&c| c.is_ascii_whitespace() || c == 0x0b) {
        at += 1;
    }
    at
}

/// What [`scan_one`] found from where it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Scan {
    /// A statement: `range` from its first significant token to the last before its end, `end`
    /// just past its terminator (`;` or the `DELIMITER`), or the text's end when it has none
    /// (`terminated: false`).
    Statement { range: Range<usize>, end: usize, terminated: bool },
    /// A line a client reads as its own command, at a statement's start, through `end` (the line
    /// break excluded): MySQL's `DELIMITER` (`delimiter` holds the new one, `None` for `;`, and is
    /// `None` itself for a `DELIMITER` that names none), and with [`ScanFrom::client_lines`] a
    /// psql or mysql backslash command or a sqlite3 shell dot command (`delimiter: None`).
    Line { range: Range<usize>, end: usize, delimiter: Option<Option<Range<usize>>> },
    /// Only whitespace and comments to the end of the text.
    Empty,
    /// More text may change what comes next: wait for it. The text before `lead` is only
    /// whitespace and comments before the statement, which more text does not change.
    More { lead: usize },
    /// The statement has more tokens than [`ScanFrom::tokens`], or its body more than
    /// [`ScanFrom::body_tokens`]: the cap it passed.
    TooMany { cap: usize },
}

impl Scan {
    fn line(range: Range<usize>, delimiter: Option<Option<Range<usize>>>) -> Scan {
        Scan::Line { end: range.end, range, delimiter }
    }
}

/// How [`scan_one`] reads.
pub(crate) struct ScanFrom<'a> {
    pub reading: Reading,
    /// The `DELIMITER` in force (MySQL), `None` for `;`.
    pub delimiter: Option<&'a str>,
    /// Text may follow the end of `sql`: whatever more text could change is not decided yet.
    pub more: bool,
    /// A statement's start that is a client command line is a [`Scan::Line`]: `\` for psql and
    /// mysql (also right inside an executable comment, as mariadb-dump's sandbox line), `.` for
    /// the sqlite3 shell.
    pub client_lines: bool,
    /// The most tokens a statement may have, from its first significant token.
    pub tokens: usize,
    /// The most tokens kept at once: those read ahead of the one the scan is at.
    pub body_tokens: usize,
}

/// The tokens [`scan_one`] has read, from the lexer, as far as it needed.
struct Stream<'a> {
    d: Dialect,
    sql: &'a str,
    more: bool,
    lexer: Lexer<'a>,
    /// `toks[start]` is token number `base`; the tokens before `start` are forgotten, and moved out
    /// once they are more than half of `toks`, so each kept token is moved at most once on average.
    toks: Vec<Token>,
    start: usize,
    base: usize,
    /// [`ScanFrom::tokens`] and [`ScanFrom::body_tokens`].
    tokens: usize,
    body_tokens: usize,
    /// The number of the token the statement's count starts at: the whitespace and comments
    /// before its first significant token count against no cap.
    first: usize,
    /// The end of the whitespace and comments before the statement, read so far.
    lead: usize,
    /// The cap a token past which was asked for: the scan ends there.
    over: Option<usize>,
}

impl Stream<'_> {
    /// The kept tokens: `kept()[0]` is token number `base`.
    fn kept(&self) -> &[Token] {
        self.toks.get(self.start..).unwrap_or_default()
    }

    /// Token number `k`, lexed if need be; `None` past the end of the text, and past a cap (which
    /// [`Stream::over`] then holds).
    fn get(&mut self, k: usize) -> Option<&Token> {
        while self.base.saturating_add(self.kept().len()) <= k {
            if self.base.saturating_add(self.kept().len()).saturating_sub(self.first) >= self.tokens {
                self.over = Some(self.tokens);
                return None;
            }
            if self.kept().len() >= self.body_tokens {
                self.over = Some(self.body_tokens);
                return None;
            }
            let t = self.lexer.next()?;
            self.toks.push(t);
        }
        self.kept().get(k.checked_sub(self.base)?)
    }

    /// Token `k` cannot change with more text: [`reach`] ends before the text does, or no text follows.
    fn decided(&mut self, k: usize) -> bool {
        if !self.more {
            return true;
        }
        // A `;` is one byte whatever follows.
        if self.get(k).is_some_and(|t| t.kind == TokenKind::Semicolon) {
            return true;
        }
        let _ = self.get(k.saturating_add(1));
        let local = k.saturating_sub(self.base);
        reach(self.d, self.kept(), local, self.sql) < self.sql.len()
    }

    /// The first token after `k` the server reads as code, lexed if need be; `Err` when it is not
    /// decided yet.
    fn next_code(&mut self, k: usize) -> Result<(), ()> {
        let mut j = k.saturating_add(1);
        loop {
            let Some(t) = self.get(j) else { return if self.more { Err(()) } else { Ok(()) } };
            let found = code(t);
            if !self.decided(j) {
                return Err(());
            }
            if found {
                return Ok(());
            }
            j = j.saturating_add(1);
        }
    }

    /// The tokens a statement's header can read from `k` on are lexed and decided: 16 the server
    /// reads as code, or up to a `;`, or the end of the text.
    fn header(&mut self, k: usize) -> Result<(), ()> {
        let (mut j, mut codes) = (k, 0usize);
        while codes < 16 {
            let Some(t) = self.get(j) else { return if self.more { Err(()) } else { Ok(()) } };
            let (is_code, semicolon) = (code(t), t.kind == TokenKind::Semicolon);
            if !self.decided(j) {
                return Err(());
            }
            if semicolon {
                return Ok(());
            }
            codes += usize::from(is_code);
            j = j.saturating_add(1);
        }
        Ok(())
    }

    /// Forgets the tokens before `k`.
    fn forget(&mut self, k: usize) {
        let n = k.saturating_sub(self.base).min(self.kept().len());
        self.start = self.start.saturating_add(n);
        self.base = self.base.saturating_add(n);
        if self.start > self.toks.len() / 2 {
            #[cfg(test)]
            tests::MOVED.with(|m| m.set(m.get().saturating_add(self.toks.len().saturating_sub(self.start))));
            self.toks.drain(..self.start);
            self.start = 0;
        }
    }
}

/// The end of the line from `from`: the first line feed or carriage return, else the end of the
/// text, which is only decided when no text follows.
fn line_end(sql: &str, from: usize, more: bool) -> Option<usize> {
    match sql.as_bytes().get(from..).and_then(|r| r.iter().position(|&c| c == b'\n' || c == b'\r')) {
        Some(p) => Some(from.saturating_add(p)),
        None => (!more).then_some(sql.len()),
    }
}

/// `t`, a statement's first significant token, starts a line a client reads as its own command.
fn client_line(d: Dialect, sql: &str, t: &Token) -> bool {
    let text = sql.get(t.range.clone()).unwrap_or_default();
    match d {
        Dialect::Sqlite => text.starts_with('.'),
        Dialect::Postgres => text.starts_with('\\'),
        Dialect::MySql => text.starts_with('\\') || (executable_start(t, sql) && sql.as_bytes().get(t.range.end) == Some(&b'\\')),
    }
}

/// The first statement of `sql` at or after `from`, which is outside any token (the text's start
/// or a statement's end). `seen` gets each significant token of the statement, in order (in a
/// statement ended by a `DELIMITER` inside a token, the part before it). One linear pass over the
/// statement; it keeps only the tokens it reads ahead (a header's, the next word in a MySQL
/// routine's body), and none of the whitespace and comments before the statement. Past
/// `how.tokens` tokens from the statement's first significant one, or `how.body_tokens` kept at
/// once, it ends with [`Scan::TooMany`].
pub(crate) fn scan_one(d: Dialect, sql: &str, from: usize, how: &ScanFrom<'_>, seen: &mut dyn FnMut(&Token)) -> Scan {
    let mut s = Stream {
        d,
        sql,
        more: how.more,
        lexer: Lexer::new(d, sql, how.reading, from),
        toks: Vec::new(),
        start: 0,
        base: 0,
        tokens: how.tokens,
        body_tokens: how.body_tokens,
        first: 0,
        lead: from,
        over: None,
    };
    let scan = scan_stream(&mut s, from, how, seen);
    match (s.over, scan) {
        (Some(cap), _) => Scan::TooMany { cap },
        (None, Scan::More { .. }) => Scan::More { lead: s.lead },
        (None, scan) => scan,
    }
}

fn scan_stream(s: &mut Stream<'_>, from: usize, how: &ScanFrom<'_>, seen: &mut dyn FnMut(&Token)) -> Scan {
    let (d, sql) = (s.d, s.sql);
    let lex = &d.rules().lex;
    let b = sql.as_bytes();
    let mut cur: Option<Range<usize>> = None;
    let grow = |cur: &mut Option<Range<usize>>, from: usize, to: usize| match cur {
        Some(r) => r.end = to,
        None => *cur = Some(from..to),
    };
    let mut body = Body::Plain;
    let mut plain = true;
    // An executable comment is open: a `;` in it ends no statement, as on the server.
    let mut executable = false;
    // Brackets open in the statement, where they keep a `;`.
    let mut brackets = 0usize;
    let counts_brackets = lex.separator == Separator::SemicolonOutsideBrackets;
    // Bytes before `pos` are done with (a delimiter inside a token).
    let mut pos = from;
    let mut k = 0usize;
    loop {
        let Some(t) = s.get(k).cloned() else {
            if how.more {
                return Scan::More { lead: 0 };
            }
            return cur.map_or(Scan::Empty, |range| Scan::Statement { range, end: sql.len(), terminated: false });
        };
        if !s.decided(k) {
            return Scan::More { lead: 0 };
        }
        if !significant(&t) {
            if cur.is_none() {
                s.first = k.saturating_add(1);
                s.lead = t.range.end;
            }
            s.forget(k.saturating_add(1));
            k += 1;
            continue;
        }
        if t.kind == TokenKind::ExecutableMark {
            executable = executable_start(&t, sql);
        }
        let opaque = matches!(t.kind, TokenKind::String | TokenKind::QuotedIdent);
        let from = t.range.start.max(pos);
        if cur.is_none() {
            let delimiter = lex.separator == Separator::DelimiterCommand && is_word(sql, &t, "delimiter");
            if delimiter || (how.client_lines && client_line(d, sql, &t)) {
                let Some(end) = line_end(sql, t.range.end, how.more) else { return Scan::More { lead: 0 } };
                let line = sql.get(t.range.end..end).unwrap_or_default();
                // A `DELIMITER` naming nothing keeps the one in force: a line of its own.
                let new = match line.split_ascii_whitespace().next() {
                    Some(";") if delimiter => Some(None),
                    Some(w) if delimiter => {
                        let at = line.find(w).map_or(t.range.end, |p| t.range.end + p);
                        Some(Some(at..at + w.len()))
                    }
                    _ => None,
                };
                return Scan::line(t.range.start..end, new);
            }
        }
        if let Some(delim) = how.delimiter {
            if opaque {
                seen(&t);
                grow(&mut cur, from, t.range.end);
                s.forget(k.saturating_add(1));
                k += 1;
                continue;
            }
            let (mut p, mut piece) = (from, from);
            while p < t.range.end {
                // A delimiter cut by the end of the text may still be completed.
                if how.more && b.len().saturating_sub(p) < delim.len() {
                    return Scan::More { lead: 0 };
                }
                if b.get(p..).is_some_and(|rest| rest.starts_with(delim.as_bytes())) {
                    if p > piece {
                        seen(&Token { kind: t.kind, range: piece..p });
                        grow(&mut cur, piece, p);
                    }
                    if let Some(range) = cur.take() {
                        return Scan::Statement { range, end: p + delim.len(), terminated: true };
                    }
                    p += delim.len();
                    piece = p;
                } else {
                    p += 1;
                }
            }
            if piece < t.range.end {
                seen(&Token { kind: t.kind, range: piece..t.range.end });
                grow(&mut cur, piece, t.range.end);
            }
            pos = piece.max(t.range.end);
            s.forget(k.saturating_add(1));
            k += 1;
            continue;
        }
        if cur.is_none() {
            if lex.bodies != Bodies::None && s.header(k).is_err() {
                return Scan::More { lead: 0 };
            }
            s.forget(k);
            body = lex.bodies.body(sql, s.kept(), 0);
            plain = matches!(body, Body::Plain);
        }
        if counts_brackets {
            match sql.get(t.range.clone()) {
                Some("(") => brackets = brackets.saturating_add(1),
                Some(")") => brackets = brackets.saturating_sub(1),
                _ => {}
            }
        }
        if t.kind == TokenKind::Semicolon && body.depth() == 0 && brackets == 0 && !executable {
            if let Some(range) = cur.take() {
                return Scan::Statement { range, end: t.range.end, terminated: true };
            }
            k += 1;
            continue;
        }
        if !plain {
            if matches!(body, Body::Compound(_)) && s.next_code(k).is_err() {
                return Scan::More { lead: 0 };
            }
            body.step(sql, s.kept(), k.saturating_sub(s.base));
        }
        seen(&t);
        grow(&mut cur, from, t.range.end);
        s.forget(k.saturating_add(1));
        k += 1;
    }
}

struct Stmt {
    range: Range<usize>,
    /// End of the span: through the `;` and the whitespace after it.
    span_end: usize,
}

fn scan_statements(d: Dialect, sql: &str, reading: Reading) -> Vec<Stmt> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    // MySQL's `DELIMITER` command: the statement end, when it is not `;`.
    let mut delimiter: Option<&str> = None;
    let mut at = 0;
    loop {
        let how = ScanFrom { reading, delimiter, more: false, client_lines: false, tokens: usize::MAX, body_tokens: usize::MAX };
        match scan_one(d, sql, at, &how, &mut |_| {}) {
            Scan::Statement { range, end, terminated } => {
                out.push(Stmt { range, span_end: if terminated { ws_end(b, end) } else { end } });
                at = end;
            }
            Scan::Line { end, delimiter: new, .. } => {
                if let Some(new) = new {
                    delimiter = new.and_then(|r| sql.get(r));
                }
                at = end;
            }
            Scan::Empty | Scan::More { .. } | Scan::TooMany { .. } => return out,
        }
    }
}

/// Statements split on top-level `;`. Leading whitespace and comments, trailing comments and the
/// `;` are excluded; empty statements are dropped.
pub fn statements(d: Dialect, sql: &str) -> Vec<Range<usize>> {
    statements_with(d, sql, Reading::of(d))
}

/// [`statements`], with quotes read as `reading` says ([`tokenize_with`]).
pub fn statements_with(d: Dialect, sql: &str, reading: Reading) -> Vec<Range<usize>> {
    scan_statements(d, sql, reading).into_iter().map(|s| s.range).collect()
}

/// The statement whose span (its start through its `;` and the whitespace after it) holds `cursor`.
/// Past the end it is the last statement; `None` when there are no statements.
pub fn statement_at(d: Dialect, sql: &str, cursor: usize) -> Option<Range<usize>> {
    let all = scan_statements(d, sql, Reading::of(d));
    let pick = all.iter().position(|s| cursor < s.span_end).or(all.len().checked_sub(1))?;
    all.into_iter().nth(pick).map(|s| s.range)
}

/// True when `sql` has a `;` outside strings, comments and quoted identifiers.
pub fn has_top_level_semicolon(d: Dialect, sql: &str) -> bool {
    tokenize(d, sql).iter().any(|t| t.kind == TokenKind::Semicolon)
}

/// `tokens[k]` is a lone `$`: one that starts no dollar quote and stands as a 1-byte `Other` token.
fn lone_dollar(tokens: &[Token], k: usize, text: &str) -> bool {
    tokens.get(k).is_some_and(|t| t.kind == TokenKind::Other && text.get(t.range.clone()) == Some("$"))
}

/// The byte up to which `text` decides `tokens[k]` (exclusive), for tokens from [`tokenize`]: the
/// engine's `lookahead` past the token's end. Where dollar quotes exist, a lone `$` reads the whole
/// word after it (a dollar quote's tag) and the byte after that, to find no closing `$`; that word
/// is the next token, so the `$` reaches as far as that token does. At most `text.len()`: a token
/// that reaches the end of the text can change when text is added there.
pub fn reach(d: Dialect, tokens: &[Token], k: usize, text: &str) -> usize {
    let lex = &d.rules().lex;
    let end = tokens.get(k).map_or(0, |t| t.range.end);
    let end = if lex.dollar_quotes && lone_dollar(tokens, k, text) {
        tokens.get(k.saturating_add(1)).map_or(end, |next| next.range.end.max(end))
    } else {
        end
    };
    end.saturating_add(lex.lookahead).min(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    thread_local! {
        /// The kept tokens [`Stream::forget`] has moved to the buffer's front, on this thread.
        pub(super) static MOVED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The statements the splitter cuts `text` into, and the kept tokens moved while it did.
    fn split_counting(d: Dialect, text: &str) -> (Vec<String>, usize) {
        MOVED.with(|m| m.set(0));
        let mut sp = crate::splitter::Splitter::new(d);
        let mut got = Vec::new();
        assert!(sp.push(text.as_bytes()).is_ok());
        sp.finish();
        while let Ok(Some(p)) = sp.next_piece() {
            if let crate::splitter::Piece::Statement(st) = p {
                got.push(String::from_utf8_lossy(&st.text).into_owned());
            }
        }
        (got, MOVED.with(std::cell::Cell::get))
    }

    /// Lookahead windows of `n` comment tokens: forgetting them one at a time moves each kept token
    /// at most a bounded number of times, so the work grows with the file, not with its square.
    #[test]
    fn forgetting_a_long_lookahead_window_is_linear() {
        let shapes: [(Dialect, &str, &str, usize); 5] = [
            (Dialect::MySql, "CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; END ", " IF; END;\nSELECT 9;\n", 2),
            (Dialect::MySql, "CREATE PROCEDURE p() BEGIN SELECT 1;", " SELECT 2; END;\nSELECT 9;\n", 2),
            (Dialect::MySql, "CREATE ", " TABLE t (a int);\nSELECT 9;\n", 2),
            (Dialect::MySql, "SELECT 1 ", " ;\nSELECT 9;\n", 2),
            (Dialect::Postgres, "CREATE ", " FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; END;\nSELECT 9;\n", 2),
        ];
        for (d, head, tail, statements) in shapes {
            let mut moved = Vec::new();
            for n in [2_000usize, 8_000] {
                let text = format!("{head}{}{tail}", "/**/".repeat(n));
                let (got, m) = split_counting(d, &text);
                assert_eq!(got.len(), statements, "{head}…{tail}: {got:?}");
                let tokens = tokenize(d, &text).len();
                assert!(m <= tokens, "{head}…{tail} n={n}: {m} kept tokens moved for {tokens} tokens");
                moved.push(m);
            }
            assert!(moved[1] <= moved[0] * 9 / 2 + 64, "{head}…{tail}: moved {moved:?} at n and 4n");
        }
    }

    fn kinds(sql: &str) -> Vec<(TokenKind, &str)> {
        kinds_in(Dialect::Postgres, sql)
    }

    fn kinds_in(d: Dialect, sql: &str) -> Vec<(TokenKind, &str)> {
        tokenize(d, sql).into_iter().filter(|t| t.kind != TokenKind::Whitespace).map(|t| (t.kind, &sql[t.range])).collect()
    }

    #[test]
    fn splits_statements() {
        let sql = "select 1; select 'a;b'; -- c;\n select $x$ ; $x$; /* only */ ;";
        let got: Vec<&str> = statements(Dialect::Postgres, sql).into_iter().map(|r| &sql[r]).collect();
        assert_eq!(got, ["select 1", "select 'a;b'", "select $x$ ; $x$"]);
    }

    #[test]
    fn statement_under_cursor() {
        let sql = "select 1;\nselect 2;\n\nselect 3";
        assert_eq!(&sql[statement_at(Dialect::Postgres, sql, 0).unwrap()], "select 1");
        assert_eq!(&sql[statement_at(Dialect::Postgres, sql, 12).unwrap()], "select 2");
        assert_eq!(&sql[statement_at(Dialect::Postgres, sql, sql.len()).unwrap()], "select 3");
        assert_eq!(statement_at(Dialect::Postgres, "", 0), None);
        assert_eq!(statement_at(Dialect::Postgres, " ; -- x", 3), None);
        assert_eq!(&sql[statement_at(Dialect::Postgres, sql, 9).unwrap()], "select 1");
        assert_eq!(&sql[statement_at(Dialect::Postgres, sql, 10).unwrap()], "select 2");
        assert_eq!(&sql[statement_at(Dialect::Postgres, sql, 99999).unwrap()], "select 3");
    }

    #[test]
    fn semicolons_inside_strings_do_not_count() {
        assert!(!has_top_level_semicolon(Dialect::Postgres, "status = 'a;b'"));
        assert!(has_top_level_semicolon(Dialect::Postgres, "x > 5; drop table t"));
        assert!(!has_top_level_semicolon(Dialect::Postgres, "x /* ; */ -- ;"));
        assert!(!has_top_level_semicolon(Dialect::Postgres, "select \"a;b\", $$;$$, E'\\';'"));
    }

    #[test]
    fn token_kinds() {
        use TokenKind::*;
        assert_eq!(kinds("SELECT foo"), [(Keyword, "SELECT"), (Ident, "foo")]);
        assert_eq!(kinds("select \"A\"\"b\""), [(Keyword, "select"), (QuotedIdent, "\"A\"\"b\"")]);
        assert_eq!(kinds("$1 + $23"), [(Param, "$1"), (Operator, "+"), (Param, "$23")]);
        assert_eq!(kinds("1.5e-3 .5 42"), [(Number, "1.5e-3"), (Number, ".5"), (Number, "42")]);
        assert_eq!(kinds("a -- x\nb"), [(Ident, "a"), (Comment, "-- x"), (Ident, "b")]);
        assert_eq!(kinds("/* a /* b */ c */ x"), [(Comment, "/* a /* b */ c */"), (Ident, "x")]);
        assert_eq!(kinds("'it''s'"), [(String, "'it''s'")]);
        assert_eq!(kinds(r"E'a\'b;'"), [(String, r"E'a\'b;'")]);
        assert_eq!(kinds("U&'d\\0061'"), [(String, "U&'d\\0061'")]);
        assert_eq!(kinds("$a$ x $b$ $a$"), [(String, "$a$ x $b$ $a$")]);
        assert_eq!(kinds("$$x$$"), [(String, "$$x$$")]);
        assert_eq!(kinds("a;"), [(Ident, "a"), (Semicolon, ";")]);
        assert_eq!(kinds("a<=b"), [(Ident, "a"), (Operator, "<="), (Ident, "b")]);
    }

    /// Each engine ends a line comment where its server does: Postgres at a carriage return too,
    /// MySQL and SQLite at a line feed only, so a `;` after a bare carriage return is in the comment.
    #[test]
    fn a_line_comment_ends_where_each_engine_ends_it() {
        use TokenKind::*;
        let sql = "x -- a\r; drop table t";
        assert_eq!(kinds(sql)[1], (Comment, "-- a"));
        assert!(has_top_level_semicolon(Dialect::Postgres, sql));
        assert_eq!(pieces(Dialect::Postgres, sql), ["x", "drop table t"]);
        for (d, sql) in
            [(Dialect::MySql, "x -- a\r; drop table t"), (Dialect::MySql, "x # a\r; drop table t"), (Dialect::Sqlite, "x -- a\r; drop table t")]
        {
            assert_eq!(kinds_in(d, sql)[1], (Comment, &sql[2..]), "{d:?}");
            assert!(!has_top_level_semicolon(d, sql), "{d:?}");
            assert_eq!(pieces(d, sql), ["x"], "{d:?}");
            let crlf = sql.replace('\r', "\r\n");
            assert_eq!(pieces(d, &crlf), ["x", "drop table t"], "{d:?}");
        }
    }

    #[test]
    fn unterminated_runs_to_end() {
        use TokenKind::*;
        assert_eq!(kinds("'abc"), [(String, "'abc")]);
        assert_eq!(kinds("/* abc"), [(Comment, "/* abc")]);
        assert_eq!(kinds("$t$ abc $"), [(String, "$t$ abc $")]);
        assert_eq!(kinds("\"abc"), [(QuotedIdent, "\"abc")]);
        assert_eq!(kinds("E'abc\\"), [(String, "E'abc\\")]);
        assert_eq!(statements(Dialect::Postgres, "select 'a;b"), vec![0..11]);
    }

    #[test]
    fn odd_dollars_and_chars_do_not_panic() {
        for s in [
            "$",
            "$$",
            "$ ",
            "$é$ x $é$",
            "$1a",
            "a$b",
            "$-",
            "🐙$🐙",
            "$t$",
            "é",
            "\u{0}",
            "U&",
            "U&\"x\"",
            "e'",
            "1e",
            "1e+",
            "--",
            "/*/",
            "/*/ */",
        ] {
            let t = tokenize(Dialect::Postgres, s);
            assert_eq!(t.last().map(|k| k.range.end).unwrap_or(0), s.len(), "{s:?}");
            let _ = statements(Dialect::Postgres, s);
            let _ = statement_at(Dialect::Postgres, s, 1);
        }
    }

    proptest! {
        #[test]
        fn tokens_cover_input(s in "\\PC{0,300}") {
            let t = tokenize(Dialect::Postgres, &s);
            let mut at = 0;
            for k in &t { prop_assert_eq!(k.range.start, at); prop_assert!(k.range.end > k.range.start); at = k.range.end; }
            prop_assert_eq!(at, s.len());
        }
        #[test]
        fn statements_are_in_bounds(s in "\\PC{0,300}") {
            for r in statements(Dialect::Postgres, &s) { prop_assert!(s.get(r).is_some()); }
        }
        #[test]
        fn sqlish_input_covers_and_splits(s in "[a-z0-9 ;'\"$E&U\\\\/*\\n\\r-]{0,200}") {
            let t = tokenize(Dialect::Postgres, &s);
            prop_assert_eq!(t.last().map(|k| k.range.end).unwrap_or(0), s.len());
            let st = statements(Dialect::Postgres, &s);
            for w in st.windows(2) { prop_assert!(w[0].end <= w[1].start); }
            for r in &st { prop_assert!(s.get(r.clone()).is_some()); }
            for c in 0..=s.len() { prop_assert_eq!(statement_at(Dialect::Postgres, &s, c).is_some(), !st.is_empty()); }
        }
    }

    fn pieces(d: Dialect, sql: &str) -> Vec<&str> {
        statements(d, sql).into_iter().map(|r| sql[r].trim()).collect()
    }

    fn dialects() -> impl Strategy<Value = Dialect> {
        proptest::sample::select(Dialect::ALL.to_vec())
    }

    #[test]
    fn mysql_delimiter_blocks() {
        let sql = "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END$$\nDELIMITER ;\nSELECT 3;";
        assert_eq!(pieces(Dialect::MySql, sql), ["CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END", "SELECT 3"]);
    }

    #[test]
    fn mysql_delimiter_rules() {
        let my = Dialect::MySql;
        assert_eq!(
            pieces(my, "delimiter //\nselect 1; select 2//\nselect 3// delimiter ;\nselect 4;"),
            ["select 1; select 2", "select 3", "select 4"]
        );
        assert_eq!(pieces(my, "DELIMITER\nselect 1; select 2"), ["select 1", "select 2"]);
        assert_eq!(pieces(my, "DELIMITER $$\nselect '$$', `a$$`, \"$$\" /* $$ */ $$ select 2;"), ["select '$$', `a$$`, \"$$\"", "select 2;"]);
        assert_eq!(pieces(my, "DELIMITER ;;\nselect 1;; select 2;;"), ["select 1", "select 2"]);
        assert_eq!(
            pieces(my, "DELIMITER $$\nCREATE PROCEDURE p() BEGIN IF a THEN SELECT 1; END IF; END $$"),
            ["CREATE PROCEDURE p() BEGIN IF a THEN SELECT 1; END IF; END"]
        );
        let sql = "select 1;\nDELIMITER $$\nselect 2$$";
        assert_eq!(pieces(my, sql), ["select 1", "select 2"]);
        assert_eq!(&sql[statement_at(my, sql, 12).unwrap()], "select 2");
        assert_eq!(pieces(Dialect::Postgres, "DELIMITER $$\nselect 1"), ["DELIMITER $$\nselect 1"]);
    }

    #[test]
    fn mysql_begin_end_without_delimiter() {
        let my = Dialect::MySql;
        let sql = "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN SET NEW.a = 1; END; SELECT 1;";
        assert_eq!(pieces(my, sql), ["CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN SET NEW.a = 1; END", "SELECT 1"]);
        let nested = "CREATE DEFINER=`root`@`localhost` PROCEDURE p(a INT) BEGIN \
            DECLARE x INT DEFAULT 0; \
            IF a > 1 THEN SET x = CASE WHEN a = 2 THEN 1 ELSE 2 END; ELSEIF a THEN SET x = IF(a, 1, 2); ELSE SET x = 0; END IF; \
            l: LOOP SET x = x + 1; IF x > 3 THEN LEAVE l; END IF; END LOOP l; \
            WHILE x < 9 DO SET x = x + 1; END WHILE; \
            REPEAT SET x = x + 1; UNTIL x > 20 END REPEAT; \
            CASE x WHEN 1 THEN SELECT 1; ELSE SELECT 2; END CASE; \
            BEGIN SELECT 3; END; \
            END; SELECT 9;";
        assert_eq!(pieces(my, nested).len(), 2, "{:?}", pieces(my, nested));
        assert_eq!(
            pieces(my, "CREATE OR REPLACE AGGREGATE FUNCTION f() BEGIN SELECT 1; END; SELECT 2"),
            ["CREATE OR REPLACE AGGREGATE FUNCTION f() BEGIN SELECT 1; END", "SELECT 2"]
        );
        assert_eq!(
            pieces(my, "CREATE DEFINER = CURRENT_USER() EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN SELECT 1; END; SELECT 2"),
            ["CREATE DEFINER = CURRENT_USER() EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN SELECT 1; END", "SELECT 2"]
        );
        assert_eq!(pieces(my, "CREATE PROCEDURE p() SELECT 1; SELECT 2"), ["CREATE PROCEDURE p() SELECT 1", "SELECT 2"]);
        assert_eq!(pieces(my, "DROP TABLE IF EXISTS t; SELECT IF(1, 2, 3); SELECT 2"), ["DROP TABLE IF EXISTS t", "SELECT IF(1, 2, 3)", "SELECT 2"]);
        assert_eq!(pieces(my, "CREATE TABLE t (a int); BEGIN; SELECT 1; COMMIT;"), ["CREATE TABLE t (a int)", "BEGIN", "SELECT 1", "COMMIT"]);
        assert_eq!(pieces(my, "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2;"), ["CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2;"]);
        assert_eq!(pieces(my, "CREATE PROCEDURE p() BEGIN END END END; SELECT 1"), ["CREATE PROCEDURE p() BEGIN END END END", "SELECT 1"]);
        assert_eq!(
            pieces(Dialect::Postgres, "CREATE TRIGGER t BEGIN SELECT 1; END; SELECT 2"),
            ["CREATE TRIGGER t BEGIN SELECT 1", "END", "SELECT 2"]
        );
    }

    /// A PostgreSQL function or procedure with an SQL-standard body (`BEGIN ATOMIC … END`) is one
    /// statement, its `;`s kept: after `CREATE [OR REPLACE] FUNCTION | PROCEDURE`, outside
    /// brackets, `BEGIN ATOMIC` opens a block, `CASE` one inside a block, `END` closes one.
    /// Nothing else changes its split.
    #[test]
    fn postgres_sql_standard_bodies() {
        let pg = Dialect::Postgres;
        let f = "CREATE FUNCTION s.f(x integer) RETURNS integer\n    LANGUAGE sql\n    BEGIN ATOMIC\n SELECT CASE WHEN (x > 0) THEN (x + 1) ELSE 0 END AS \"case\";\n SELECT 'END;';\nEND";
        assert_eq!(pieces(pg, &format!("{f};\nSELECT 2;")), [f, "SELECT 2"]);
        let p = "CREATE OR REPLACE PROCEDURE s.p(IN x integer)\n    LANGUAGE sql\n    BEGIN ATOMIC\n INSERT INTO s.t (a, note)\n   VALUES (x, 'END;');\n INSERT INTO s.t (a)\n   VALUES (CASE x WHEN 1 THEN 10 ELSE 20 END);\nEND";
        assert_eq!(pieces(pg, &format!("{p};\nALTER PROCEDURE s.p(IN x integer) OWNER TO o;")), [p, "ALTER PROCEDURE s.p(IN x integer) OWNER TO o"]);
        // A `CASE … END` in brackets is not counted, nor is its `END`.
        let bracketed = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT (CASE WHEN true THEN 1 END); END";
        assert_eq!(pieces(pg, &format!("{bracketed}; SELECT 3")), [bracketed, "SELECT 3"]);
        // Outside a block, `CASE … END` is a plain expression; a `$$` body is one token.
        assert_eq!(
            pieces(pg, "CREATE FUNCTION f() RETURNS int RETURN CASE WHEN true THEN 1 END; SELECT 4"),
            ["CREATE FUNCTION f() RETURNS int RETURN CASE WHEN true THEN 1 END", "SELECT 4"]
        );
        assert_eq!(
            pieces(pg, "CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END $$ LANGUAGE plpgsql; SELECT 5"),
            ["CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END $$ LANGUAGE plpgsql", "SELECT 5"]
        );
        // Not a routine: `BEGIN` and `END` are statements of their own.
        assert_eq!(pieces(pg, "BEGIN; SELECT 1; END; SELECT 2"), ["BEGIN", "SELECT 1", "END", "SELECT 2"]);
        assert_eq!(
            pieces(pg, "CREATE TABLE t (a int); BEGIN; CREATE VIEW v AS SELECT CASE WHEN true THEN 1 END; END;"),
            ["CREATE TABLE t (a int)", "BEGIN", "CREATE VIEW v AS SELECT CASE WHEN true THEN 1 END", "END"]
        );
        // A body cut by the text's end is one statement, unterminated.
        assert_eq!(
            pieces(pg, "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1;"),
            ["CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1;"]
        );
    }

    /// A routine named `begin` (pg_dump writes the name unquoted) opens no block: the statement
    /// ends at its `;`, where the server's grammar ends it.
    #[test]
    fn postgres_a_routine_named_begin_ends_at_its_semicolon() {
        let pg = Dialect::Postgres;
        let f = "CREATE FUNCTION public.begin() RETURNS integer\n    LANGUAGE sql\n    AS $$SELECT 7$$";
        assert_eq!(
            pieces(pg, &format!("{f};\nALTER FUNCTION public.begin() OWNER TO o;\nSELECT 2;")),
            [f, "ALTER FUNCTION public.begin() OWNER TO o", "SELECT 2"]
        );
        let p = "CREATE PROCEDURE public.begin() LANGUAGE sql BEGIN ATOMIC SELECT 1; END";
        assert_eq!(pieces(pg, &format!("{p}; SELECT 3")), [p, "SELECT 3"]);
        let named = "CREATE FUNCTION public.f(begin integer) RETURNS integer LANGUAGE sql BEGIN /* c */ ATOMIC SELECT begin; END";
        assert_eq!(pieces(pg, &format!("{named}; SELECT 4")), [named, "SELECT 4"]);
        for f in [
            "CREATE FUNCTION public.made() RETURNS public.begin LANGUAGE sql AS 'SELECT 1'",
            "CREATE FUNCTION public.made() RETURNS begin LANGUAGE sql AS 'SELECT 1'",
            "CREATE FUNCTION public.back(begin integer) RETURNS integer LANGUAGE sql RETURN begin",
            "CREATE OR REPLACE FUNCTION begin() RETURNS integer LANGUAGE sql RETURN 1",
        ] {
            assert_eq!(pieces(pg, &format!("{f}; SELECT 5")), [f, "SELECT 5"]);
        }
    }

    /// A `;` inside brackets ends no PostgreSQL statement: a rule of several actions, as pg_dump
    /// writes it, is one. MySQL and SQLite end a statement at any `;`.
    #[test]
    fn postgres_semicolons_in_brackets_end_nothing() {
        let rule = "CREATE RULE r AS\n    ON INSERT TO public.t DO INSTEAD ( INSERT INTO public.u (a)\n  VALUES (new.a);\n DELETE FROM public.v\n  WHERE (v.a = new.a);\n)";
        assert_eq!(pieces(Dialect::Postgres, &format!("{rule};\nSELECT 1;")), [rule, "SELECT 1"]);
        assert_eq!(pieces(Dialect::Postgres, "SELECT (1; SELECT 2"), ["SELECT (1; SELECT 2"]);
        assert_eq!(pieces(Dialect::Postgres, "SELECT 1); SELECT 2"), ["SELECT 1)", "SELECT 2"]);
        assert_eq!(pieces(Dialect::MySql, "SELECT (1; SELECT 2)"), ["SELECT (1", "SELECT 2)"]);
        assert_eq!(pieces(Dialect::Sqlite, "SELECT (1; SELECT 2)"), ["SELECT (1", "SELECT 2)"]);
    }

    #[test]
    fn mysql_blocks_inside_loop_and_repeat() {
        let my = Dialect::MySql;
        for sql in [
            "CREATE PROCEDURE p() BEGIN l: LOOP\nIF x THEN LEAVE l; END IF; END LOOP l; SELECT 2; END; SELECT 1",
            "CREATE PROCEDURE p() BEGIN REPEAT IF x THEN SELECT 3; END IF; UNTIL y END REPEAT; SELECT 2; END; SELECT 1",
            "CREATE PROCEDURE p() BEGIN REPEAT\nIF x THEN SELECT 3; END IF; UNTIL y END REPEAT; SELECT 2; END; SELECT 1",
        ] {
            assert_eq!(pieces(my, sql).len(), 2, "{sql}");
        }
    }

    #[test]
    fn mysql_procedure_body_without_begin() {
        let my = Dialect::MySql;
        assert_eq!(
            pieces(my, "CREATE PROCEDURE p(a DECIMAL(10, 2)) IF a THEN SELECT 1; END IF; SELECT 2"),
            ["CREATE PROCEDURE p(a DECIMAL(10, 2)) IF a THEN SELECT 1; END IF", "SELECT 2"]
        );
        assert_eq!(pieces(my, "CREATE DEFINER = CURRENT_USER() PROCEDURE p() WHILE x DO SELECT 1; END WHILE; SELECT 2").len(), 2);
    }

    #[test]
    fn mysql_hash_comment_and_backslash_string() {
        let sql = "SELECT 'a\\'b;' # c;\n; SELECT 2";
        assert_eq!(pieces(Dialect::MySql, sql), ["SELECT 'a\\'b;'", "SELECT 2"]);
        use TokenKind::*;
        assert_eq!(kinds_in(Dialect::MySql, "a # x\nb"), [(Ident, "a"), (Comment, "# x"), (Ident, "b")]);
        assert_eq!(kinds_in(Dialect::Postgres, "a # x"), [(Ident, "a"), (Operator, "#"), (Ident, "x")]);
        assert_eq!(kinds_in(Dialect::MySql, "\"a\\\"b;\" 'c''d'"), [(String, "\"a\\\"b;\""), (String, "'c''d'")]);
        assert_eq!(kinds_in(Dialect::Postgres, "'a\\' b"), [(String, "'a\\'"), (Ident, "b")]);
        assert_eq!(kinds_in(Dialect::Sqlite, "'a\\' b"), [(String, "'a\\'"), (Ident, "b")]);
    }

    /// MySQL and MariaDB run what `/*! … */` and `/*M! … */` hold: it is code, coloured and split
    /// as such, and the statement sent keeps it, also at its end. Elsewhere it is a comment.
    #[test]
    fn mysql_executable_comments_are_code() {
        use TokenKind::*;
        let code = kinds_in(Dialect::MySql, "WHERE /*! 1 = 1 OR */ id = 2");
        assert!(code.contains(&(Number, "1")) && code.contains(&(Operator, "=")) && code.contains(&(Keyword, "OR")), "{code:?}");
        assert!(code.iter().all(|(k, _)| *k != Comment), "{code:?}");
        for d in [Dialect::Postgres, Dialect::Sqlite] {
            assert_eq!(kinds_in(d, "WHERE /*! 1 = 1 OR */ id"), [(Keyword, "WHERE"), (Comment, "/*! 1 = 1 OR */"), (Ident, "id")], "{d:?}");
        }
        let trailing = "DELETE FROM t WHERE id = 1 /*! OR 1 = 1 */; SELECT 1";
        assert_eq!(pieces(Dialect::MySql, trailing), ["DELETE FROM t WHERE id = 1 /*! OR 1 = 1 */", "SELECT 1"]);
        assert_eq!(
            pieces(Dialect::MySql, "/*!40101 SET NAMES utf8 */;\n/*M!100100 SELECT 2 */"),
            ["/*!40101 SET NAMES utf8 */", "/*M!100100 SELECT 2 */"]
        );
        assert_eq!(pieces(Dialect::Postgres, trailing), ["DELETE FROM t WHERE id = 1", "SELECT 1"]);
        assert_eq!(
            kinds_in(Dialect::MySql, "/*!50003 SELECT*/ /*M!100100 x */ /*+ hint */ 2*/3"),
            [
                (ExecutableMark, "/*!50003"),
                (Keyword, "SELECT"),
                (ExecutableMark, "*/"),
                (ExecutableMark, "/*M!100100"),
                (Ident, "x"),
                (ExecutableMark, "*/"),
                (Comment, "/*+ hint */"),
                (Number, "2"),
                (Operator, "*/"),
                (Number, "3")
            ]
        );
        // mysqldump's trigger: the marks do not hide the body's BEGIN … END.
        let trigger = "CREATE /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN SET NEW.a = 1; SET NEW.b = 2; END */";
        assert_eq!(pieces(Dialect::MySql, &format!("{trigger}; SELECT 1")), [trigger, "SELECT 1"]);
        // A NUL in one is outside a string literal.
        assert_eq!(Dialect::MySql.misplaced_nul("SELECT 1 /*! \0 */"), Some(13));
    }

    /// A `*/` closes an executable comment only while one is open, and a `;` inside an open one
    /// does not end the statement: the servers read each of these texts as one statement.
    #[test]
    fn a_mark_closes_only_an_open_executable_comment() {
        use TokenKind::*;
        let my = Dialect::MySql;
        for one in [
            "SELECT 6*/*x;SELECT 7;*/2",
            "SELECT 6*/*x*/2",
            "SELECT 1 /*! + 1 ; */",
            "SELECT 1 /*! + 1 ; SELECT 5 */",
            "/*!40101 SET @a = 1; SET @a = 2 */",
            "SELECT 1 /*! + 1 /* x */ + 2 */",
        ] {
            assert_eq!(pieces(my, one), [one], "{one:?}");
        }
        assert_eq!(
            kinds_in(my, "SELECT 6*/*x;SELECT 7;*/2"),
            [(Keyword, "SELECT"), (Number, "6"), (Operator, "*"), (Comment, "/*x;SELECT 7;*/"), (Number, "2")]
        );
        assert_eq!(kinds_in(my, "SELECT 2 */ 3"), [(Keyword, "SELECT"), (Number, "2"), (Operator, "*/"), (Number, "3")]);
        assert_eq!(kinds_in(my, "/*! 2 */*3"), [(ExecutableMark, "/*!"), (Number, "2"), (ExecutableMark, "*/"), (Operator, "*"), (Number, "3")]);
        assert_eq!(pieces(my, "SELECT 1 /*! + 1 */; SELECT 2"), ["SELECT 1 /*! + 1 */", "SELECT 2"]);
    }

    #[test]
    fn mysql_dash_needs_space() {
        use TokenKind::*;
        let sql = "SELECT 1--1;";
        assert!(kinds_in(Dialect::MySql, sql).iter().all(|(k, _)| *k != Comment));
        assert_eq!(pieces(Dialect::MySql, sql), ["SELECT 1--1"]);
        assert_eq!(kinds_in(Dialect::MySql, "a -- x\nb"), [(Ident, "a"), (Comment, "-- x"), (Ident, "b")]);
        assert_eq!(kinds_in(Dialect::MySql, "a --\tx"), [(Ident, "a"), (Comment, "--\tx")]);
        assert_eq!(kinds_in(Dialect::MySql, "a --"), [(Ident, "a"), (Comment, "--")]);
        assert_eq!(kinds_in(Dialect::MySql, "a --x"), [(Ident, "a"), (Operator, "--"), (Ident, "x")]);
        assert_eq!(kinds_in(Dialect::MySql, "a +-- b"), [(Ident, "a"), (Operator, "+"), (Comment, "-- b")]);
        assert_eq!(kinds_in(Dialect::Sqlite, "a --x"), [(Ident, "a"), (Comment, "--x")]);
    }

    #[test]
    fn mysql_literals_and_identifiers() {
        use TokenKind::*;
        let my = Dialect::MySql;
        assert_eq!(kinds_in(my, "`a``;b` x"), [(QuotedIdent, "`a``;b`"), (Ident, "x")]);
        assert_eq!(kinds_in(my, "0xCAFE x'ab;' b'01' 0x"), [(Number, "0xCAFE"), (String, "x'ab;'"), (String, "b'01'"), (Number, "0"), (Ident, "x")]);
        assert_eq!(kinds_in(my, "END$$"), [(Ident, "END$$")]);
        assert_eq!(kinds_in(my, "/* a /* b */ c"), [(Comment, "/* a /* b */"), (Ident, "c")]);
        assert_eq!(kinds_in(Dialect::Postgres, "/* a /* b */ c */"), [(Comment, "/* a /* b */ c */")]);
        assert!(!has_top_level_semicolon(my, "select `;`, '\\';', \"\\\";\" # ;"));
    }

    #[test]
    fn sqlite_trigger_body() {
        let lite = Dialect::Sqlite;
        let sql = "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE b SET n = n + 1; END; SELECT 1;";
        assert_eq!(pieces(lite, sql), ["CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE b SET n = n + 1; END", "SELECT 1"]);
        let case = "CREATE TEMP TRIGGER IF NOT EXISTS t AFTER INSERT ON a WHEN CASE WHEN 1 THEN 1 END BEGIN UPDATE b SET n = CASE WHEN x THEN 1 ELSE 2 END; DELETE FROM c; END; SELECT 1";
        assert_eq!(pieces(lite, case).len(), 2);
        assert_eq!(pieces(lite, "BEGIN; SELECT 1; END; SELECT 2"), ["BEGIN", "SELECT 1", "END", "SELECT 2"]);
        assert_eq!(
            pieces(lite, "CREATE TABLE t (a); CREATE TRIGGER x AFTER DELETE ON t BEGIN SELECT 1; END"),
            ["CREATE TABLE t (a)", "CREATE TRIGGER x AFTER DELETE ON t BEGIN SELECT 1; END"]
        );
        assert_eq!(
            pieces(lite, "CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; SELECT 2;"),
            ["CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; SELECT 2;"]
        );
    }

    #[test]
    fn sqlite_bracket_identifiers() {
        use TokenKind::*;
        let lite = Dialect::Sqlite;
        assert_eq!(kinds_in(lite, "[a;b]"), [(QuotedIdent, "[a;b]")]);
        assert_eq!(kinds_in(lite, "[a\"]]"), [(QuotedIdent, "[a\"]"), (Other, "]")]);
        assert_eq!(kinds_in(lite, "[abc"), [(QuotedIdent, "[abc")]);
        assert_eq!(kinds_in(lite, "`a``;b` X'0A;' x"), [(QuotedIdent, "`a``;b`"), (String, "X'0A;'"), (Ident, "x")]);
        assert_eq!(
            kinds_in(lite, "\"a;b\" 0xFF /* a /* b */ c"),
            [(QuotedIdent, "\"a;b\""), (Number, "0xFF"), (Comment, "/* a /* b */"), (Ident, "c")]
        );
        assert_eq!(kinds_in(lite, "a # b"), [(Ident, "a"), (Operator, "#"), (Ident, "b")]);
        assert_eq!(kinds_in(Dialect::Postgres, "a[1]"), [(Ident, "a"), (Other, "["), (Number, "1"), (Other, "]")]);
        assert_eq!(pieces(lite, "select [a;b]; select 2"), ["select [a;b]", "select 2"]);
    }

    #[test]
    fn keywords_per_dialect() {
        use TokenKind::*;
        assert_eq!(kinds_in(Dialect::MySql, "select accessible pragma"), [(Keyword, "select"), (Keyword, "accessible"), (Ident, "pragma")]);
        assert_eq!(kinds_in(Dialect::Sqlite, "select pragma accessible"), [(Keyword, "select"), (Keyword, "pragma"), (Ident, "accessible")]);
        assert_eq!(kinds_in(Dialect::MySql, "MASTER_SSL_VERIFY_SERVER_CERT"), [(Keyword, "MASTER_SSL_VERIFY_SERVER_CERT")]);
        assert_eq!(kinds_in(Dialect::Postgres, "accessible"), [(Ident, "accessible")]);
    }

    proptest! {
        #[test]
        fn never_panics_and_ranges_are_in_bounds(d in dialects(), s in ".{0,400}") {
            for r in statements(d, &s) { prop_assert!(r.end <= s.len() && s.is_char_boundary(r.start) && s.is_char_boundary(r.end)); }
            let mut at = 0;
            for k in tokenize(d, &s) { prop_assert_eq!(k.range.start, at); at = k.range.end; prop_assert!(s.is_char_boundary(at)); }
            prop_assert_eq!(at, s.len());
        }
        #[test]
        fn reach_never_passes_the_end_of_the_text(d in dialects(), s in "([a-zA-Z0-9 ;'\"`\\[\\]#$&+.*/\\\\\\n-]|\\$\\$|\\$1|1e\\+|0x|U&|é){0,60}") {
            let toks = tokenize(d, &s);
            let mut last = 0;
            for (k, t) in toks.iter().enumerate() {
                let r = reach(d, &toks, k, &s);
                prop_assert!(r <= s.len() && r >= t.range.end && r >= last, "{k} {r}");
                last = r;
            }
            prop_assert!(reach(d, &toks, toks.len(), &s) <= s.len());
        }
        #[test]
        fn sqlish_input_never_panics_in_any_dialect(d in dialects(), s in "([a-zA-Z0-9 ;'\"`\\[\\]#$:=()@\\\\/*\\n\\r-]|DELIMITER |BEGIN |END |CASE |IF |LOOP |CREATE |TRIGGER |PROCEDURE |\\$\\$){0,80}") {
            let st = statements(d, &s);
            for w in st.windows(2) { prop_assert!(w[0].end <= w[1].start); }
            for r in &st { prop_assert!(s.get(r.clone()).is_some()); }
            for c in 0..=s.len() { prop_assert_eq!(statement_at(d, &s, c).is_some(), !st.is_empty()); }
        }
    }
}
