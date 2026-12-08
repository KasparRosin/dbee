//! What dbee writes on `psql`'s standard input to run a plain PostgreSQL dump.
//!
//! First the line `\restrict <key>`, with a key made for the run: from then on psql refuses every
//! backslash command of the file (`\!`, `\copy … program`, `\o |…`, `\i`, `\connect`, …), so the
//! file runs no program and reads or writes no file on this computer; only `\unrestrict <key>`
//! would lift it, and the file cannot know the key. Then the file's bytes as they are (gunzipped
//! when they are gzip), with two lines left out: the `\restrict <key>` line pg_dump writes in its
//! header, which psql would refuse once restricted, and the `\unrestrict <the same key>` line it
//! writes as its last. For a server older than 17 one more line is left out: `SET
//! transaction_timeout = 0;` among the settings at the head of the dump, which pg_dump and
//! pg_restore 17 and newer write whatever the server, and which an older server refuses. Nothing
//! else of the file is read or changed.

use std::fs::File;
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::exec::{CHUNK, is_gzip};
use crate::inspect::read_full;

/// The letters and digits of the key dbee restricts psql with.
pub const KEY_LEN: usize = 32;

/// The longest line that can still be one of those left out; a longer one is written as it is.
const LINE_MAX: usize = 1024;

/// The setting pg_dump and pg_restore 17 and newer write at the head of every dump.
const TIMEOUT: &[u8] = b"SET transaction_timeout = 0;";

/// The first major of PostgreSQL that knows [`TIMEOUT`]'s setting.
const TIMEOUT_FROM: u32 = 17;

/// How much of a held `\unrestrict` line and the empty lines after it is kept back; past it, all
/// of it is written (psql then refuses the line: the run fails, nothing is committed).
const HELD_MAX: usize = 64 << 10;

/// Why the input ended before the file's end.
#[derive(Debug)]
pub enum InputError {
    /// The file could not be read, or its gzip stream is damaged, as the system said.
    Read(String),
    /// psql took no more input: it has ended.
    Write(std::io::Error),
    /// The run was stopped.
    Stopped,
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InputError::Read(os) => write!(f, "the file could not be read: {os}"),
            InputError::Write(e) => write!(f, "psql took no more input: {e}"),
            InputError::Stopped => f.write_str("stopped"),
        }
    }
}

impl std::error::Error for InputError {}

/// A new key: [`KEY_LEN`] letters and digits from the system's random source.
pub fn new_key() -> Result<String, String> {
    const CHARS: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut key = String::with_capacity(KEY_LEN);
    while key.len() < KEY_LEN {
        let mut bytes = [0u8; 64];
        getrandom::fill(&mut bytes).map_err(|e| format!("no random numbers: {e}"))?;
        // 248 is 4 × 62: a byte below it picks each character equally often.
        for b in bytes.iter().filter(|b| **b < 248) {
            if key.len() == KEY_LEN {
                break;
            }
            if let Some(c) = CHARS.get(usize::from(*b % 62)) {
                key.push(char::from(*c));
            }
        }
    }
    Ok(key)
}

/// Writes psql's input for the plain dump at `path` to `out` (see the module), for a server of
/// major `server_major`: `read` counts the file's bytes as read from the disk (before gunzip), for
/// the progress; `quit` ends the writing at the next piece.
pub fn write_input(path: &Path, key: &str, server_major: u32, out: &mut impl Write, read: &AtomicU64, quit: &AtomicBool) -> Result<(), InputError> {
    let file = File::open(path).map_err(|e| InputError::Read(e.to_string()))?;
    write_input_from(Counted { inner: file, read }, key, server_major, out, quit)
}

/// [`write_input`] from the dump's bytes in `r`: a file, or the script `pg_restore` writes of an
/// archive.
pub fn write_input_from(mut r: impl Read, key: &str, server_major: u32, out: &mut impl Write, quit: &AtomicBool) -> Result<(), InputError> {
    let mut magic = [0u8; 2];
    let n = read_full(&mut r, &mut magic).map_err(|e| InputError::Read(e.to_string()))?;
    let magic = magic.get(..n).unwrap_or(&[]);
    let start = std::io::Cursor::new(magic.to_vec()).chain(r);
    let mut source: Box<dyn Read + '_> = if is_gzip(magic) { Box::new(flate2::read::MultiGzDecoder::new(start)) } else { Box::new(start) };
    // psql's input is a pipe: written in pieces, not a line at a time.
    let mut out = BufWriter::with_capacity(CHUNK, out);
    out.write_all(format!("\\restrict {key}\n").as_bytes()).map_err(InputError::Write)?;
    let settings = server_major < TIMEOUT_FROM;
    let lines = Lines { out: &mut out, line: Vec::new(), passing: false, head: true, settings, key: None, held: Vec::new(), held_line: 0 };
    let written = copy_lines(&mut source, lines, quit);
    if written.is_err() {
        // What the buffer holds is not written: the input ends here, unfinished.
        drop(out.into_parts());
    }
    written
}

/// The bytes of `source` through `lines` to their end, or until `quit` is set.
fn copy_lines<W: Write>(source: &mut impl Read, mut lines: Lines<'_, W>, quit: &AtomicBool) -> Result<(), InputError> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        if quit.load(Ordering::Relaxed) {
            return Err(InputError::Stopped);
        }
        match source.read(&mut buf) {
            Ok(0) => break,
            Ok(k) => lines.push(buf.get(..k).unwrap_or(&[])).map_err(InputError::Write)?,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(InputError::Read(e.to_string())),
        }
    }
    lines.finish().map_err(InputError::Write)
}

/// What a line of the file is, for the lines left out.
enum Line<'a> {
    /// Nothing before its line end (`\n` or `\r\n`).
    Empty,
    /// A `--` comment.
    Comment,
    /// A setting: `SET …` or `SELECT pg_catalog.set_config(…`; `timeout` when it is the line
    /// [`TIMEOUT`].
    Setting {
        timeout: bool,
    },
    /// `\restrict <key>`, the key letters and digits.
    Restrict(&'a [u8]),
    /// `\unrestrict <key>`.
    Unrestrict(&'a [u8]),
    Other,
}

/// What `line` is: a whole line with its line end, or (`whole` false) the first bytes of a line
/// too long to be one of the lines left out.
fn line_of(line: &[u8], whole: bool) -> Line<'_> {
    if line.starts_with(b"--") {
        return Line::Comment;
    }
    let setting = line.starts_with(b"SET ") || line.starts_with(b"SELECT pg_catalog.set_config(");
    if !whole {
        return if setting { Line::Setting { timeout: false } } else { Line::Other };
    }
    let text = line.strip_suffix(b"\n").unwrap_or(line);
    let text = text.strip_suffix(b"\r").unwrap_or(text);
    if text.is_empty() {
        Line::Empty
    } else if setting {
        Line::Setting { timeout: text == TIMEOUT }
    } else if let Some(k) = text.strip_prefix(b"\\restrict ").filter(|k| is_key(k)) {
        Line::Restrict(k)
    } else if let Some(k) = text.strip_prefix(b"\\unrestrict ").filter(|k| is_key(k)) {
        Line::Unrestrict(k)
    } else {
        Line::Other
    }
}

/// Whether `text` is a key as pg_dump writes one: letters and digits.
fn is_key(text: &[u8]) -> bool {
    !text.is_empty() && text.iter().all(u8::is_ascii_alphanumeric)
}

/// The file's bytes on their way to psql, line by line: every byte is written as it came but the
/// lines left out.
struct Lines<'w, W: Write> {
    out: &'w mut W,
    /// The current line's bytes so far, while it may still be one of the two.
    line: Vec<u8>,
    /// The rest of the current line goes out as it comes.
    passing: bool,
    /// Every line so far is empty or a `--` comment: the header's `\restrict` may still come.
    head: bool,
    /// [`TIMEOUT`] is left out, and every line so far is empty, a `--` comment, a `\restrict`
    /// line or a setting: it may still come.
    settings: bool,
    /// The key of the header's `\restrict` line, which was left out.
    key: Option<Vec<u8>>,
    /// The last `\unrestrict <key>` line and the empty lines after it: written once another
    /// line follows; at the file's end the line is left out and the empty lines are written.
    held: Vec<u8>,
    /// The length of that line in `held`.
    held_line: usize,
}

impl<W: Write> Lines<'_, W> {
    fn push(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            let end = bytes.iter().position(|b| *b == b'\n').map(|i| i.saturating_add(1));
            let (part, rest) = bytes.split_at(end.unwrap_or(bytes.len()));
            bytes = rest;
            // A line that starts with neither `\`, a line end, nor (in a head) `-`, nor (in the
            // settings) `S` is none of the lines left out: it goes out as it comes.
            let (head, settings) = (self.head || self.settings, self.settings);
            let other = |b: &u8| !matches!(b, b'\\' | b'\r' | b'\n') && (!head || *b != b'-') && (!settings || *b != b'S');
            if !self.passing && self.line.is_empty() && part.first().is_some_and(other) {
                self.head = false;
                self.settings = false;
                self.release()?;
                self.passing = true;
            }
            if self.passing {
                self.out.write_all(part)?;
                self.passing = end.is_none();
                continue;
            }
            self.line.extend_from_slice(part);
            if end.is_some() {
                // A line longer than any of those left out is none of them, however it came.
                let line = std::mem::take(&mut self.line);
                self.end(&line, line.len() <= LINE_MAX)?;
            } else if self.line.len() > LINE_MAX {
                let line = std::mem::take(&mut self.line);
                self.end(&line, false)?;
                self.passing = true;
            }
        }
        Ok(())
    }

    /// A line seen (see [`line_of`] for `whole`): written, held or left out.
    fn end(&mut self, line: &[u8], whole: bool) -> std::io::Result<()> {
        let kind = line_of(line, whole);
        if self.settings {
            match kind {
                Line::Setting { timeout: true } => {
                    self.head = false;
                    return Ok(());
                }
                Line::Empty | Line::Comment | Line::Setting { .. } | Line::Restrict(_) => {}
                Line::Unrestrict(_) | Line::Other => self.settings = false,
            }
        }
        if self.head {
            match kind {
                Line::Empty | Line::Comment => return self.out.write_all(line),
                Line::Restrict(key) => {
                    self.head = false;
                    self.key = Some(key.to_vec());
                    return Ok(());
                }
                Line::Unrestrict(_) | Line::Setting { .. } | Line::Other => self.head = false,
            }
        }
        if !self.held.is_empty() && matches!(kind, Line::Empty) && self.held.len().saturating_add(line.len()) <= HELD_MAX {
            self.held.extend_from_slice(line);
            return Ok(());
        }
        self.release()?;
        match kind {
            Line::Unrestrict(key) if self.key.as_deref() == Some(key) => {
                self.held = line.to_vec();
                self.held_line = line.len();
                Ok(())
            }
            _ => self.out.write_all(line),
        }
    }

    /// Writes what is held: a line followed it.
    fn release(&mut self) -> std::io::Result<()> {
        if self.held.is_empty() {
            return Ok(());
        }
        let held = std::mem::take(&mut self.held);
        self.out.write_all(&held)
    }

    /// The file's end: its last line, which may lack its line end, and what is held.
    fn finish(mut self) -> std::io::Result<()> {
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.end(&line, true)?;
        }
        // The file's last line but for empty ones is its `\unrestrict`: left out.
        self.out.write_all(self.held.get(self.held_line..).unwrap_or(&[]))?;
        self.out.flush()
    }
}

/// A reader that counts the bytes it gave.
struct Counted<'a, R> {
    inner: R,
    read: &'a AtomicU64,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "dbeeKey0123456789abcdefABCDEF012";

    /// The header and the end pg_dump 14.19+ and 18 write around a dump's statements, with
    /// `key` as the file's own key.
    fn dump(key: &str, nl: &str) -> String {
        let lines = [
            "--".to_owned(),
            "-- PostgreSQL database dump".to_owned(),
            "--".to_owned(),
            String::new(),
            format!("\\restrict {key}"),
            String::new(),
            "-- Dumped from database version 18.7".to_owned(),
            "-- Dumped by pg_dump version 18.7".to_owned(),
            String::new(),
            "SET statement_timeout = 0;".to_owned(),
            "COPY public.n (v) FROM stdin;".to_owned(),
            "\\N".to_owned(),
            "\\\\unrestrict x".to_owned(),
            format!("\\\\restrict {key}"),
            "\\.".to_owned(),
            String::new(),
            "--".to_owned(),
            "-- PostgreSQL database dump complete".to_owned(),
            "--".to_owned(),
            String::new(),
            format!("\\unrestrict {key}"),
            String::new(),
        ];
        lines.iter().map(|l| format!("{l}{nl}")).collect()
    }

    /// What dbee writes for `file`, read in one piece, for a PostgreSQL 14 server.
    fn input(file: &[u8]) -> Vec<u8> {
        input_for(file, 14)
    }

    /// What dbee writes for `file`, read in one piece, for a server of major `server_major`.
    fn input_for(file: &[u8], server_major: u32) -> Vec<u8> {
        let mut out = Vec::new();
        write_input_from(file, KEY, server_major, &mut out, &AtomicBool::new(false)).unwrap();
        out
    }

    /// pg_dump 18's head as it writes it of any server (`SET transaction_timeout = 0;` among the
    /// settings), and after it the same line in a function's body, in COPY rows and as a
    /// statement of its own.
    fn dump18(nl: &str) -> String {
        let lines = [
            "--",
            "-- PostgreSQL database dump",
            "--",
            "",
            "\\restrict ABC",
            "",
            "-- Dumped from database version 14.20",
            "-- Dumped by pg_dump version 18.7",
            "",
            "SET statement_timeout = 0;",
            "SET lock_timeout = 0;",
            "SET idle_in_transaction_session_timeout = 0;",
            "SET transaction_timeout = 0;",
            "SET client_encoding = 'UTF8';",
            "SET standard_conforming_strings = on;",
            "SELECT pg_catalog.set_config('search_path', '', false);",
            "SET check_function_bodies = false;",
            "SET row_security = off;",
            "",
            "CREATE FUNCTION public.f() RETURNS void",
            "    LANGUAGE sql",
            "    AS $$",
            "SET transaction_timeout = 0;",
            "$$;",
            "",
            "COPY public.n (v) FROM stdin;",
            "SET transaction_timeout = 0;",
            "\\.",
            "",
            "SET transaction_timeout = 0;",
            "",
            "\\unrestrict ABC",
            "",
        ];
        lines.iter().map(|l| format!("{l}{nl}")).collect()
    }

    /// For a server older than 17 the line `SET transaction_timeout = 0;` among the head's
    /// settings is left out (such a server refuses the setting); for 17 and newer it is written.
    /// The same line later (in a function's body, in COPY rows, as a statement) stays.
    #[test]
    fn the_head_s_transaction_timeout_is_left_out_below_17() {
        for nl in ["\n", "\r\n"] {
            let file = dump18(nl);
            let (restrict, unrestrict, timeout) =
                (format!("\\restrict ABC{nl}"), format!("\\unrestrict ABC{nl}"), format!("SET transaction_timeout = 0;{nl}"));
            let kept = expected(&file, &[&restrict, &unrestrict]);
            let left_out = expected(&file, &[&restrict, &timeout, &unrestrict]);
            for major in [14, 16] {
                assert_eq!(
                    String::from_utf8(input_for(file.as_bytes(), major)).unwrap(),
                    String::from_utf8(left_out.clone()).unwrap(),
                    "{major} {nl:?}"
                );
            }
            for major in [17, 18] {
                assert_eq!(input_for(file.as_bytes(), major), kept, "{major} {nl:?}");
            }
        }
    }

    /// Only that line, only in the head: before the first line that is neither empty, a `--`
    /// comment, a `\restrict` line nor a setting (`SET …`, `SELECT pg_catalog.set_config(…`).
    /// Another spelling, or the line after the head, stays.
    #[test]
    fn only_the_head_s_own_timeout_line_is_left_out() {
        let timeout = "SET transaction_timeout = 0;\n";
        for (file, left) in [
            // The line ends the head in which the file's own `\restrict` is left out.
            ("SET transaction_timeout = 0;\n\\restrict ABC\nSELECT 1;\n", &[timeout][..]),
            (
                "--\n\n\\restrict ABC\nSET a = 1;\nSELECT pg_catalog.set_config('x', '', false);\nSET transaction_timeout = 0;\nCREATE TABLE t ();\n",
                &["\\restrict ABC\n", timeout],
            ),
            ("-- a\nSET transaction_timeout = 0;", &["SET transaction_timeout = 0;"]),
        ] {
            assert_eq!(input(file.as_bytes()), expected(file, left), "{file:?}");
            assert_eq!(input_for(file.as_bytes(), 17), expected(file, left.get(..left.len() - 1).unwrap()), "{file:?}");
        }
        for file in [
            "CREATE TABLE t ();\nSET transaction_timeout = 0;\n",
            "SET a = 1;\nSELECT 1;\nSET transaction_timeout = 0;\n",
            "  \nSET transaction_timeout = 0;\n",
            "\\unrestrict ABC\nSET transaction_timeout = 0;\n",
            "SET transaction_timeout = 0; \n",
            "SET transaction_timeout TO 0;\n",
            "set transaction_timeout = 0;\n",
            "SET  transaction_timeout = 0;\n",
            " SET transaction_timeout = 0;\n",
            "SET transaction_timeout = 0;-- x\n",
            "SET transaction_timeout = 0;SET a = 1;\n",
        ] {
            assert_eq!(input(file.as_bytes()), expected(file, &[]), "{file:?}");
        }
    }

    /// `file` without the lines `left_out` (whole lines, with their line ends), after dbee's
    /// own first line.
    fn expected(file: &str, left_out: &[&str]) -> Vec<u8> {
        let mut rest = file.to_owned();
        for line in left_out {
            let at = rest.find(line).unwrap();
            rest.replace_range(at..at + line.len(), "");
        }
        format!("\\restrict {KEY}\n{rest}").into_bytes()
    }

    /// pg_dump's header `\restrict` and its last `\unrestrict` are left out; the COPY rows that
    /// look like them (escaped by pg_dump) stay, as does every other byte.
    #[test]
    fn a_header_with_the_line_and_its_trailer_are_left_out() {
        let key = "R7xQ2pLm9TfZ0aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789abcdefghijklmno";
        let file = dump(key, "\n");
        let want = expected(&file, &[&format!("\\restrict {key}\n"), &format!("\\unrestrict {key}\n")]);
        assert_eq!(String::from_utf8(input(file.as_bytes())).unwrap(), String::from_utf8(want).unwrap());
    }

    /// A file of a pg_dump older than the `\restrict` release goes to psql as it is.
    #[test]
    fn a_header_without_the_line_is_written_whole() {
        let file = "--\n-- PostgreSQL database dump\n--\n\nSET x = 0;\nCREATE TABLE t (a int);\n\n--\n-- PostgreSQL database dump complete\n--\n\n";
        assert_eq!(input(file.as_bytes()), expected(file, &[]));
    }

    /// Only the first line that is neither empty nor a `--` comment can be the header's: a
    /// `\restrict` after a statement, after a line of spaces, or with a key of other characters
    /// stays, and psql refuses it. With no header line left out, no trailer is left out either.
    #[test]
    fn a_restrict_line_not_first_after_comments_is_kept() {
        for file in [
            "SET x = 0;\n\\restrict ABC\nSELECT 1;\n\\unrestrict ABC\n",
            "--\n  \n\\restrict ABC\n\\unrestrict ABC\n",
            "-- a\n\\restrict A-B\n\\unrestrict A-B\n",
            "-- a\n\\restrict \n",
            "-- a\n \\restrict ABC\n",
            "-- a\n\\restrict  ABC\n",
        ] {
            assert_eq!(input(file.as_bytes()), expected(file, &[]), "{file:?}");
        }
    }

    /// A trailer with another key than the header's stays (psql refuses it: wrong key).
    #[test]
    fn a_trailer_with_another_key_is_kept() {
        let file = "--\n\\restrict ABC\nSELECT 1;\n\\unrestrict XYZ\n\n";
        assert_eq!(input(file.as_bytes()), expected(file, &["\\restrict ABC\n"]));
    }

    /// The `\unrestrict` that is not the last line but for empty ones stays.
    #[test]
    fn a_trailer_followed_by_text_is_kept() {
        for file in [
            "--\n\\restrict ABC\n\\unrestrict ABC\n\nSELECT 1;\n",
            "--\n\\restrict ABC\n\\unrestrict ABC\n \n",
            "\\restrict ABC\n\\unrestrict ABC\n-- end\n",
        ] {
            assert_eq!(input(file.as_bytes()), expected(file, &["\\restrict ABC\n"]), "{file:?}");
        }
    }

    /// The empty lines after the trailer are written; a trailer without its line end is the
    /// last line too.
    #[test]
    fn the_empty_lines_after_the_trailer_stay() {
        let file = "\\restrict ABC\nSELECT 1;\n\\unrestrict ABC\n\n\r\n\n";
        assert_eq!(input(file.as_bytes()), expected(file, &["\\restrict ABC\n", "\\unrestrict ABC\n"]));
        let file = "\\restrict ABC\nSELECT 1;\n\\unrestrict ABC";
        assert_eq!(input(file.as_bytes()), expected(file, &["\\restrict ABC\n", "\\unrestrict ABC"]));
    }

    /// A file of CRLF line ends: both lines are found and left out with their `\r\n`; every
    /// other line keeps its `\r`.
    #[test]
    fn crlf_files() {
        let file = dump("ABC", "\r\n");
        let want = expected(&file, &["\\restrict ABC\r\n", "\\unrestrict ABC\r\n"]);
        assert_eq!(input(file.as_bytes()), want);
        assert!(input(file.as_bytes()).windows(2).filter(|w| w == b"\r\n").count() > 15);
    }

    /// A gzip file is written gunzipped, with the same two lines left out; the bytes counted are
    /// the file's on the disk.
    #[test]
    fn a_gz_file() {
        let file = dump("ABC", "\n");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(file.as_bytes()).unwrap();
        let gz = gz.finish().unwrap();
        let path = crate::secrets::test_base().join(format!("restrict-{}.sql.gz", std::process::id()));
        std::fs::write(&path, &gz).unwrap();
        let (mut out, read) = (Vec::new(), AtomicU64::new(0));
        write_input(&path, KEY, 14, &mut out, &read, &AtomicBool::new(false)).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(out, expected(&file, &["\\restrict ABC\n", "\\unrestrict ABC\n"]));
        assert_eq!(read.load(Ordering::Relaxed), gz.len() as u64);
        // A gzip stream cut short is the file's error, not its end.
        let cut = gz.get(..gz.len() - 12).unwrap();
        let e = write_input_from(cut, KEY, 14, &mut Vec::new(), &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(e, InputError::Read(_)), "{e:?}");
    }

    /// The same output however the file's bytes are cut into pieces.
    #[test]
    fn pieces_of_any_size_give_the_same_input() {
        /// A reader that gives at most `n` bytes per call.
        struct Trickle<'a>(&'a [u8], usize);
        impl Read for Trickle<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(self.1).min(buf.len());
                let (head, rest) = self.0.split_at(n);
                buf.get_mut(..n).unwrap().copy_from_slice(head);
                self.0 = rest;
                Ok(n)
            }
        }
        for file in [dump("ABC", "\n"), dump("ABC", "\r\n"), dump18("\n"), dump18("\r\n"), "\\restrict ABC\nSELECT 1;\n\\unrestrict ABC".to_owned()] {
            let whole = input(file.as_bytes());
            for n in [1, 2, 3, 7, 64] {
                let mut out = Vec::new();
                write_input_from(Trickle(file.as_bytes(), n), KEY, 14, &mut out, &AtomicBool::new(false)).unwrap();
                assert_eq!(out, whole, "{n}: {file:?}");
            }
        }
    }

    /// A line longer than any of the two can be goes out as it is, even when it starts like one.
    #[test]
    fn long_lines_are_written_as_they_are() {
        let long = "A".repeat(5000);
        let file = format!("-- {long}\n\\restrict {long}\nSELECT '{long}';\n\\unrestrict {long}\n");
        assert_eq!(input(file.as_bytes()), expected(&file, &[]));
        let file = format!("-- {long}\n\\restrict ABC\nSELECT '{long}';\n\\unrestrict ABC\n");
        assert_eq!(input(file.as_bytes()), expected(&file, &["\\restrict ABC\n", "\\unrestrict ABC\n"]));
    }

    /// A stop ends the writing; a psql that took no more input is the writer's error.
    #[test]
    fn a_stop_and_a_closed_input_end_the_writing() {
        let file = dump("ABC", "\n");
        let e = write_input_from(file.as_bytes(), KEY, 14, &mut Vec::new(), &AtomicBool::new(true)).unwrap_err();
        assert!(matches!(e, InputError::Stopped), "{e:?}");
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let e = write_input_from(file.as_bytes(), KEY, 14, &mut Closed, &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(e, InputError::Write(_)), "{e:?}");
        let e =
            write_input(Path::new("/nonexistent/dbee/dump.sql"), KEY, 14, &mut Vec::new(), &AtomicU64::new(0), &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(e, InputError::Read(_)), "{e:?}");
    }

    /// Keys are 32 letters and digits, a new one each time.
    #[test]
    fn keys_are_new_letters_and_digits() {
        let (a, b) = (new_key().unwrap(), new_key().unwrap());
        assert_eq!((a.len(), b.len()), (KEY_LEN, KEY_LEN));
        assert!(a.bytes().chain(b.bytes()).all(|c| c.is_ascii_alphanumeric()), "{a} {b}");
        assert_ne!(a, b);
    }
}
