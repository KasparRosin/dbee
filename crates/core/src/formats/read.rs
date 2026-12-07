//! What the file readers share: the bytes of a file read a chunk at a time, checked as UTF-8 and
//! counted in lines as they go ([`Input`]), the caps every reader keeps ([`ReadLimits`]), a value
//! as the file holds it ([`RawValue`]) and where a file could not be read ([`ReadError`]).
//!
//! A byte order mark at the start of a UTF-8 file is skipped. A file that starts with a UTF-16 byte
//! order mark is refused here: it is read once its encoding is decoded first.

use std::fmt;
use std::io::{ErrorKind, Read};

/// A value as a file holds it, before it is converted to a column's type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawValue {
    /// A bare empty CSV field, or JSON `null`.
    Null,
    /// A CSV field (a quoted `""` is the empty text), or a JSON string, unescaped.
    Text(String),
    /// A JSON number, exactly as written: `12345678901234567890.123456789` stays all its digits.
    Number(String),
    /// JSON `true` or `false`.
    Bool(bool),
    /// A JSON object or array, exactly as written.
    Json(String),
}

impl RawValue {
    /// The value's text: a string unescaped, a number or nested JSON as written, `true`/`false`;
    /// `None` for NULL.
    pub fn text(&self) -> Option<&str> {
        match self {
            RawValue::Null => None,
            RawValue::Text(t) | RawValue::Number(t) | RawValue::Json(t) => Some(t),
            RawValue::Bool(b) => Some(if *b { "true" } else { "false" }),
        }
    }
}

/// The caps a reader holds a file to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadLimits {
    /// The most bytes one value may hold (a CSV field, a JSON string, number or nested value).
    pub value: usize,
    /// The most bytes one record may hold, all its values (and a JSON record's keys) together.
    pub record: usize,
    /// The most values one record may hold.
    pub columns: usize,
    /// The deepest JSON nesting, the file's own array or object counting as 1.
    pub depth: usize,
}

impl ReadLimits {
    /// The caps an import reads a file with.
    pub const FILE: ReadLimits = ReadLimits { value: 256 * 1024 * 1024, record: 256 * 1024 * 1024, columns: 10_000, depth: 128 };
}

impl Default for ReadLimits {
    fn default() -> ReadLimits {
        ReadLimits::FILE
    }
}

/// Why a file could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadErrorKind {
    /// The file could not be read (the operating system's message).
    Io(String),
    /// A byte that is not part of UTF-8 text.
    NotUtf8,
    /// A character the file's chosen encoding (named) does not hold.
    NotInEncoding(&'static str),
    /// The file ends in the middle of a character of its encoding (named): a cut file, not
    /// another encoding.
    Cut(&'static str),
    /// The file starts with a UTF-16 byte order mark.
    Utf16,
    /// Nothing in the file: no header, no array, no object.
    Empty,
    /// A value longer than [`ReadLimits::value`].
    ValueTooLong { max: usize },
    /// A record longer than [`ReadLimits::record`].
    RecordTooLong { max: usize },
    /// More values in a record than [`ReadLimits::columns`].
    TooManyColumns { max: usize },
    /// JSON nested deeper than [`ReadLimits::depth`].
    TooDeep { max: usize },
    /// A CSV record whose field count is not the header's.
    Ragged { expected: usize, found: usize },
    /// A quoted CSV field still open at the end of the file, opened on the file's last line: the
    /// file was cut.
    OpenQuote,
    /// A quoted CSV field still open at the end of the file, with whole lines after its quote: a
    /// quote that is never closed, not a cut file.
    UnclosedQuote,
    /// Text after a CSV field's closing quote, before the delimiter.
    AfterQuote,
    /// A JSON object that has the same key twice.
    DuplicateKey(String),
    /// A JSON record that is not an object.
    NotAnObject,
    /// A JSON record with a key that the records read to find the file's columns do not have:
    /// no column takes its value.
    UnknownKey(String),
    /// Text that is not JSON where JSON was due (what was expected).
    Syntax(&'static str),
}

/// Where a file could not be read and why: the record (1-based, the CSV header not counted; `None`
/// before the first, as in the header), the line, and the byte in that line (both 1-based), as the
/// import page shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadError {
    pub row: Option<u64>,
    pub line: u64,
    pub byte: u64,
    pub kind: ReadErrorKind,
}

impl ReadError {
    /// Why the file could not be read, without where: [`ReadError::row`], `line` and `byte` say that.
    pub fn what(&self) -> String {
        let full = self.to_string();
        let place = match self.row {
            Some(row) => format!(" (row {row}, line {}, byte {})", self.line, self.byte),
            None => format!(" (line {}, byte {})", self.line, self.byte),
        };
        full.strip_suffix(place.as_str()).map_or_else(|| full.clone(), str::to_owned)
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ReadErrorKind as K;
        match &self.kind {
            K::Io(e) => return write!(f, "the file could not be read: {e}"),
            K::NotUtf8 => f.write_str("a byte is not UTF-8 text: choose the file's encoding")?,
            K::NotInEncoding(name) => write!(f, "a byte is not {name} text: choose the file's encoding")?,
            K::Cut(name) => write!(f, "the file ends in the middle of a {name} character: it was cut")?,
            K::Utf16 => return f.write_str("the file is UTF-16 text: choose the UTF-16 encoding"),
            K::Empty => return f.write_str("the file holds no rows and no column names"),
            K::ValueTooLong { max } => write!(f, "a value is longer than {}", size(*max))?,
            K::RecordTooLong { max } => write!(f, "a row is longer than {}", size(*max))?,
            K::TooManyColumns { max } => write!(f, "a row has more than {max} values")?,
            K::TooDeep { max } => write!(f, "a value is nested more than {max} levels deep")?,
            K::Ragged { expected, found } => write!(f, "the row has {found} fields, where the header has {expected}")?,
            K::OpenQuote => f.write_str("the file ends in the middle of a quoted value that starts here: it was cut")?,
            K::UnclosedQuote => f.write_str("a quoted value that starts here is not closed before the end of the file")?,
            K::AfterQuote => f.write_str("a quoted field has text after its closing quote")?,
            K::DuplicateKey(k) => write!(f, "the object has the key {k:?} twice")?,
            K::NotAnObject => f.write_str("the row is not a JSON object")?,
            K::UnknownKey(k) => write!(
                f,
                "the object has the key {k:?}, which the part of the file read to find its columns does not have, so its values would be lost: \
                 give that key a value or null in the file's first object, and preview the file again"
            )?,
            K::Syntax(want) => write!(f, "{want} was expected")?,
        }
        match self.row {
            Some(row) => write!(f, " (row {row}, line {}, byte {})", self.line, self.byte),
            None => write!(f, " (line {}, byte {})", self.line, self.byte),
        }
    }
}

impl std::error::Error for ReadError {}

fn size(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) { format!("{} MiB", bytes / MIB) } else { format!("{bytes} bytes") }
}

/// How much of the file is read at a time.
const CHUNK: usize = 64 * 1024;

/// A file's bytes, read a chunk at a time and checked as UTF-8 as they are taken, with the line
/// and the byte in the line of the next one.
pub(crate) struct Input<R> {
    source: R,
    buf: Box<[u8]>,
    at: usize,
    end: usize,
    eof: bool,
    /// The line of the next byte, and its byte in the line (1-based).
    line: u64,
    byte: u64,
    /// The bytes a UTF-8 character still needs, and the range the next one must be in.
    utf8: (u8, u8, u8),
    /// Where the character being taken started (its line and byte).
    started: (u64, u64),
    /// A character of more than one byte was taken: the text is UTF-8 beyond ASCII.
    wide: bool,
    /// The file started with a UTF-8 byte order mark.
    bom: bool,
}

impl<R: Read> Input<R> {
    /// The file's input, its byte order mark taken.
    pub(crate) fn new(source: R) -> Result<Input<R>, ReadError> {
        let mut input = Input {
            source,
            buf: vec![0; CHUNK].into_boxed_slice(),
            at: 0,
            end: 0,
            eof: false,
            line: 1,
            byte: 1,
            utf8: (0, 0, 0),
            started: (1, 1),
            wide: false,
            bom: false,
        };
        // The marks are 2 or 3 bytes: fill until 3 are there or the file ends.
        while input.end - input.at < 3 && !input.eof {
            input.fill_more()?;
        }
        let head = input.buf.get(input.at..input.end).unwrap_or_default();
        if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
            input.at += 3;
            input.bom = true;
        } else if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
            return Err(input.error(None, ReadErrorKind::Utf16));
        }
        Ok(input)
    }

    pub(crate) fn bom(&self) -> bool {
        self.bom
    }

    /// An error at the next byte.
    pub(crate) fn error(&self, row: Option<u64>, kind: ReadErrorKind) -> ReadError {
        ReadError { row, line: self.line, byte: self.byte, kind }
    }

    pub(crate) fn line(&self) -> u64 {
        self.line
    }

    /// The line and the byte in the line of the next byte.
    pub(crate) fn place(&self) -> (u64, u64) {
        (self.line, self.byte)
    }

    /// Reads more bytes after those not yet taken, moving them to the front when the buffer is full.
    fn fill_more(&mut self) -> Result<(), ReadError> {
        if self.end == self.buf.len() {
            self.buf.copy_within(self.at..self.end, 0);
            self.end -= self.at;
            self.at = 0;
        }
        loop {
            let Some(free) = self.buf.get_mut(self.end..) else { return Ok(()) };
            match self.source.read(free) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(());
                }
                Ok(n) => {
                    self.end = self.end.saturating_add(n).min(self.buf.len());
                    return Ok(());
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => {
                    // A decoded file's text stops where its encoding does not hold a character.
                    if let Some(at) = e.get_ref().and_then(|inner| inner.downcast_ref::<crate::formats::encoding::NotInEncoding>()) {
                        let kind = if at.cut { ReadErrorKind::Cut(at.encoding) } else { ReadErrorKind::NotInEncoding(at.encoding) };
                        return Err(ReadError { row: None, line: at.line, byte: at.byte, kind });
                    }
                    return Err(self.error(None, ReadErrorKind::Io(e.to_string())));
                }
            }
        }
    }

    /// The next byte, not taken; `None` at the end of the file.
    pub(crate) fn peek(&mut self) -> Result<Option<u8>, ReadError> {
        if self.at == self.end {
            if self.eof {
                return Ok(None);
            }
            self.at = 0;
            self.end = 0;
            self.fill_more()?;
        }
        Ok(self.buf.get(self.at).copied().filter(|_| self.at < self.end))
    }

    /// Takes the next byte; `None` at the end of the file. A byte that breaks UTF-8 is
    /// [`ReadErrorKind::NotUtf8`] at its place; a character the file's end cuts is
    /// [`ReadErrorKind::Cut`] where it starts, when the file held a character of more than one
    /// byte before it (else its first byte may as well be a letter of another encoding, such as
    /// Windows-1252's é: [`ReadErrorKind::NotUtf8`]).
    pub(crate) fn next(&mut self, row: Option<u64>) -> Result<Option<u8>, ReadError> {
        let Some(b) = self.peek()? else {
            if self.utf8.0 > 0 {
                if !self.wide {
                    return Err(self.not_utf8(row));
                }
                let (line, byte) = self.started;
                return Err(ReadError { row, line, byte, kind: ReadErrorKind::Cut("UTF-8") });
            }
            return Ok(None);
        };
        if self.utf8.0 == 0 {
            self.started = (self.line, self.byte);
        }
        self.check_utf8(b).map_err(|()| self.not_utf8(row))?;
        self.at += 1;
        match b {
            b'\n' => {
                self.line = self.line.saturating_add(1);
                self.byte = 1;
            }
            // A lone `\r` ends a line too; `\r\n` ends it at its `\n`.
            b'\r' if self.peek()? != Some(b'\n') => {
                self.line = self.line.saturating_add(1);
                self.byte = 1;
            }
            _ => self.byte = self.byte.saturating_add(1),
        }
        Ok(Some(b))
    }

    /// [`ReadErrorKind::NotUtf8`] at the character that breaks UTF-8: where it started.
    fn not_utf8(&self, row: Option<u64>) -> ReadError {
        let (line, byte) = if self.utf8.0 > 0 { self.started } else { (self.line, self.byte) };
        ReadError { row, line, byte, kind: ReadErrorKind::NotUtf8 }
    }

    /// Whether `b` may come next in UTF-8 text; the state moves on when it may.
    fn check_utf8(&mut self, b: u8) -> Result<(), ()> {
        let (left, lo, hi) = self.utf8;
        if left > 0 {
            if !(lo..=hi).contains(&b) {
                return Err(());
            }
            self.utf8 = (left - 1, 0x80, 0xBF);
            self.wide |= left == 1;
            return Ok(());
        }
        self.utf8 = match b {
            0x00..=0x7F => (0, 0, 0),
            0xC2..=0xDF => (1, 0x80, 0xBF),
            0xE0 => (2, 0xA0, 0xBF),
            0xE1..=0xEC | 0xEE..=0xEF => (2, 0x80, 0xBF),
            0xED => (2, 0x80, 0x9F),
            0xF0 => (3, 0x90, 0xBF),
            0xF1..=0xF3 => (3, 0x80, 0xBF),
            0xF4 => (3, 0x80, 0x8F),
            _ => return Err(()),
        };
        Ok(())
    }
}

/// Bytes taken from an [`Input`] into a value of at most `max` bytes.
pub(crate) struct Taken {
    pub(crate) bytes: Vec<u8>,
    max: usize,
}

impl Taken {
    pub(crate) fn new(max: usize) -> Taken {
        Taken { bytes: Vec::new(), max }
    }

    /// Adds `b`; `false` when the value would pass its cap.
    pub(crate) fn push(&mut self, b: u8) -> bool {
        if self.bytes.len() >= self.max {
            return false;
        }
        self.bytes.push(b);
        true
    }

    /// The text taken: UTF-8, as [`Input`] checked every byte.
    pub(crate) fn text(self) -> String {
        String::from_utf8(self.bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every byte of `bytes` through an input, one read at a time of `step` bytes.
    fn all(bytes: &[u8], step: usize) -> Result<(Vec<u8>, u64), ReadError> {
        struct Steps<'a>(&'a [u8], usize);
        impl Read for Steps<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.1.min(buf.len()).min(self.0.len());
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut input = Input::new(Steps(bytes, step))?;
        let mut out = Vec::new();
        while let Some(b) = input.next(None)? {
            out.push(b);
        }
        Ok((out, input.line()))
    }

    #[test]
    fn input_checks_utf8_and_counts_lines() {
        for step in [1, 2, 3, 7, CHUNK] {
            let text = "a\r\nb\rc\nd é 🐙";
            assert_eq!(all(text.as_bytes(), step), Ok((text.as_bytes().to_vec(), 4)), "step {step}");
            // A byte order mark is taken; only at the start.
            let bom = [&[0xEF, 0xBB, 0xBF][..], b"x\xEF\xBB\xBF"].concat();
            assert_eq!(all(&bom, step).unwrap().0, b"x\xEF\xBB\xBF");
            // Not UTF-8: where the byte is.
            let e = all(b"ab\ncd\xFFe", step).unwrap_err();
            assert_eq!((e.line, e.byte, e.kind), (2, 3, ReadErrorKind::NotUtf8), "step {step}");
            for bad in [&b"\xC0\xAF"[..], b"\xED\xA0\x80", b"\xF4\x90\x80\x80", b"\xE2\x82x", b"\x80", b"\xF8"] {
                assert_eq!(all(bad, step).unwrap_err().kind, ReadErrorKind::NotUtf8, "{bad:?}");
            }
            // A character the file's end cuts, where it starts, in a file that holds UTF-8 letters
            // before it: the file was cut. Without one before it, the last byte may as well be a
            // letter of another encoding: a byte that is not UTF-8.
            for cut in [&b"\xC3\xA9b\nc\xC3"[..], b"\xC3\xA9b\nc\xE2\x82", b"\xC3\xA9b\nc\xF0\x9F\x90"] {
                let e = all(cut, step).unwrap_err();
                assert_eq!((e.line, e.byte, e.kind), (2, 2, ReadErrorKind::Cut("UTF-8")), "{cut:?} step {step}");
                let ascii = [&b"ab"[..], cut.get(2..).unwrap()].concat();
                let e = all(&ascii, step).unwrap_err();
                assert_eq!((e.line, e.byte, e.kind), (2, 2, ReadErrorKind::NotUtf8), "{ascii:?} step {step}");
                // The same bytes and one more character: not cut, a wrong byte.
                let more = [cut, b"x"].concat();
                assert_eq!(all(&more, step).unwrap_err().kind, ReadErrorKind::NotUtf8, "{more:?} step {step}");
            }
            assert_eq!(all(b"\xFF\xFEa\0", step).unwrap_err().kind, ReadErrorKind::Utf16);
            assert_eq!(all(b"", step), Ok((Vec::new(), 1)));
        }
    }

    /// What an encoding error says leaves its place to `line` and `byte`.
    #[test]
    fn encoding_errors_do_not_repeat_their_place() {
        for kind in [ReadErrorKind::NotUtf8, ReadErrorKind::NotInEncoding("UTF-16"), ReadErrorKind::Cut("UTF-16"), ReadErrorKind::OpenQuote] {
            let e = ReadError { row: None, line: 3, byte: 11, kind };
            assert!(!e.what().contains("11") && !e.what().contains('3'), "{}", e.what());
        }
        let e = ReadError { row: None, line: 3, byte: 11, kind: ReadErrorKind::Cut("UTF-16") };
        assert_eq!(e.what(), "the file ends in the middle of a UTF-16 character: it was cut");
    }

    #[test]
    fn errors_say_where() {
        let e = ReadError { row: Some(3), line: 4, byte: 7, kind: ReadErrorKind::Ragged { expected: 4, found: 5 } };
        assert_eq!(e.to_string(), "the row has 5 fields, where the header has 4 (row 3, line 4, byte 7)");
        let e = ReadError { row: None, line: 1, byte: 2, kind: ReadErrorKind::ValueTooLong { max: 256 * 1024 * 1024 } };
        assert_eq!(e.to_string(), "a value is longer than 256 MiB (line 1, byte 2)");
    }
}
