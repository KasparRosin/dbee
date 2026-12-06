//! JSON: one array of objects, one per row, each column's value by
//! its class. The value rules are the clipboard's too (`copy.rs` calls [`push_value`]), so a copy
//! and an export write a value alike.
//!
//! - NULL is `null`; a number column's value that is a JSON number is written as the server
//!   printed it, digit for digit (also one past a double's range, `1e400`), else as a string;
//!   a boolean column's `t`/`f`/`1`/`0`/`true`/`false` is `true` or `false`, else a string;
//! - a JSON column's value that is valid JSON nests as JSON, as the server printed it: a value
//!   that is not valid JSON is a string. The check is [`crate::json::is_valid`], which keeps its
//!   own stack: hostile nesting is never recursed into;
//! - everything else (text, dates, binary as the engine prints it) is a string, escaped as JSON
//!   asks: `"`, `\` and every control character; a long one a piece at a time.
//!
//! UTF-8, no byte order mark.

use std::io::Read;

use super::Sink;
use super::read::{Input, RawValue, ReadError, ReadErrorKind, ReadLimits, Taken};
use crate::cell::{Cell, Column, TypeClass};

/// Writes a JSON array of objects: [`JsonWriter::start`] once with the columns, [`JsonWriter::row`]
/// per row, [`JsonWriter::finish`] at the end. The text is
///
/// ```text
/// [
///   {"id": 1, "name": "Ann"},
///   {"id": 2, "name": null}
/// ]
/// ```
///
/// with a line break at its end; with no rows, `[]` and a line break.
#[derive(Clone, Debug, Default)]
pub struct JsonWriter {
    object: ObjectWriter,
    rows: u64,
}

impl JsonWriter {
    pub fn new(columns: &[Column]) -> JsonWriter {
        JsonWriter { object: ObjectWriter::new(columns), rows: 0 }
    }

    pub fn start<S: Sink>(&mut self, out: &mut S) -> Result<(), S::Error> {
        out.push_byte(b'[')
    }

    pub fn row<S: Sink>(&mut self, out: &mut S, cells: &[Cell]) -> Result<(), S::Error> {
        out.push_str(if self.rows == 0 { "\n  " } else { ",\n  " })?;
        self.rows = self.rows.saturating_add(1);
        self.object.write(out, cells)
    }

    pub fn finish<S: Sink>(&mut self, out: &mut S) -> Result<(), S::Error> {
        out.push_str(if self.rows == 0 { "]\n" } else { "\n]\n" })
    }
}

/// One row as a JSON object on one line, the columns' names made once.
#[derive(Clone, Debug, Default)]
pub struct ObjectWriter {
    names: Vec<String>,
    classes: Vec<TypeClass>,
}

impl ObjectWriter {
    pub fn new(columns: &[Column]) -> ObjectWriter {
        ObjectWriter { names: columns.iter().map(|c| string(&c.name)).collect(), classes: columns.iter().map(|c| c.class).collect() }
    }

    /// `{"name": value, …}`: every column, the row's cells, `null` for those a short row lacks;
    /// cells past the columns are left out.
    pub fn write<S: Sink>(&self, out: &mut S, cells: &[Cell]) -> Result<(), S::Error> {
        self.write_fields(out, |f| cells.iter().try_for_each(|c| f(c.as_deref())))
    }

    /// [`ObjectWriter::write`] of the cells `each` calls the function it is given with, in turn,
    /// stopping at its first error.
    pub fn write_fields<S: Sink>(
        &self,
        out: &mut S,
        each: impl FnOnce(&mut dyn FnMut(Option<&str>) -> Result<(), S::Error>) -> Result<(), S::Error>,
    ) -> Result<(), S::Error> {
        out.push_byte(b'{')?;
        let mut i = 0usize;
        each(&mut |v| self.field(out, &mut i, v))?;
        while i < self.names.len() {
            self.field(out, &mut i, None)?;
        }
        out.push_byte(b'}')
    }

    /// Field `i` with value `v`, then the next; past the columns nothing is written.
    fn field<S: Sink>(&self, out: &mut S, i: &mut usize, v: Option<&str>) -> Result<(), S::Error> {
        if let (Some(name), Some(class)) = (self.names.get(*i), self.classes.get(*i)) {
            if *i > 0 {
                out.push_str(", ")?;
            }
            out.push_str(name)?;
            out.push_str(": ")?;
            push_value(out, *class, v)?;
        }
        *i = i.saturating_add(1);
        Ok(())
    }
}

/// `s` as a JSON string, quotes included.
pub fn string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// A cell of a column of `class` as a JSON value, by the rules of this module.
pub fn push_value<S: Sink>(out: &mut S, class: TypeClass, v: Option<&str>) -> Result<(), S::Error> {
    let Some(text) = v else { return out.push_str("null") };
    match class {
        TypeClass::Number if is_number(text) => out.push_str(text),
        TypeClass::Bool => match boolean(text) {
            Some(b) => out.push_str(if b { "true" } else { "false" }),
            None => push_string(out, text),
        },
        // A valid JSON text holds a raw CR or LF only between its tokens, where a space means the
        // same: written as one, so a value never splits a JSON Lines record (or forges one).
        TypeClass::Json if crate::json::is_valid(text) && text.contains(['\r', '\n']) => out.push_str(&text.replace(['\r', '\n'], " ")),
        TypeClass::Json if crate::json::is_valid(text) => out.push_str(text),
        _ => push_string(out, text),
    }
}

/// A boolean as the engines print it: Postgres `t`/`f`, MySQL and SQLite `1`/`0`, or the words.
pub fn boolean(text: &str) -> Option<bool> {
    match text {
        "t" | "true" | "1" => Some(true),
        "f" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// `s` is one JSON number, with nothing around it: `-1.5e3`, also one no double holds.
pub fn is_number(s: &str) -> bool {
    s.trim() == s && s.starts_with(|c: char| c == '-' || c.is_ascii_digit()) && crate::json::is_valid(s)
}

/// The most of a string escaped at once.
pub const ESCAPE_CHUNK: usize = 64 * 1024;

/// `s` as a JSON string, escaped a piece at a time (escaping is the same piece by piece), so a
/// long string never needs a second copy of itself.
pub fn push_string<S: Sink>(out: &mut S, s: &str) -> Result<(), S::Error> {
    out.push_byte(b'"')?;
    let mut rest = s;
    while !rest.is_empty() {
        let mut end = rest.len().min(ESCAPE_CHUNK);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (piece, tail) = rest.split_at_checked(end).filter(|(p, _)| !p.is_empty()).unwrap_or((rest, ""));
        let escaped = string(piece);
        // Without its quotes.
        out.push_str(escaped.get(1..escaped.len().saturating_sub(1)).unwrap_or_default())?;
        rest = tail;
    }
    out.push_byte(b'"')
}

/// One JSON record: its 1-based number, the line it starts on, and its keys and values in the
/// object's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonRecord {
    pub row: u64,
    pub line: u64,
    pub fields: Vec<(String, RawValue)>,
}

/// Reads a JSON file that is one array of objects, an object at a time, nothing more of the file
/// held than one object and a chunk of bytes. A string is unescaped ([`RawValue::Text`]); a number
/// is kept as written ([`RawValue::Number`]), so no digit is lost; a nested object or array is kept
/// as written ([`RawValue::Json`]), checked as JSON and its nesting capped
/// ([`ReadLimits::depth`], the array counting as 1). An element that is not an object, or an
/// object with a key twice, is an error that names the row.
pub struct JsonReader<R> {
    scanner: Scanner<R>,
    rows: u64,
    done: bool,
}

impl<R: Read> JsonReader<R> {
    /// The reader of `source`, its opening `[` read: [`ReadErrorKind::Empty`] for an empty file.
    pub fn new(source: R, limits: ReadLimits) -> Result<JsonReader<R>, ReadError> {
        let mut scanner = Scanner::new(source, limits)?;
        match scanner.skip_space(None)? {
            None => return Err(scanner.input.error(None, ReadErrorKind::Empty)),
            Some(b'[') => {
                scanner.input.next(None)?;
            }
            Some(_) => return Err(scanner.input.error(None, ReadErrorKind::Syntax("an array of objects (`[`)"))),
        }
        if limits.depth < 1 {
            return Err(scanner.input.error(None, ReadErrorKind::TooDeep { max: limits.depth }));
        }
        Ok(JsonReader { scanner, rows: 0, done: false })
    }

    /// The file started with a UTF-8 byte order mark.
    pub fn bom(&self) -> bool {
        self.scanner.input.bom()
    }

    /// The next object; `None` after the array's end, which must end the file.
    pub fn next_record(&mut self) -> Result<Option<JsonRecord>, ReadError> {
        if self.done {
            return Ok(None);
        }
        let row = self.rows.saturating_add(1);
        let s = &mut self.scanner;
        let next = s.skip_space(Some(row))?;
        let end = match (self.rows, next) {
            (_, Some(b']')) => true,
            (0, _) => false,
            (_, Some(b',')) => {
                s.input.next(Some(row))?;
                s.skip_space(Some(row))?;
                false
            }
            _ => return Err(s.input.error(Some(row), ReadErrorKind::Syntax("`,` or `]`"))),
        };
        if end {
            s.input.next(Some(row))?;
            if s.skip_space(None)?.is_some() {
                return Err(s.input.error(None, ReadErrorKind::Syntax("the end of the file after the array")));
            }
            self.done = true;
            return Ok(None);
        }
        let line = s.input.line();
        let fields = s.object(row, 2)?;
        self.rows = row;
        Ok(Some(JsonRecord { row, line, fields }))
    }
}

/// The JSON tokens the readers of [`JsonReader`] and JSON Lines share, over an [`Input`].
pub(crate) struct Scanner<R> {
    pub(crate) input: Input<R>,
    limits: ReadLimits,
    /// The last byte taken that was not space.
    last: Option<u8>,
}

impl<R: Read> Scanner<R> {
    pub(crate) fn new(source: R, limits: ReadLimits) -> Result<Scanner<R>, ReadError> {
        Ok(Scanner { input: Input::new(source)?, limits, last: None })
    }

    /// Takes the next byte, remembering it when it is not space.
    fn take(&mut self, row: Option<u64>) -> Result<Option<u8>, ReadError> {
        let b = self.input.next(row)?;
        if !matches!(b, Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.last = b;
        }
        Ok(b)
    }

    /// Skips JSON's spaces (space, tab, `\r`, `\n`); the next byte, not taken.
    pub(crate) fn skip_space(&mut self, row: Option<u64>) -> Result<Option<u8>, ReadError> {
        self.skip(row, b" \t\r\n")
    }

    /// Skips the bytes of `space`; the next byte, not taken.
    pub(crate) fn skip(&mut self, row: Option<u64>, space: &[u8]) -> Result<Option<u8>, ReadError> {
        loop {
            match self.input.peek()? {
                Some(b) if space.contains(&b) => {
                    self.input.next(row)?;
                }
                other => return Ok(other),
            }
        }
    }

    fn expect(&mut self, row: u64, b: u8, what: &'static str) -> Result<(), ReadError> {
        if self.input.peek()? != Some(b) {
            return Err(self.input.error(Some(row), ReadErrorKind::Syntax(what)));
        }
        self.take(Some(row))?;
        Ok(())
    }

    /// An object at nesting `depth` as a record's fields: each key and its value.
    pub(crate) fn object(&mut self, row: u64, depth: usize) -> Result<Vec<(String, RawValue)>, ReadError> {
        let r = Some(row);
        if self.input.peek()? != Some(b'{') {
            return Err(self.input.error(r, ReadErrorKind::NotAnObject));
        }
        if depth > self.limits.depth {
            return Err(self.input.error(r, ReadErrorKind::TooDeep { max: self.limits.depth }));
        }
        self.take(r)?;
        let mut fields: Vec<(String, RawValue)> = Vec::new();
        let mut bytes = 0usize;
        if self.skip_space(r)? == Some(b'}') {
            self.take(r)?;
            return Ok(fields);
        }
        loop {
            if fields.len() >= self.limits.columns {
                return Err(self.input.error(r, ReadErrorKind::TooManyColumns { max: self.limits.columns }));
            }
            if self.input.peek()? != Some(b'"') {
                return Err(self.input.error(r, ReadErrorKind::Syntax("a key in quotes")));
            }
            let left = self.limits.record.saturating_sub(bytes);
            let key = self.string(row, left)?;
            bytes = bytes.saturating_add(key.len());
            if fields.iter().any(|(k, _)| *k == key) {
                return Err(self.input.error(r, ReadErrorKind::DuplicateKey(key)));
            }
            self.skip_space(r)?;
            self.expect(row, b':', "`:`")?;
            self.skip_space(r)?;
            let left = self.limits.record.saturating_sub(bytes);
            let value = self.value(row, depth.saturating_add(1), left)?;
            bytes = bytes.saturating_add(value.text().map_or(0, str::len));
            fields.push((key, value));
            match self.skip_space(r)? {
                Some(b',') => {
                    self.take(r)?;
                    self.skip_space(r)?;
                }
                Some(b'}') => {
                    self.take(r)?;
                    return Ok(fields);
                }
                _ => return Err(self.input.error(r, ReadErrorKind::Syntax("`,` or `}`"))),
            }
        }
    }

    /// The cap a value of `left` bytes of its record runs into first, as an error.
    fn too_long(&self, row: u64, left: usize) -> ReadError {
        let kind = if left >= self.limits.value {
            ReadErrorKind::ValueTooLong { max: self.limits.value }
        } else {
            ReadErrorKind::RecordTooLong { max: self.limits.record }
        };
        self.input.error(Some(row), kind)
    }

    /// One value of an object at nesting `depth` (a nested object or array would be at it).
    fn value(&mut self, row: u64, depth: usize, left: usize) -> Result<RawValue, ReadError> {
        let r = Some(row);
        match self.input.peek()? {
            Some(b'"') => Ok(RawValue::Text(self.string(row, left)?)),
            Some(b'-' | b'0'..=b'9') => Ok(RawValue::Number(self.number(row, left)?)),
            Some(b't') => self.word(row, "true").map(|()| RawValue::Bool(true)),
            Some(b'f') => self.word(row, "false").map(|()| RawValue::Bool(false)),
            Some(b'n') => self.word(row, "null").map(|()| RawValue::Null),
            Some(b'{' | b'[') => Ok(RawValue::Json(self.nested(row, depth, left)?)),
            _ => Err(self.input.error(r, ReadErrorKind::Syntax("a value"))),
        }
    }

    fn word(&mut self, row: u64, word: &'static str) -> Result<(), ReadError> {
        for &b in word.as_bytes() {
            if self.input.peek()? != Some(b) {
                return Err(self.input.error(Some(row), ReadErrorKind::Syntax("a value")));
            }
            self.take(Some(row))?;
        }
        Ok(())
    }

    /// A string, its quotes taken, unescaped: at most `left` bytes once unescaped, and
    /// [`ReadLimits::value`].
    fn string(&mut self, row: u64, left: usize) -> Result<String, ReadError> {
        let r = Some(row);
        let max = left.min(self.limits.value);
        self.take(r)?;
        let mut text = Taken::new(max);
        let push = |text: &mut Taken, bytes: &[u8]| bytes.iter().all(|b| text.push(*b));
        loop {
            let Some(b) = self.take(r)? else { return Err(self.input.error(r, ReadErrorKind::Syntax("a closing quote"))) };
            let ok = match b {
                b'"' => return Ok(text.text()),
                b'\\' => {
                    let Some(e) = self.take(r)? else { return Err(self.input.error(r, ReadErrorKind::Syntax("an escape"))) };
                    let one = match e {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'/' => b'/',
                        b'b' => 0x08,
                        b'f' => 0x0C,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'u' => {
                            let c = self.escaped_char(row)?;
                            let mut utf8 = [0u8; 4];
                            if !push(&mut text, c.encode_utf8(&mut utf8).as_bytes()) {
                                return Err(self.too_long(row, left));
                            }
                            continue;
                        }
                        _ => return Err(self.input.error(r, ReadErrorKind::Syntax("an escape (`\\\"`, `\\\\`, `\\n`, `\\u0041`, …)"))),
                    };
                    text.push(one)
                }
                0x00..=0x1F => return Err(self.input.error(r, ReadErrorKind::Syntax("a control character escaped"))),
                b => text.push(b),
            };
            if !ok {
                return Err(self.too_long(row, left));
            }
        }
    }

    /// The character of a `\u` escape after its `\u`, a surrogate pair's two escapes as one.
    fn escaped_char(&mut self, row: u64) -> Result<char, ReadError> {
        let bad = |s: &Self| s.input.error(Some(row), ReadErrorKind::Syntax("a `\\u` escape of four hex digits, a surrogate pair whole"));
        let first = self.hex4(row)?;
        let code = match first {
            0xD800..=0xDBFF => {
                if self.take(Some(row))? != Some(b'\\') || self.take(Some(row))? != Some(b'u') {
                    return Err(bad(self));
                }
                let second = self.hex4(row)?;
                if !(0xDC00..=0xDFFF).contains(&second) {
                    return Err(bad(self));
                }
                0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
            }
            0xDC00..=0xDFFF => return Err(bad(self)),
            c => c,
        };
        char::from_u32(code).ok_or_else(|| bad(self))
    }

    fn hex4(&mut self, row: u64) -> Result<u32, ReadError> {
        let mut n = 0u32;
        for _ in 0..4 {
            let digit = self.take(Some(row))?.and_then(|b| char::from(b).to_digit(16));
            let Some(d) = digit else {
                return Err(self.input.error(Some(row), ReadErrorKind::Syntax("a `\\u` escape of four hex digits, a surrogate pair whole")));
            };
            n = n * 16 + d;
        }
        Ok(n)
    }

    /// A number as written, checked against JSON's grammar.
    fn number(&mut self, row: u64, left: usize) -> Result<String, ReadError> {
        let mut text = Taken::new(left.min(self.limits.value));
        let bad = |s: &Self| s.input.error(Some(row), ReadErrorKind::Syntax("a number"));
        if self.input.peek()? == Some(b'-') {
            self.push_taken(row, &mut text, left)?;
        }
        match self.input.peek()? {
            Some(b'0') => self.push_taken(row, &mut text, left)?,
            Some(b'1'..=b'9') => {
                self.digits(row, &mut text, left)?;
            }
            _ => return Err(bad(self)),
        }
        if self.input.peek()? == Some(b'.') {
            self.push_taken(row, &mut text, left)?;
            if self.digits(row, &mut text, left)? == 0 {
                return Err(bad(self));
            }
        }
        if matches!(self.input.peek()?, Some(b'e' | b'E')) {
            self.push_taken(row, &mut text, left)?;
            if matches!(self.input.peek()?, Some(b'+' | b'-')) {
                self.push_taken(row, &mut text, left)?;
            }
            if self.digits(row, &mut text, left)? == 0 {
                return Err(bad(self));
            }
        }
        Ok(text.text())
    }

    /// Takes the digits that come next into `text`; how many.
    fn digits(&mut self, row: u64, text: &mut Taken, left: usize) -> Result<usize, ReadError> {
        let mut n = 0usize;
        while matches!(self.input.peek()?, Some(b'0'..=b'9')) {
            self.push_taken(row, text, left)?;
            n = n.saturating_add(1);
        }
        Ok(n)
    }

    /// A nested object or array at nesting `depth`, kept as written and checked as JSON, without
    /// recursion: the open containers are a stack of at most [`ReadLimits::depth`].
    fn nested(&mut self, row: u64, depth: usize, left: usize) -> Result<String, ReadError> {
        let r = Some(row);
        let max = left.min(self.limits.value);
        let mut text = Taken::new(max);
        // The containers open: `}` or `]`, and whether a value is due next (after `[`, `,` or `:`).
        let mut open: Vec<u8> = Vec::new();
        let mut want_value = true;
        loop {
            let b = match self.input.peek()? {
                Some(b' ' | b'\t' | b'\r' | b'\n') => {
                    let b = self.take(r)?.unwrap_or(b' ');
                    if !text.push(b) {
                        return Err(self.too_long(row, left));
                    }
                    continue;
                }
                Some(b) => b,
                None => return Err(self.input.error(r, ReadErrorKind::Syntax("the end of the nested value"))),
            };
            let closes = open.last().copied();
            match b {
                b'{' | b'[' if want_value => {
                    if depth.saturating_add(open.len()) > self.limits.depth {
                        return Err(self.input.error(r, ReadErrorKind::TooDeep { max: self.limits.depth }));
                    }
                    open.push(if b == b'{' { b'}' } else { b']' });
                    self.push_taken(row, &mut text, left)?;
                    // An object's first token is a key or `}`; an array's a value or `]`.
                    if b == b'{' {
                        if self.skip_into(row, &mut text, left)? == Some(b'}') {
                            continue;
                        }
                        self.key(row, &mut text, left)?;
                    }
                    want_value = true;
                }
                b'}' | b']' if Some(b) == closes && (!want_value || self.last == Some(if b == b'}' { b'{' } else { b'[' })) => {
                    open.pop();
                    self.push_taken(row, &mut text, left)?;
                    want_value = false;
                    if open.is_empty() {
                        return Ok(text.text());
                    }
                }
                b',' if !want_value && closes.is_some() => {
                    self.push_taken(row, &mut text, left)?;
                    if closes == Some(b'}') {
                        self.skip_into(row, &mut text, left)?;
                        self.key(row, &mut text, left)?;
                    }
                    want_value = true;
                }
                b'"' if want_value => {
                    self.string_into(row, &mut text, left)?;
                    want_value = false;
                }
                b'-' | b'0'..=b'9' if want_value => {
                    let n = self.number(row, left.saturating_sub(text.bytes.len()))?;
                    if !n.bytes().all(|b| text.push(b)) {
                        return Err(self.too_long(row, left));
                    }
                    want_value = false;
                }
                b't' | b'f' | b'n' if want_value => {
                    let word = match b {
                        b't' => "true",
                        b'f' => "false",
                        _ => "null",
                    };
                    self.word(row, word)?;
                    if !word.bytes().all(|b| text.push(b)) {
                        return Err(self.too_long(row, left));
                    }
                    want_value = false;
                }
                _ => return Err(self.input.error(r, ReadErrorKind::Syntax(if want_value { "a value" } else { "`,` or the container's end" }))),
            }
        }
    }

    /// Takes the next byte into `text`.
    fn push_taken(&mut self, row: u64, text: &mut Taken, left: usize) -> Result<(), ReadError> {
        if let Some(b) = self.take(Some(row))?
            && !text.push(b)
        {
            return Err(self.too_long(row, left));
        }
        Ok(())
    }

    /// Skips space into `text`; the next byte, not taken.
    fn skip_into(&mut self, row: u64, text: &mut Taken, left: usize) -> Result<Option<u8>, ReadError> {
        loop {
            match self.input.peek()? {
                Some(b' ' | b'\t' | b'\r' | b'\n') => self.push_taken(row, text, left)?,
                other => return Ok(other),
            }
        }
    }

    /// A nested object's key, the space around it and its `:`, into `text`.
    fn key(&mut self, row: u64, text: &mut Taken, left: usize) -> Result<(), ReadError> {
        if self.input.peek()? != Some(b'"') {
            return Err(self.input.error(Some(row), ReadErrorKind::Syntax("a key in quotes")));
        }
        self.string_into(row, text, left)?;
        if self.skip_into(row, text, left)? != Some(b':') {
            return Err(self.input.error(Some(row), ReadErrorKind::Syntax("`:`")));
        }
        self.push_taken(row, text, left)?;
        Ok(())
    }

    /// A string as written, escapes and all, into `text`, checked as JSON.
    fn string_into(&mut self, row: u64, text: &mut Taken, left: usize) -> Result<(), ReadError> {
        let r = Some(row);
        self.push_taken(row, text, left)?;
        loop {
            match self.input.peek()? {
                None => return Err(self.input.error(r, ReadErrorKind::Syntax("a closing quote"))),
                Some(b'"') => return self.push_taken(row, text, left),
                Some(0x00..=0x1F) => return Err(self.input.error(r, ReadErrorKind::Syntax("a control character escaped"))),
                Some(b'\\') => {
                    self.push_taken(row, text, left)?;
                    match self.input.peek()? {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => self.push_taken(row, text, left)?,
                        Some(b'u') => {
                            self.push_taken(row, text, left)?;
                            for _ in 0..4 {
                                if !matches!(self.input.peek()?, Some(b) if b.is_ascii_hexdigit()) {
                                    return Err(self.input.error(r, ReadErrorKind::Syntax("a `\\u` escape of four hex digits")));
                                }
                                self.push_taken(row, text, left)?;
                            }
                        }
                        _ => return Err(self.input.error(r, ReadErrorKind::Syntax("an escape (`\\\"`, `\\\\`, `\\n`, `\\u0041`, …)"))),
                    }
                }
                Some(_) => self.push_taken(row, text, left)?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    pub(crate) fn column(name: &str, class: TypeClass) -> Column {
        Column { name: name.into(), class, ..Column::default() }
    }

    fn cells(row: &[Option<&str>]) -> Vec<Cell> {
        row.iter().map(|v| v.map(str::to_owned)).collect()
    }

    fn json(columns: &[Column], rows: &[Vec<Option<&str>>]) -> String {
        let mut w = JsonWriter::new(columns);
        let mut out = String::new();
        let Ok(()) = w.start(&mut out);
        for row in rows {
            let Ok(()) = w.row(&mut out, &cells(row));
        }
        let Ok(()) = w.finish(&mut out);
        out
    }

    #[test]
    fn json_array_of_objects_with_nested_json_columns() {
        let columns =
            [column("id", TypeClass::Number), column("doc", TypeClass::Json), column("name", TypeClass::Text), column("ok", TypeClass::Bool)];
        let text = json(
            &columns,
            &[
                vec![Some("1"), Some(r#"{"a": [1, 2.50, {"b": null}]}"#), Some("Ann"), Some("t")],
                vec![Some("2"), Some("[]"), Some("say \"hi\""), Some("0")],
            ],
        );
        assert_eq!(
            text,
            "[\n  {\"id\": 1, \"doc\": {\"a\": [1, 2.50, {\"b\": null}]}, \"name\": \"Ann\", \"ok\": true},\n  {\"id\": 2, \"doc\": [], \"name\": \"say \\\"hi\\\"\", \"ok\": false}\n]\n"
        );
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed[0]["doc"]["a"][2]["b"], serde_json::Value::Null, "nested, not a string");
        // No rows: an empty array.
        assert_eq!(json(&columns, &[]), "[]\n");
        assert!(!text.starts_with('\u{feff}'), "no byte order mark");
    }

    #[test]
    fn json_null_and_empty_string() {
        let columns = [column("t", TypeClass::Text), column("n", TypeClass::Number), column("j", TypeClass::Json), column("b", TypeClass::Bool)];
        let text = json(&columns, &[vec![None, None, None, None], vec![Some(""), Some(""), Some(""), Some("")]]);
        assert_eq!(text, "[\n  {\"t\": null, \"n\": null, \"j\": null, \"b\": null},\n  {\"t\": \"\", \"n\": \"\", \"j\": \"\", \"b\": \"\"}\n]\n");
        // A short row's missing cells are null.
        assert_eq!(json(&columns[..2], &[vec![Some("x")]]), "[\n  {\"t\": \"x\", \"n\": null}\n]\n");
    }

    #[test]
    fn json_hostile_values() {
        let columns = [column("j", TypeClass::Json), column("n", TypeClass::Number), column("t", TypeClass::Text)];
        let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
        let long = "é\"\\".repeat(100_000);
        let rows = [
            // Not valid JSON in a JSON column: a string.
            vec![Some("{\"a\": "), Some("1e400"), Some("tab\there\u{0}nul\u{1f}")],
            // Deep nesting: kept as it is, never recursed into.
            vec![Some(deep.as_str()), Some("-12345678901234567890.0123456789012345678901"), Some(long.as_str())],
            // Not numbers in a number column: strings.
            vec![Some("NaN"), Some("Infinity"), Some("007")],
            // JSON with space around it is still JSON; a number with space is not a number.
            vec![Some(" 1"), Some(" 1"), Some("\u{2028}")],
        ];
        let text = json(&columns, &rows);
        assert!(
            text.contains("{\"j\": \"{\\\"a\\\": \", \"n\": 1e400, \"t\": \"tab\\there\\u0000nul\\u001f\"}"),
            "{}",
            text.get(..200).unwrap_or_default()
        );
        assert!(text.contains(&format!("{{\"j\": {deep}, \"n\": -12345678901234567890.0123456789012345678901, ")));
        assert!(text.contains(&string(&long)));
        assert!(text.contains("{\"j\": \"NaN\", \"n\": \"Infinity\", \"t\": \"007\"}"));
        assert!(text.contains("{\"j\":  1, \"n\": \" 1\", "), "{text:?}");
        assert!(crate::json::is_valid(text.trim_end()), "the file is valid JSON");
    }

    fn read_array(text: &str, limits: ReadLimits) -> Result<Vec<JsonRecord>, ReadError> {
        let mut r = JsonReader::new(text.as_bytes(), limits)?;
        let mut records = Vec::new();
        while let Some(rec) = r.next_record()? {
            records.push(rec);
        }
        Ok(records)
    }

    fn field(k: &str, v: RawValue) -> (String, RawValue) {
        (k.to_owned(), v)
    }

    #[test]
    fn json_scanner_finds_elements_and_caps_depth() {
        let text = "\u{feff} [\n  {\"id\": 1, \"name\": \"Ann \\\"A\\\" \\u00e9\\ud83d\\udc19\", \"doc\": {\"a\": [1, {\"b\": null}], \"c\": \"}]\"}},\n  {\"id\": 2, \"ok\": true, \"no\": false, \"none\": null, \"list\": [ ], \"empty\": \"\"},\n  {}\n]\n";
        let records = read_array(text, ReadLimits::FILE).unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!((records[0].row, records[0].line), (1, 2));
        assert_eq!(
            records[0].fields,
            [
                field("id", RawValue::Number("1".into())),
                field("name", RawValue::Text("Ann \"A\" é🐙".into())),
                field("doc", RawValue::Json("{\"a\": [1, {\"b\": null}], \"c\": \"}]\"}".into())),
            ]
        );
        assert_eq!(
            records[1].fields,
            [
                field("id", RawValue::Number("2".into())),
                field("ok", RawValue::Bool(true)),
                field("no", RawValue::Bool(false)),
                field("none", RawValue::Null),
                field("list", RawValue::Json("[ ]".into())),
                field("empty", RawValue::Text(String::new())),
            ]
        );
        assert_eq!((records[2].row, records[2].line, records[2].fields.len()), (3, 4, 0));
        assert!(JsonReader::new(text.as_bytes(), ReadLimits::FILE).unwrap().bom());
        assert!(read_array("[]", ReadLimits::FILE).unwrap().is_empty());
        // Nesting: the array is 1, its objects 2, a value in them 3.
        let limits = ReadLimits { depth: 4, ..ReadLimits::FILE };
        assert!(read_array(r#"[{"a": [[1]]}]"#, limits).is_ok());
        let e = read_array(r#"[{"a": 1}, {"a": [[[1]]]}]"#, limits).unwrap_err();
        assert_eq!((e.row, e.kind), (Some(2), ReadErrorKind::TooDeep { max: 4 }));
        assert!(read_array(r#"[{"a": {"b": {"c": 1}}}]"#, limits).is_ok());
        assert_eq!(read_array(r#"[{"a": {"b": {"c": {"d": 1}}}}]"#, limits).unwrap_err().kind, ReadErrorKind::TooDeep { max: 4 });
        // Hostile nesting is refused at the cap, never recursed into.
        let deep = format!("[{{\"a\": {}{}}}]", "[".repeat(1_000_000), "]".repeat(1_000_000));
        assert_eq!(read_array(&deep, ReadLimits::FILE).unwrap_err().kind, ReadErrorKind::TooDeep { max: 128 });
        // What is not an array of objects, with where it is.
        for (text, row, want) in [
            ("", None, ReadErrorKind::Empty),
            ("{\"a\": 1}", None, ReadErrorKind::Syntax("an array of objects (`[`)")),
            ("[1]", Some(1), ReadErrorKind::NotAnObject),
            ("[{\"a\": 1},]", Some(2), ReadErrorKind::NotAnObject),
            ("[{\"a\": 1} {\"a\": 2}]", Some(2), ReadErrorKind::Syntax("`,` or `]`")),
            ("[{\"a\": 1, \"a\": 2}]", Some(1), ReadErrorKind::DuplicateKey("a".into())),
            ("[{\"a\": 1}] x", None, ReadErrorKind::Syntax("the end of the file after the array")),
            ("[{\"a\": [1,]}]", Some(1), ReadErrorKind::Syntax("a value")),
            ("[{\"a\": {\"b\" 1}}]", Some(1), ReadErrorKind::Syntax("`:`")),
            ("[{\"a\": 01}]", Some(1), ReadErrorKind::Syntax("`,` or `}`")),
            ("[{\"a\": 1.}]", Some(1), ReadErrorKind::Syntax("a number")),
            ("[{\"a\": \"tab\there\"}]", Some(1), ReadErrorKind::Syntax("a control character escaped")),
            ("[{\"a\": \"\\ud800\"}]", Some(1), ReadErrorKind::Syntax("a `\\u` escape of four hex digits, a surrogate pair whole")),
            ("[{\"a\": tru}]", Some(1), ReadErrorKind::Syntax("a value")),
            ("[{\"a\": 1}", Some(2), ReadErrorKind::Syntax("`,` or `]`")),
        ] {
            let e = read_array(text, ReadLimits::FILE).unwrap_err();
            assert_eq!((e.row, e.kind), (row, want), "{text}");
        }
        // A key or a value over its cap, and a record over its own.
        let limits = ReadLimits { value: 4, record: 12, columns: 2, depth: 8 };
        assert!(read_array(r#"[{"ab": "1234", "cd": [1]}]"#, limits).is_ok());
        assert_eq!(read_array(r#"[{"a": "12345"}]"#, limits).unwrap_err().kind, ReadErrorKind::ValueTooLong { max: 4 });
        assert_eq!(read_array(r#"[{"a": [1, 2, 3]}]"#, limits).unwrap_err().kind, ReadErrorKind::ValueTooLong { max: 4 });
        assert_eq!(read_array(r#"[{"abc": "1234", "de": "1234"}]"#, limits).unwrap_err().kind, ReadErrorKind::RecordTooLong { max: 12 });
        assert_eq!(read_array(r#"[{"a": 1, "b": 2, "c": 3}]"#, limits).unwrap_err().kind, ReadErrorKind::TooManyColumns { max: 2 });
    }

    #[test]
    fn json_numbers_stay_exact() {
        let text = r#"[{"n": 12345678901234567890.123456789, "e": -1.5E+400, "z": -0, "i": 9007199254740993}]"#;
        let records = read_array(text, ReadLimits::FILE).unwrap();
        let numbers: Vec<Option<&str>> = records[0].fields.iter().map(|(_, v)| v.text()).collect();
        assert_eq!(numbers, [Some("12345678901234567890.123456789"), Some("-1.5E+400"), Some("-0"), Some("9007199254740993")]);
        assert!(records[0].fields.iter().all(|(_, v)| matches!(v, RawValue::Number(_))));
        // Inside nested JSON too, as written.
        let records = read_array(r#"[{"j": {"n": 0.10000000000000000000001}}]"#, ReadLimits::FILE).unwrap();
        assert_eq!(records[0].fields[0].1, RawValue::Json(r#"{"n": 0.10000000000000000000001}"#.into()));
    }

    proptest! {
        /// Any bytes, small caps: an answer, never a panic.
        #[test]
        fn json_reader_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..300)) {
            let limits = ReadLimits { value: 16, record: 40, columns: 4, depth: 4 };
            if let Ok(mut r) = JsonReader::new(&bytes[..], limits) {
                while let Ok(Some(rec)) = r.next_record() {
                    prop_assert!(rec.fields.len() <= 4);
                }
            }
        }

        /// JSON-ish pieces put together at random: never a panic.
        #[test]
        fn json_reader_never_panics_on_near_json(pieces in prop::collection::vec(prop::sample::select(vec![
            "[", "]", "{", "}", ",", ":", "\"k\"", "\"\\u00e9\"", "\"\\ud83d\\udc19\"", "\"\\ud83d\"", "1", "-0.5e3", "true", "null", " ", "\n", "\"", "\\",
        ]), 0..60)) {
            let text: String = pieces.concat();
            let limits = ReadLimits { value: 32, record: 64, columns: 4, depth: 6 };
            if let Ok(mut r) = JsonReader::new(text.as_bytes(), limits) {
                while let Ok(Some(_)) = r.next_record() {}
            }
        }

        /// What the writer writes, the reader reads back: text columns' values, NULL and `""`
        /// kept apart.
        #[test]
        fn json_written_reads_back(rows in prop::collection::vec(prop::collection::vec(prop::option::of(".{0,20}"), 3), 0..6)) {
            let columns = [column("a", TypeClass::Text), column("b", TypeClass::Text), column("c", TypeClass::Text)];
            let mut w = JsonWriter::new(&columns);
            let mut out = String::new();
            let Ok(()) = w.start(&mut out);
            for row in &rows {
                let Ok(()) = w.row(&mut out, row);
            }
            let Ok(()) = w.finish(&mut out);
            let back = read_array(&out, ReadLimits::FILE).unwrap();
            let values: Vec<Vec<Option<String>>> = back.iter().map(|r| r.fields.iter().map(|(_, v)| v.text().map(str::to_owned)).collect()).collect();
            prop_assert_eq!(values, rows);
        }
    }

    proptest! {
        #[test]
        fn json_writer_never_panics(
            classes in proptest::collection::vec(0u8..8, 0..6),
            rows in proptest::collection::vec(proptest::collection::vec(proptest::option::of(".{0,40}"), 0..8), 0..6),
        ) {
            let all = [TypeClass::Number, TypeClass::Bool, TypeClass::Text, TypeClass::LongText, TypeClass::Json, TypeClass::DateTime, TypeClass::Binary, TypeClass::Other];
            let columns: Vec<Column> = classes.iter().enumerate().map(|(i, c)| column(&format!("c{i}"), all[usize::from(*c)])).collect();
            let mut w = JsonWriter::new(&columns);
            let mut out = String::new();
            let Ok(()) = w.start(&mut out);
            for row in &rows {
                let row: Vec<Cell> = row.clone();
                let Ok(()) = w.row(&mut out, &row);
            }
            let Ok(()) = w.finish(&mut out);
            prop_assert!(crate::json::is_valid(out.trim_end()), "{}", out);
        }
    }
}
