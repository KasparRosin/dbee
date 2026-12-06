//! A file's encoding: which one a file is in when the user names none ([`detect`]), and its text
//! decoded to UTF-8 a chunk at a time ([`Decoded`]), so the readers, their caps and their line
//! counts work on the decoded text alone.
//!
//! UTF-16 in either byte order, Windows-1252 and Windows-1257 are decoded; UTF-8 is read as it
//! is (the readers check it). Windows-1252 and Windows-1257 are never guessed: every byte
//! sequence but a few is valid in them, so a guess could not be told from a mistake. A byte or a
//! pair of bytes the encoding does not define, an unpaired surrogate, and a character the file's
//! end cuts are refused at their place: the line, counted as the readers count it (a `\n`, a
//! `\r\n` or a lone `\r` ends one), and the byte of the file in that line where the character
//! starts, both 1-based.

use std::fmt;
use std::io::{ErrorKind, Read};

/// An encoding an import reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// UTF-16 in the order its byte order mark says; little-endian without one.
    Utf16,
    Utf16Le,
    Utf16Be,
    Windows1252,
    Windows1257,
}

impl Encoding {
    /// Each encoding by the name an import's `encoding` param gives it, in the order a list of
    /// them shows.
    pub const NAMED: &[(&str, Encoding)] = &[
        ("utf-8", Encoding::Utf8),
        ("utf-16", Encoding::Utf16),
        ("utf-16le", Encoding::Utf16Le),
        ("utf-16be", Encoding::Utf16Be),
        ("windows-1252", Encoding::Windows1252),
        ("windows-1257", Encoding::Windows1257),
    ];

    /// The encoding named `name` in [`Encoding::NAMED`].
    pub fn named(name: &str) -> Option<Encoding> {
        Encoding::NAMED.iter().find(|(n, _)| *n == name).map(|(_, e)| *e)
    }

    /// How a message names it.
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16 | Encoding::Utf16Le | Encoding::Utf16Be => "UTF-16",
            Encoding::Windows1252 => "Windows-1252",
            Encoding::Windows1257 => "Windows-1257",
        }
    }
}

/// What a file's first bytes say of its encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detected {
    pub encoding: Encoding,
    /// It starts with a byte order mark.
    pub bom: bool,
}

/// The bytes [`detect`] looks at.
pub const DETECT_BYTES: usize = 4096;

/// The encoding of a file that starts with `head` (its first [`DETECT_BYTES`] or all of it): a
/// UTF-8 byte order mark is UTF-8, `FF FE` UTF-16 little-endian and `FE FF` big-endian; without
/// a mark, text whose second byte of most pairs (three in four) is NUL, the first byte of few
/// (one in eight), and no pair all NUL, is UTF-16 in that order (text of the Latin letters, digits and punctuation a data file holds);
/// anything else is UTF-8.
pub fn detect(head: &[u8]) -> Detected {
    let marked = |encoding| Detected { encoding, bom: true };
    if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return marked(Encoding::Utf8);
    }
    if head.starts_with(&[0xFF, 0xFE]) {
        return marked(Encoding::Utf16Le);
    }
    if head.starts_with(&[0xFE, 0xFF]) {
        return marked(Encoding::Utf16Be);
    }
    let pairs = head.len() / 2;
    let (mut zero_first, mut zero_second, mut both) = (0usize, 0usize, 0usize);
    for [first, second] in head.as_chunks::<2>().0 {
        match (*first == 0, *second == 0) {
            (true, true) => both += 1,
            (true, false) => zero_first += 1,
            (false, true) => zero_second += 1,
            (false, false) => {}
        }
    }
    let most = |n: usize| pairs > 0 && n.saturating_mul(4) >= pairs.saturating_mul(3);
    // The other byte of a pair is NUL now and then too: a character such as U+DE00, the second
    // half of an emoji, has one.
    let few = |n: usize| n.saturating_mul(8) <= pairs;
    let encoding = if both == 0 && few(zero_first) && most(zero_second) {
        Encoding::Utf16Le
    } else if both == 0 && few(zero_second) && most(zero_first) {
        Encoding::Utf16Be
    } else {
        Encoding::Utf8
    };
    Detected { encoding, bom: false }
}

/// A character the encoding does not define, at its place; `cut` when it is a character the
/// file's end cuts (an odd last byte of UTF-16, a lead surrogate with nothing after it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotInEncoding {
    pub encoding: &'static str,
    pub line: u64,
    pub byte: u64,
    pub cut: bool,
}

impl fmt::Display for NotInEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.cut {
            return write!(f, "the file ends in the middle of a {} character at byte {} of line {}", self.encoding, self.byte, self.line);
        }
        write!(f, "byte {} of line {} is not {} text", self.byte, self.line, self.encoding)
    }
}

impl std::error::Error for NotInEncoding {}

/// Windows-1252's characters for bytes 0x80 to 0xFF (0 where it defines none), as Unicode's
/// mapping file `CP1252.TXT` gives them.
const WINDOWS_1252: [u16; 128] = [
    0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0, 0x017D, 0, //
    0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178, //
    0x00A0, 0x00A1, 0x00A2, 0x00A3, 0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF, //
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB, 0x00BC, 0x00BD, 0x00BE, 0x00BF, //
    0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7, 0x00C8, 0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD, 0x00CE, 0x00CF, //
    0x00D0, 0x00D1, 0x00D2, 0x00D3, 0x00D4, 0x00D5, 0x00D6, 0x00D7, 0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF, //
    0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB, 0x00EC, 0x00ED, 0x00EE, 0x00EF, //
    0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7, 0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x00FD, 0x00FE, 0x00FF,
];

/// Windows-1257's characters for bytes 0x80 to 0xFF (0 where it defines none), as Unicode's
/// mapping file `CP1257.TXT` gives them.
const WINDOWS_1257: [u16; 128] = [
    0x20AC, 0, 0x201A, 0, 0x201E, 0x2026, 0x2020, 0x2021, 0, 0x2030, 0, 0x2039, 0, 0x00A8, 0x02C7, 0x00B8, //
    0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0, 0x2122, 0, 0x203A, 0, 0x00AF, 0x02DB, 0, //
    0x00A0, 0, 0x00A2, 0x00A3, 0x00A4, 0, 0x00A6, 0x00A7, 0x00D8, 0x00A9, 0x0156, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00C6, //
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00F8, 0x00B9, 0x0157, 0x00BB, 0x00BC, 0x00BD, 0x00BE, 0x00E6, //
    0x0104, 0x012E, 0x0100, 0x0106, 0x00C4, 0x00C5, 0x0118, 0x0112, 0x010C, 0x00C9, 0x0179, 0x0116, 0x0122, 0x0136, 0x012A, 0x013B, //
    0x0160, 0x0143, 0x0145, 0x00D3, 0x014C, 0x00D5, 0x00D6, 0x00D7, 0x0172, 0x0141, 0x015A, 0x016A, 0x00DC, 0x017B, 0x017D, 0x00DF, //
    0x0105, 0x012F, 0x0101, 0x0107, 0x00E4, 0x00E5, 0x0119, 0x0113, 0x010D, 0x00E9, 0x017A, 0x0117, 0x0123, 0x0137, 0x012B, 0x013C, //
    0x0161, 0x0144, 0x0146, 0x00F3, 0x014D, 0x00F5, 0x00F6, 0x00F7, 0x0173, 0x0142, 0x015B, 0x016B, 0x00FC, 0x017C, 0x017E, 0x02D9,
];

/// The input bytes read at a time.
const CHUNK: usize = 64 * 1024;

/// `source`'s text in `encoding`, read as UTF-8. A byte order mark of the encoding's own order
/// is left out; UTF-16 without an order takes the order its mark says, else little-endian.
/// A character the encoding does not define ends the read with an [`ErrorKind::InvalidData`]
/// error whose inner error is a [`NotInEncoding`].
pub struct Decoded<R> {
    source: R,
    encoding: Encoding,
    /// Input not yet decoded: `input[at..end]`.
    input: Box<[u8]>,
    at: usize,
    end: usize,
    eof: bool,
    /// Decoded text not yet handed out: `out[out_at..]`.
    out: Vec<u8>,
    out_at: usize,
    started: bool,
    /// The line of the next character, the file's byte in that line where it starts, and
    /// whether the last character was a `\r`.
    line: u64,
    byte: u64,
    after_cr: bool,
    /// Where the text stopped being the encoding's: given out once the text before it is.
    failed: Option<NotInEncoding>,
}

impl<R: Read> Decoded<R> {
    pub fn new(source: R, encoding: Encoding) -> Decoded<R> {
        Decoded {
            source,
            encoding,
            input: vec![0; CHUNK].into_boxed_slice(),
            at: 0,
            end: 0,
            eof: false,
            out: Vec::with_capacity(CHUNK * 3),
            out_at: 0,
            started: false,
            line: 1,
            byte: 1,
            after_cr: false,
            failed: None,
        }
    }

    /// Reads more input after what is not yet decoded; false at the file's end.
    fn fill(&mut self) -> std::io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        self.input.copy_within(self.at..self.end, 0);
        self.end -= self.at;
        self.at = 0;
        loop {
            let Some(free) = self.input.get_mut(self.end..) else { return Ok(false) };
            match self.source.read(free) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(false);
                }
                Ok(n) => {
                    self.end = self.end.saturating_add(n).min(self.input.len());
                    return Ok(true);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Stops the text at the next character, which the encoding does not define, or which the
    /// file's end cuts (`cut`).
    fn refuse(&mut self, cut: bool) {
        // After a `\r` the next character starts a line, unless it is a `\n`, which this is not.
        let (line, byte) = if self.after_cr { (self.line.saturating_add(1), 1) } else { (self.line, self.byte) };
        self.failed = Some(NotInEncoding { encoding: self.encoding.label(), line, byte, cut });
    }

    /// Adds `c`, `width` bytes of the file, to the decoded text and moves the place on.
    fn put(&mut self, c: char, width: u64) {
        let mut utf8 = [0u8; 4];
        self.out.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
        if self.after_cr && c != '\n' {
            self.line = self.line.saturating_add(1);
            self.byte = 1;
        }
        self.after_cr = c == '\r';
        if c == '\n' {
            self.line = self.line.saturating_add(1);
            self.byte = 1;
        } else {
            self.byte = self.byte.saturating_add(width);
        }
    }

    /// Decodes what the input holds into `out`, leaving a character it cuts for the next fill;
    /// a character the encoding does not define stops it ([`Decoded::refuse`]).
    fn decode(&mut self) -> std::io::Result<()> {
        if !self.started {
            // The marks are 2 bytes: wait for them, or for the file's end.
            while self.end - self.at < 2 && self.fill()? {}
            let head = self.input.get(self.at..self.end).unwrap_or_default();
            let skip = match self.encoding {
                Encoding::Utf16 if head.starts_with(&[0xFE, 0xFF]) => {
                    self.encoding = Encoding::Utf16Be;
                    2
                }
                Encoding::Utf16 => {
                    self.encoding = Encoding::Utf16Le;
                    if head.starts_with(&[0xFF, 0xFE]) { 2 } else { 0 }
                }
                Encoding::Utf16Le if head.starts_with(&[0xFF, 0xFE]) => 2,
                Encoding::Utf16Be if head.starts_with(&[0xFE, 0xFF]) => 2,
                _ => 0,
            };
            self.at += skip;
            // The mark is bytes of the file's first line: a place in that line counts them.
            self.byte = self.byte.saturating_add(skip as u64);
            self.started = true;
        }
        match self.encoding {
            Encoding::Utf8 => {
                let bytes = self.input.get(self.at..self.end).unwrap_or_default().to_vec();
                self.out.extend_from_slice(&bytes);
                self.at = self.end;
            }
            Encoding::Windows1252 | Encoding::Windows1257 => {
                let table = if self.encoding == Encoding::Windows1252 { &WINDOWS_1252 } else { &WINDOWS_1257 };
                while let Some(&b) = self.input.get(self.at).filter(|_| self.at < self.end) {
                    let c = match b.checked_sub(0x80) {
                        None => char::from(b),
                        Some(high) => match table.get(usize::from(high)).copied().filter(|&u| u != 0).and_then(|u| char::from_u32(u32::from(u))) {
                            Some(c) => c,
                            None => {
                                self.refuse(false);
                                return Ok(());
                            }
                        },
                    };
                    self.put(c, 1);
                    self.at += 1;
                }
            }
            Encoding::Utf16 | Encoding::Utf16Le | Encoding::Utf16Be => {
                let big = self.encoding == Encoding::Utf16Be;
                let unit = |p: &[u8]| -> Option<u16> {
                    let (a, b) = (*p.first()?, *p.get(1)?);
                    Some(if big { u16::from_be_bytes([a, b]) } else { u16::from_le_bytes([a, b]) })
                };
                loop {
                    let rest = self.input.get(self.at..self.end).unwrap_or_default();
                    let Some(first) = unit(rest) else { break };
                    let (c, width) = if (0xD800..0xDC00).contains(&first) {
                        let Some(second) = rest.get(2..).and_then(unit) else {
                            if rest.len() < 4 && !self.eof {
                                break;
                            }
                            // A lead surrogate with no whole unit after it: the file ends there.
                            self.refuse(true);
                            return Ok(());
                        };
                        if !(0xDC00..0xE000).contains(&second) {
                            self.refuse(false);
                            return Ok(());
                        }
                        let code = 0x10000 + ((u32::from(first) - 0xD800) << 10) + (u32::from(second) - 0xDC00);
                        (char::from_u32(code), 4)
                    } else {
                        (char::from_u32(u32::from(first)), 2)
                    };
                    let Some(c) = c else {
                        self.refuse(false);
                        return Ok(());
                    };
                    self.put(c, width);
                    self.at += width as usize;
                }
                // One byte left at the file's end: a cut character.
                if self.eof && self.at < self.end {
                    self.refuse(true);
                }
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for Decoded<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.out_at >= self.out.len() {
            self.out.clear();
            self.out_at = 0;
            if let Some(at) = &self.failed {
                return Err(std::io::Error::new(ErrorKind::InvalidData, at.clone()));
            }
            if self.started && self.at == self.end && self.eof {
                return Ok(0);
            }
            let more = self.fill()?;
            self.decode()?;
            if !more && self.out.is_empty() && self.failed.is_none() {
                if self.at < self.end {
                    // Bytes the file's end left without a whole character.
                    self.refuse(true);
                    continue;
                }
                return Ok(0);
            }
        }
        let ready = self.out.get(self.out_at..).unwrap_or_default();
        let n = ready.len().min(buf.len());
        if let (Some(to), Some(from)) = (buf.get_mut(..n), ready.get(..n)) {
            to.copy_from_slice(from);
        }
        self.out_at += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(bytes: &[u8], e: Encoding) -> Result<String, NotInEncoding> {
        let mut text = Vec::new();
        // A source that hands out one byte at a time cuts every character somewhere.
        struct Slow<'a>(&'a [u8]);
        impl Read for Slow<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some((first, rest)) = self.0.split_first() else { return Ok(0) };
                buf[0] = *first;
                self.0 = rest;
                Ok(1)
            }
        }
        for slow in [false, true] {
            let mut got = Vec::new();
            let r = if slow { Decoded::new(Slow(bytes), e).read_to_end(&mut got) } else { Decoded::new(bytes, e).read_to_end(&mut got) };
            if let Err(err) = r {
                return Err(err.into_inner().unwrap().downcast::<NotInEncoding>().map(|b| *b).unwrap());
            }
            if slow {
                assert_eq!(got, text, "the same text in any chunks");
            }
            text = got;
        }
        Ok(String::from_utf8(text).unwrap())
    }

    fn utf16(text: &str, big: bool) -> Vec<u8> {
        text.encode_utf16().flat_map(|u| if big { u.to_be_bytes() } else { u.to_le_bytes() }).collect()
    }

    #[test]
    fn utf16_bom_read() {
        let text = "id,name\n1,Jürgen 😀\r\n2,Õie\n";
        for big in [false, true] {
            let mut marked = if big { vec![0xFE, 0xFF] } else { vec![0xFF, 0xFE] };
            marked.extend(utf16(text, big));
            assert_eq!(all(&marked, Encoding::Utf16).unwrap(), text, "big {big}");
            assert_eq!(detect(&marked), Detected { encoding: if big { Encoding::Utf16Be } else { Encoding::Utf16Le }, bom: true });
            let order = if big { Encoding::Utf16Be } else { Encoding::Utf16Le };
            assert_eq!(all(&marked, order).unwrap(), text, "the order's own mark is left out");
            let bare = utf16(text, big);
            assert_eq!(all(&bare, order).unwrap(), text);
            assert_eq!(detect(&bare), Detected { encoding: order, bom: false }, "big {big}");
        }
        assert_eq!(all(&utf16("a", false), Encoding::Utf16).unwrap(), "a", "little-endian without a mark");
        assert_eq!(detect(b"id,name\n1,x\n"), Detected { encoding: Encoding::Utf8, bom: false });
        assert_eq!(detect("\u{FEFF}a".as_bytes()), Detected { encoding: Encoding::Utf8, bom: true });
        assert_eq!(detect(&[]), Detected { encoding: Encoding::Utf8, bom: false });
        // A NUL inside UTF-8 text is no UTF-16.
        assert_eq!(detect(b"a\0b\0c\0\0\0d\0").encoding, Encoding::Utf8);
    }

    #[test]
    fn not_in_the_encoding_reports_line_and_byte() {
        // An unpaired high surrogate at byte 5 of line 2 (the file's bytes: `1,` is 4 of them).
        let mut bytes = utf16("a\n1,", false);
        bytes.extend([0x00, 0xD8, 0x61, 0x00]);
        assert_eq!(all(&bytes, Encoding::Utf16Le).unwrap_err(), NotInEncoding { encoding: "UTF-16", line: 2, byte: 5, cut: false });
        // A low surrogate alone; a lone `\r` ends line 1.
        let mut bytes = utf16("x\ry", true);
        bytes.extend([0xDC, 0x00]);
        assert_eq!(all(&bytes, Encoding::Utf16Be).unwrap_err(), NotInEncoding { encoding: "UTF-16", line: 2, byte: 3, cut: false });
        // Cut by the file's end: one byte, a high surrogate, a high surrogate and one byte; in
        // either order. Where the cut character starts, and `cut`.
        for (bytes, e) in [
            (&[0x61, 0x00, 0x0A, 0x00, 0x62][..], Encoding::Utf16Le),
            (&[0x61, 0x00, 0x0A, 0x00, 0x3D, 0xD8], Encoding::Utf16Le),
            (&[0x61, 0x00, 0x0A, 0x00, 0x3D, 0xD8, 0x41], Encoding::Utf16Le),
            (&[0x00, 0x61, 0x00, 0x0A, 0x00], Encoding::Utf16Be),
            (&[0x00, 0x61, 0x00, 0x0A, 0xD8, 0x3D], Encoding::Utf16Be),
            (&[0x00, 0x61, 0x00, 0x0A, 0xD8, 0x3D, 0xDC], Encoding::Utf16Be),
        ] {
            assert_eq!(all(bytes, e).unwrap_err(), NotInEncoding { encoding: "UTF-16", line: 2, byte: 1, cut: true }, "{bytes:?}");
        }
        // The same high surrogate with one more character after it: not cut, a wrong unit.
        let e = all(&[0x61, 0x00, 0x0A, 0x00, 0x3D, 0xD8, 0x78, 0x00], Encoding::Utf16Le).unwrap_err();
        assert_eq!(e, NotInEncoding { encoding: "UTF-16", line: 2, byte: 1, cut: false });
        // Bytes Windows-1252 and Windows-1257 do not define.
        assert_eq!(all(b"ok\nab\x81", Encoding::Windows1252).unwrap_err(), NotInEncoding { encoding: "Windows-1252", line: 2, byte: 3, cut: false });
        assert_eq!(all(b"\xA1", Encoding::Windows1257).unwrap_err().encoding, "Windows-1257");
        assert_eq!(all(&[], Encoding::Utf16).unwrap(), "");
    }

    #[test]
    fn windows_1257_estonian_letters() {
        // "Õun, šokolaad, žürii, Äär, öö" as Windows-1257 writes it.
        let bytes = b"\xD5un, \xF0okolaad, \xFE\xFCrii, \xC4\xE4r, \xF6\xF6 \x80";
        assert_eq!(all(bytes, Encoding::Windows1257).unwrap(), "Õun, šokolaad, žürii, Äär, öö €");
        assert_eq!(all(b"caf\xE9 \x80 \x9F", Encoding::Windows1252).unwrap(), "café € Ÿ");
    }

    #[test]
    fn tables_decode_every_byte_they_define() {
        for (e, table) in [(Encoding::Windows1252, &WINDOWS_1252), (Encoding::Windows1257, &WINDOWS_1257)] {
            let defined: Vec<u8> = (0u8..=0xFF).filter(|b| *b < 0x80 || table[usize::from(*b - 0x80)] != 0).collect();
            let text = all(&defined, e).unwrap();
            assert_eq!(text.chars().count(), defined.len(), "{e:?}");
            assert!(text.chars().zip(&defined).all(|(c, b)| *b >= 0x80 || u32::from(c) == u32::from(*b)), "{e:?}: ASCII as it is");
        }
    }

    /// A source that hands out at most `n` bytes a read.
    struct Reads<'a>(&'a [u8], usize);

    impl Read for Reads<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.1.min(buf.len()).min(self.0.len());
            let (now, rest) = self.0.split_at(n);
            buf[..n].copy_from_slice(now);
            self.0 = rest;
            Ok(n)
        }
    }

    fn decoded(bytes: &[u8], e: Encoding, n: usize) -> Result<String, NotInEncoding> {
        let mut got = Vec::new();
        match Decoded::new(Reads(bytes, n), e).read_to_end(&mut got) {
            Ok(_) => Ok(String::from_utf8(got).unwrap()),
            Err(err) => Err(err.into_inner().unwrap().downcast::<NotInEncoding>().map(|b| *b).unwrap()),
        }
    }

    /// A UTF-16 file larger than the decoder's input buffer: a surrogate pair cut by the buffer's
    /// end (in both orders, with and without a mark), read in whole buffers, a byte short of one
    /// and a byte past one, is the same text; an unpaired surrogate there is found at its byte.
    #[test]
    fn utf16_across_the_input_buffers_end() {
        for big in [false, true] {
            for mark in [false, true] {
                // The pair's first byte at CHUNK - 2, CHUNK - 1 (only reached through an odd
                // read) and CHUNK, counted in the file's bytes.
                for before in [CHUNK / 2 - 2, CHUNK / 2 - 1, CHUNK / 2] {
                    let fill = before - usize::from(mark);
                    let text = format!("{}\u{1F600}\u{E9}\n{}\u{10348}z", "a".repeat(fill), "b".repeat(CHUNK / 2 + 3));
                    let mut bytes = match (mark, big) {
                        (false, _) => Vec::new(),
                        (true, false) => vec![0xFF, 0xFE],
                        (true, true) => vec![0xFE, 0xFF],
                    };
                    bytes.extend(utf16(&text, big));
                    let order = if big { Encoding::Utf16Be } else { Encoding::Utf16Le };
                    for n in [CHUNK, CHUNK - 1, CHUNK + 1, 3, 1] {
                        let got = decoded(&bytes, order, n).unwrap_or_else(|e| panic!("big {big} mark {mark} before {before} n {n}: {e}"));
                        assert!(got == text, "big {big} mark {mark} before {before} n {n}: {} chars", got.chars().count());
                    }
                    // The pair's second half replaced by a letter: unpaired, at the pair's byte.
                    let at = 2 * before;
                    let mut broken = bytes.clone();
                    let letter = if big { [0x00, 0x61] } else { [0x61, 0x00] };
                    broken[at + 2..at + 4].copy_from_slice(&letter);
                    for n in [CHUNK, CHUNK - 1, CHUNK + 1] {
                        let e = decoded(&broken, order, n).unwrap_err();
                        assert_eq!((e.line, e.byte), (1, at as u64 + 1), "big {big} mark {mark} before {before} n {n}");
                    }
                }
            }
        }
    }

    /// The reader's caps count the decoded text: a value of UTF-16 text past the value's cap is
    /// refused as such, one at the cap is read.
    #[test]
    fn a_value_past_the_cap_through_utf16_is_refused() {
        use crate::formats::csv::CsvReader;
        use crate::formats::read::{ReadErrorKind, ReadLimits};
        let limits = ReadLimits { value: 8, record: 64, columns: 3, depth: 128 };
        let read = |text: &str, n: usize| {
            let bytes = utf16(text, false);
            let mut r = CsvReader::new(Decoded::new(Reads(&bytes, n), Encoding::Utf16Le), b',', limits)?;
            let mut values = Vec::new();
            while let Some(rec) = r.next_record()? {
                values.extend(rec.values.iter().map(|v| v.text().unwrap_or_default().to_owned()));
            }
            Ok::<_, crate::formats::read::ReadError>(values)
        };
        for n in [1, 3, CHUNK] {
            // Four 2-byte letters: 8 bytes of UTF-8, 8 bytes of UTF-16.
            assert_eq!(read("a,b\n\u{F5}\u{F5}\u{F5}\u{F5},1\n", n).unwrap(), ["\u{F5}\u{F5}\u{F5}\u{F5}", "1"], "n {n}");
            // Three 4-byte characters: 12 bytes of UTF-8 and of UTF-16.
            let e = read("a,b\n1,\u{1F600}\u{1F600}\u{1F600}\n", n).unwrap_err();
            assert_eq!((e.row, e.kind), (Some(1), ReadErrorKind::ValueTooLong { max: 8 }), "n {n}");
            // Nine ASCII letters: 9 bytes of UTF-8, 18 of UTF-16.
            let e = read("a,b\n\"aaaaaaaaa\",1\n", n).unwrap_err();
            assert_eq!((e.row, e.kind), (Some(1), ReadErrorKind::ValueTooLong { max: 8 }), "n {n}");
        }
    }
}
