//! CSV.

use std::io::Read;

use super::Sink;
use super::read::{Input, RawValue, ReadError, ReadErrorKind, ReadLimits, Taken};
use crate::cell::{Cell, Column};

/// What separates a CSV record's fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Delimiter {
    #[default]
    Comma,
    Semicolon,
    Tab,
}

impl Delimiter {
    pub const ALL: [Delimiter; 3] = [Delimiter::Comma, Delimiter::Semicolon, Delimiter::Tab];

    pub fn byte(self) -> u8 {
        match self {
            Delimiter::Comma => b',',
            Delimiter::Semicolon => b';',
            Delimiter::Tab => b'\t',
        }
    }

    /// The delimiter written as `text` (`","`, `";"` or a tab), as the export's params and
    /// settings give it.
    pub fn from_text(text: &str) -> Option<Delimiter> {
        Delimiter::ALL.into_iter().find(|d| text.as_bytes() == [d.byte()])
    }
}

/// How a CSV file is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CsvOptions {
    pub delimiter: Delimiter,
    /// A first record with the column names.
    pub header: bool,
}

impl Default for CsvOptions {
    fn default() -> CsvOptions {
        CsvOptions { delimiter: Delimiter::Comma, header: true }
    }
}

/// Writes CSV: [`CsvWriter::start`] once with the columns, then [`CsvWriter::row`] per row.
///
/// Each record ends in `\n`. A field is quoted when it holds the delimiter, a quote, `\n` or `\r`,
/// each quote in it doubled; NULL is a bare empty field and an empty string `""`, so a reader
/// keeps them apart (Postgres's own CSV rule). The text is UTF-8 with no byte order mark.
#[derive(Clone, Copy, Debug)]
pub struct CsvWriter {
    options: CsvOptions,
}

impl CsvWriter {
    pub fn new(options: CsvOptions) -> CsvWriter {
        CsvWriter { options }
    }

    /// The header record, when the options ask for one.
    pub fn start<S: Sink>(&self, out: &mut S, columns: &[Column]) -> Result<(), S::Error> {
        if self.options.header {
            self.record(out, columns.iter().map(|c| Some(c.name.as_str())))?;
        }
        Ok(())
    }

    /// One record.
    pub fn row<S: Sink>(&self, out: &mut S, cells: &[Cell]) -> Result<(), S::Error> {
        self.record(out, cells.iter().map(Option::as_deref))
    }

    fn record<'a, S: Sink>(&self, out: &mut S, fields: impl Iterator<Item = Option<&'a str>>) -> Result<(), S::Error> {
        self.fields(out, |f| fields.into_iter().try_for_each(f))?;
        out.push_byte(b'\n')
    }

    /// One record's fields without its line break: `each` calls the function it is given with each
    /// field in turn, stopping at its first error.
    pub fn fields<S: Sink>(
        &self,
        out: &mut S,
        each: impl FnOnce(&mut dyn FnMut(Option<&str>) -> Result<(), S::Error>) -> Result<(), S::Error>,
    ) -> Result<(), S::Error> {
        let d = self.options.delimiter.byte();
        delimited_fields(out, d, each, |out, v| match v {
            "" => out.push_str("\"\""),
            v if needs_quotes(v, d) => quoted(out, v),
            v => out.push_str(v),
        })
    }
}

/// A record's fields separated by `delimiter`, each value written by `field`, NULL as nothing.
/// The delimiters before a value are written together, so a row of many NULLs costs little more
/// than counting them. `each` calls the function it is given with each field in turn.
pub fn delimited_fields<S: Sink>(
    out: &mut S,
    delimiter: u8,
    each: impl FnOnce(&mut dyn FnMut(Option<&str>) -> Result<(), S::Error>) -> Result<(), S::Error>,
    field: impl Fn(&mut S, &str) -> Result<(), S::Error>,
) -> Result<(), S::Error> {
    let (mut first, mut owed) = (true, 0usize);
    each(&mut |v| {
        if !std::mem::take(&mut first) {
            owed = owed.saturating_add(1);
        }
        match v {
            Some(v) => {
                out.push_repeated(delimiter, std::mem::take(&mut owed))?;
                field(out, v)
            }
            None => Ok(()),
        }
    })?;
    out.push_repeated(delimiter, owed)
}

/// Whether a CSV field `s` must be quoted with `delimiter`: it holds the delimiter, a quote, `\n`
/// or `\r`; it is exactly `\.`, which alone on a line ends the data of Postgres's
/// `COPY … FROM STDIN` before 18; or it starts with U+FEFF, which at the file's start a reader
/// takes for a byte order mark. (An empty string is quoted too, to keep it apart from NULL:
/// [`CsvWriter`].)
pub fn needs_quotes(s: &str, delimiter: u8) -> bool {
    // One fast search per character beats one pass that compares each byte with them all.
    s == "\\." || s.starts_with('\u{feff}') || [char::from(delimiter), '"', '\n', '\r'].iter().any(|&c| s.contains(c))
}

/// `s` in double quotes, each `"` in it doubled.
pub fn quoted<S: Sink>(out: &mut S, s: &str) -> Result<(), S::Error> {
    out.push_byte(b'"')?;
    for (i, part) in s.split('"').enumerate() {
        if i > 0 {
            out.push_str("\"\"")?;
        }
        out.push_str(part)?;
    }
    out.push_byte(b'"')
}

/// One record of a file: its 1-based number (a CSV header not counted), the line it starts on, and
/// its values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub row: u64,
    pub line: u64,
    pub values: Vec<RawValue>,
}

/// Reads CSV a record at a time: [`CsvReader::new`] reads the header, [`CsvReader::next_record`]
/// each record after it, nothing more of the file held than one record and a chunk of bytes.
///
/// The rules are the writer's ([`CsvWriter`]) read back: a bare empty field is NULL and a quoted
/// `""` the empty text; a field in quotes may hold anything, `""` in it being one quote; a record
/// ends at `\n`, `\r\n` or `\r` outside quotes. A quote inside a field that did not start with one
/// is kept as text. Every record must have the header's field count (a ragged row is an error that
/// names it), except an empty line in a file of several columns, which is skipped. A UTF-8 byte
/// order mark is skipped.
pub struct CsvReader<R> {
    input: Input<R>,
    delimiter: u8,
    limits: ReadLimits,
    header: Vec<String>,
    rows: u64,
}

impl<R: Read> CsvReader<R> {
    /// The reader of `source` with `delimiter` (an ASCII byte other than a quote or a line break),
    /// its header read: [`ReadErrorKind::Empty`] when the file has none.
    pub fn new(source: R, delimiter: u8, limits: ReadLimits) -> Result<CsvReader<R>, ReadError> {
        let input = Input::new(source)?;
        if !delimiter.is_ascii() || matches!(delimiter, b'"' | b'\r' | b'\n') {
            return Err(input.error(None, ReadErrorKind::Syntax("a delimiter other than a quote or a line break")));
        }
        let mut reader = CsvReader { input, delimiter, limits, header: Vec::new(), rows: 0 };
        let Some((_, names)) = reader.record(None)? else { return Err(reader.input.error(None, ReadErrorKind::Empty)) };
        reader.header = names.into_iter().map(|v| v.text().unwrap_or_default().to_owned()).collect();
        Ok(reader)
    }

    /// The header's names, in file order (a bare empty name is `""`).
    pub fn header(&self) -> &[String] {
        &self.header
    }

    /// The file started with a UTF-8 byte order mark.
    pub fn bom(&self) -> bool {
        self.input.bom()
    }

    /// The next record; `None` after the last.
    pub fn next_record(&mut self) -> Result<Option<Record>, ReadError> {
        loop {
            let row = self.rows.saturating_add(1);
            let Some((line, values)) = self.record(Some(row))? else { return Ok(None) };
            if values.len() != self.header.len() {
                if values == [RawValue::Null] && self.header.len() > 1 {
                    continue;
                }
                let kind = ReadErrorKind::Ragged { expected: self.header.len(), found: values.len() };
                return Err(ReadError { row: Some(row), line, byte: 1, kind });
            }
            self.rows = row;
            return Ok(Some(Record { row, line, values }));
        }
    }

    /// The next record's line and fields; `None` at the end of the file.
    fn record(&mut self, row: Option<u64>) -> Result<Option<(u64, Vec<RawValue>)>, ReadError> {
        let line = self.input.line();
        if self.input.peek()?.is_none() {
            return Ok(None);
        }
        let mut values = Vec::new();
        let mut bytes = 0usize;
        loop {
            if values.len() >= self.limits.columns {
                return Err(self.input.error(row, ReadErrorKind::TooManyColumns { max: self.limits.columns }));
            }
            let (value, ended) = self.field(row, self.limits.value.min(self.limits.record.saturating_sub(bytes)))?;
            bytes = bytes.saturating_add(value.text().map_or(0, str::len));
            values.push(value);
            if ended {
                return Ok(Some((line, values)));
            }
        }
    }

    /// One field, and whether it ended its record. `max` is what is left of the caps: a field past
    /// it is too long, for the value's cap or the record's.
    fn field(&mut self, row: Option<u64>, max: usize) -> Result<(RawValue, bool), ReadError> {
        let too_long = |input: &Input<R>, limits: &ReadLimits| {
            let kind = if max >= limits.value {
                ReadErrorKind::ValueTooLong { max: limits.value }
            } else {
                ReadErrorKind::RecordTooLong { max: limits.record }
            };
            input.error(row, kind)
        };
        let mut text = Taken::new(max);
        if self.input.peek()? == Some(b'"') {
            let (line, byte) = self.input.place();
            self.input.next(row)?;
            loop {
                match self.input.next(row)? {
                    None => {
                        // Cut when the quote opened on the file's last line: nothing but line
                        // breaks after the value's first one.
                        let last_line = text
                            .bytes
                            .iter()
                            .position(|b| matches!(b, b'\n' | b'\r'))
                            .is_none_or(|at| text.bytes.get(at..).unwrap_or_default().iter().all(|b| matches!(b, b'\n' | b'\r')));
                        let kind = if last_line { ReadErrorKind::OpenQuote } else { ReadErrorKind::UnclosedQuote };
                        return Err(ReadError { row, line, byte, kind });
                    }
                    Some(b'"') if self.input.peek()? == Some(b'"') => {
                        self.input.next(row)?;
                        if !text.push(b'"') {
                            return Err(too_long(&self.input, &self.limits));
                        }
                    }
                    Some(b'"') => break,
                    Some(b) => {
                        if !text.push(b) {
                            return Err(too_long(&self.input, &self.limits));
                        }
                    }
                }
            }
            let ended = match self.input.peek()? {
                Some(b) if b == self.delimiter => false,
                None | Some(b'\r' | b'\n') => true,
                Some(_) => return Err(self.input.error(row, ReadErrorKind::AfterQuote)),
            };
            self.end_field(row)?;
            return Ok((RawValue::Text(text.text()), ended));
        }
        loop {
            match self.input.peek()? {
                Some(b) if b == self.delimiter => {
                    self.end_field(row)?;
                    return Ok((bare(text), false));
                }
                None | Some(b'\r' | b'\n') => {
                    self.end_field(row)?;
                    return Ok((bare(text), true));
                }
                Some(b) => {
                    self.input.next(row)?;
                    if !text.push(b) {
                        return Err(too_long(&self.input, &self.limits));
                    }
                }
            }
        }
    }

    /// Takes what ends a field: its delimiter, or its record's line break (`\r\n` as one).
    fn end_field(&mut self, row: Option<u64>) -> Result<(), ReadError> {
        if self.input.next(row)? == Some(b'\r') && self.input.peek()? == Some(b'\n') {
            self.input.next(row)?;
        }
        Ok(())
    }
}

/// A field without quotes: NULL when empty.
fn bare(text: Taken) -> RawValue {
    if text.bytes.is_empty() { RawValue::Null } else { RawValue::Text(text.text()) }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn csv(options: CsvOptions, names: &[&str], rows: &[Vec<Option<&str>>]) -> String {
        let columns: Vec<Column> = names.iter().map(|n| Column::untyped(n)).collect();
        let w = CsvWriter::new(options);
        let mut out = String::new();
        let Ok(()) = w.start(&mut out, &columns);
        for row in rows {
            let cells: Vec<Cell> = row.iter().map(|v| v.map(str::to_owned)).collect();
            let Ok(()) = w.row(&mut out, &cells);
        }
        out
    }

    fn comma() -> CsvOptions {
        CsvOptions::default()
    }

    /// The fields of `text`, read by the CSV rules the writer follows: a field in quotes may hold
    /// anything, `""` in it being one quote; a field without quotes is NULL when empty.
    fn read(text: &str, delimiter: u8) -> Vec<Vec<Option<String>>> {
        let (mut rows, mut row, mut field, mut quoted) = (Vec::new(), Vec::new(), String::new(), false);
        let mut chars = text.chars().peekable();
        let d = char::from(delimiter);
        let end_field = |row: &mut Vec<Option<String>>, field: &mut String, quoted: &mut bool| {
            row.push(if *quoted || !field.is_empty() { Some(std::mem::take(field)) } else { None });
            *quoted = false;
        };
        while let Some(c) = chars.next() {
            match c {
                '"' if field.is_empty() && !quoted => {
                    quoted = true;
                    loop {
                        match chars.next() {
                            Some('"') if chars.peek() == Some(&'"') => {
                                chars.next();
                                field.push('"');
                            }
                            Some('"') => break,
                            Some(c) => field.push(c),
                            None => panic!("an open quote in {text:?}"),
                        }
                    }
                }
                '\n' => {
                    end_field(&mut row, &mut field, &mut quoted);
                    rows.push(std::mem::take(&mut row));
                }
                c if c == d => end_field(&mut row, &mut field, &mut quoted),
                c => {
                    assert!(!quoted, "text after a closing quote in {text:?}");
                    field.push(c);
                }
            }
        }
        assert!(row.is_empty() && field.is_empty(), "the last record has no line break: {text:?}");
        rows
    }

    #[test]
    fn csv_null_is_a_bare_field_and_empty_is_quoted() {
        let text = csv(comma(), &["a", "b", "c"], &[vec![None, Some(""), Some("x")], vec![Some(""), None, None]]);
        assert_eq!(text, "a,b,c\n,\"\",x\n\"\",,\n");
        assert_eq!(
            read(&text, b','),
            [
                vec![Some("a".to_owned()), Some("b".to_owned()), Some("c".to_owned())],
                vec![None, Some(String::new()), Some("x".to_owned())],
                vec![Some(String::new()), None, None],
            ]
        );
        // One column: NULL is an empty line, the empty string `""`.
        assert_eq!(csv(CsvOptions { header: false, ..comma() }, &["a"], &[vec![None], vec![Some("")]]), "\n\"\"\n");
    }

    #[test]
    fn csv_quotes_delimiters_quotes_and_newlines() {
        let rows = [vec![Some("a,b"), Some("say \"hi\""), Some("one\ntwo"), Some("cr\rlf"), Some("plain é 🐙"), Some(" spaced ")]];
        assert_eq!(
            csv(comma(), &["x", "y", "z", "w", "v", "u"], &rows),
            "x,y,z,w,v,u\n\"a,b\",\"say \"\"hi\"\"\",\"one\ntwo\",\"cr\rlf\",plain é 🐙, spaced \n"
        );
        // Column names follow the same rules.
        assert_eq!(csv(comma(), &["a,b", "\"q\"", ""], &[]), "\"a,b\",\"\"\"q\"\"\",\"\"\n");
    }

    #[test]
    fn csv_delimiter_comma_semicolon_tab() {
        let rows = [vec![Some("1,5"), Some("a;b"), Some("t\tu"), None]];
        let names = ["n", "s", "t", "z"];
        let with = |delimiter| csv(CsvOptions { delimiter, header: true }, &names, &rows);
        assert_eq!(with(Delimiter::Comma), "n,s,t,z\n\"1,5\",a;b,t\tu,\n");
        assert_eq!(with(Delimiter::Semicolon), "n;s;t;z\n1,5;\"a;b\";t\tu;\n");
        assert_eq!(with(Delimiter::Tab), "n\ts\tt\tz\n1,5\ta;b\t\"t\tu\"\t\n");
        for (text, d) in [(",", Delimiter::Comma), (";", Delimiter::Semicolon), ("\t", Delimiter::Tab)] {
            assert_eq!(Delimiter::from_text(text), Some(d));
        }
        assert_eq!(Delimiter::from_text("||"), None);
        assert_eq!(Delimiter::from_text(""), None);
    }

    #[test]
    fn csv_header_on_off() {
        let rows = [vec![Some("1"), Some("Ann")]];
        assert_eq!(csv(comma(), &["id", "name"], &rows), "id,name\n1,Ann\n");
        assert_eq!(csv(CsvOptions { header: false, ..comma() }, &["id", "name"], &rows), "1,Ann\n");
        // No rows: the header alone, or nothing.
        assert_eq!(csv(comma(), &["id", "name"], &[]), "id,name\n");
        assert_eq!(csv(CsvOptions { header: false, ..comma() }, &["id", "name"], &[]), "");
    }

    #[test]
    fn csv_no_byte_order_mark() {
        let text = csv(comma(), &["ü"], &[vec![Some("\u{feff}x")]]);
        assert!(text.starts_with("ü\n"), "{text:?}");
        // A BOM at a value's start is the value's own, kept, in quotes: no reader takes it for the
        // file's mark, also in the file's first field.
        assert_eq!(text, "ü\n\"\u{feff}x\"\n");
        assert_eq!(csv(comma(), &["\u{feff}id"], &[]), "\"\u{feff}id\"\n");
    }

    /// `\.` alone on a line ends the data of Postgres's `COPY … FROM STDIN` before 18: a field
    /// that is exactly `\.` is quoted, which every CSV reader reads as the same text.
    #[test]
    fn csv_quotes_a_lone_backslash_dot() {
        assert_eq!(csv(comma(), &["a"], &[vec![Some("\\.")], vec![Some("\\.x")]]), "a\n\"\\.\"\n\\.x\n");
        assert_eq!(csv(comma(), &["\\."], &[]), "\"\\.\"\n");
    }

    fn cell() -> impl Strategy<Value = Option<String>> {
        prop::option::of(prop_oneof![".*", "[,;\t\"\r\n a]{0,6}"])
    }

    /// Every record of `text` with `delimiter`: the header, then each record's row, line and values.
    fn read_all(text: &[u8], delimiter: u8, limits: ReadLimits) -> Result<(Vec<String>, Vec<Record>), ReadError> {
        let mut r = CsvReader::new(text, delimiter, limits)?;
        let mut records = Vec::new();
        while let Some(rec) = r.next_record()? {
            records.push(rec);
        }
        Ok((r.header().to_vec(), records))
    }

    fn texts(records: &[Record]) -> Vec<Vec<Option<&str>>> {
        records.iter().map(|r| r.values.iter().map(RawValue::text).collect()).collect()
    }

    #[test]
    fn csv_reader_bare_empty_is_null_quoted_empty_is_empty() {
        let (header, records) = read_all(b"a,b,c\n,\"\",x\n\"\",,\n", b',', ReadLimits::FILE).unwrap();
        assert_eq!(header, ["a", "b", "c"]);
        assert_eq!(records[0].values, [RawValue::Null, RawValue::Text(String::new()), RawValue::Text("x".into())]);
        assert_eq!(records[1].values, [RawValue::Text(String::new()), RawValue::Null, RawValue::Null]);
        // One column: an empty line is NULL, `""` the empty text, with or without a last line break.
        for text in [&b"a\n\n\"\"\n"[..], b"a\n\n\"\""] {
            let (_, records) = read_all(text, b',', ReadLimits::FILE).unwrap();
            assert_eq!(texts(&records), [vec![None], vec![Some("")]], "{text:?}");
        }
        // Also the last line: the writer ends a one-column file whose last value is NULL so.
        let (_, records) = read_all(b"name\nAnn\n\n", b',', ReadLimits::FILE).unwrap();
        assert_eq!(texts(&records), [vec![Some("Ann")], vec![None]]);
        assert_eq!(csv(comma(), &["name"], &[vec![Some("Ann")], vec![None]]), "name\nAnn\n\n");
        // Several columns: an empty line is no row.
        let (_, records) = read_all(b"a;b\n1;2\n\n3;4\n", b';', ReadLimits::FILE).unwrap();
        assert_eq!(texts(&records), [vec![Some("1"), Some("2")], vec![Some("3"), Some("4")]]);
        assert_eq!((records[1].row, records[1].line), (2, 4));
    }

    #[test]
    fn csv_reader_quotes_newlines_crlf_bom() {
        let text = "\u{feff}id\tnote\r\n1\t\"two\r\nlines, \"\"quoted\"\"\"\r\n2\tsay \"hi\"\r3\t\"\"\"\"\n4\tlast";
        let mut r = CsvReader::new(text.as_bytes(), b'\t', ReadLimits::FILE).unwrap();
        assert!(r.bom(), "the byte order mark is taken, not a name's");
        assert_eq!(r.header(), ["id", "note"]);
        let mut got = Vec::new();
        while let Some(rec) = r.next_record().unwrap() {
            got.push((rec.row, rec.line, rec.values.iter().map(|v| v.text().map(str::to_owned)).collect::<Vec<_>>()));
        }
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            got,
            [
                (1, 2, vec![s("1"), s("two\r\nlines, \"quoted\"")]),
                // A quote inside a field that did not start with one is text.
                (2, 4, vec![s("2"), s("say \"hi\"")]),
                (3, 5, vec![s("3"), s("\"")]),
                (4, 6, vec![s("4"), s("last")]),
            ]
        );
        assert!(!CsvReader::new(&b"a\n1\n"[..], b',', ReadLimits::FILE).unwrap().bom());
        // An open quote, text after a closing quote: where they are.
        // An open quote is where its field starts, not where the file ends.
        let e = read_all(b"a,b\n1,\"open\n", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte, e.kind), (Some(1), 2, 3, ReadErrorKind::OpenQuote));
        // A quote left open with whole lines after it: a stray quote, not a file cut short.
        let e = read_all(b"a,b\n1,2\n3,\"open\nmore\nlines", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte), (Some(2), 3, 3));
        assert_ne!(e.kind, ReadErrorKind::OpenQuote, "{e}");
        assert!(!e.to_string().contains("cut"), "{e}");
        let e = read_all(b"a,b\n\"x,1\n2,3\n", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte), (Some(1), 2, 1));
        assert!(!e.to_string().contains("cut"), "{e}");
        assert!(e.to_string().contains("not closed"), "{e}");
        // Open on the file's last line, with or without a line break after it: the file was cut.
        let e = read_all(b"a,b\n1,2\n3,\"open", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte, e.kind), (Some(2), 3, 3, ReadErrorKind::OpenQuote));
        // A whole file whose last byte is a Windows-1252 letter (é) with nothing before it that is
        // not ASCII: a byte that is not UTF-8, so the encoding is asked for; after a UTF-8 letter
        // the same end is a cut character.
        let e = read_all(b"a\nJos\xE9", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte, e.kind), (Some(1), 2, 4, ReadErrorKind::NotUtf8));
        let e = read_all(b"a\nJos\xC3", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!(e.kind, ReadErrorKind::NotUtf8);
        let e = read_all(b"a\n\xC3\xBC\nJos\xE9", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte, e.kind), (Some(2), 3, 4, ReadErrorKind::Cut("UTF-8")));
        let e = read_all(b"a,b\n1,2\n3,\"x\"y\n", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte, e.kind), (Some(2), 3, 6, ReadErrorKind::AfterQuote));
        // Not UTF-8: the line and the byte.
        let e = read_all(b"a,b\n1,caf\xE9\n", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.byte, e.kind), (Some(1), 2, 6, ReadErrorKind::NotUtf8));
        // No header: nothing to read.
        assert_eq!(read_all(b"", b',', ReadLimits::FILE).unwrap_err().kind, ReadErrorKind::Empty);
        assert_eq!(read_all(b"\xEF\xBB\xBF", b',', ReadLimits::FILE).unwrap_err().kind, ReadErrorKind::Empty);
        assert!(matches!(read_all(b"a\n", b'"', ReadLimits::FILE).unwrap_err().kind, ReadErrorKind::Syntax(_)));
    }

    #[test]
    fn csv_reader_ragged_row_is_named() {
        let e = read_all(b"id,name\n1,Ann\n2,Bo,extra\n3,Cy\n", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line, e.kind.clone()), (Some(2), 3, ReadErrorKind::Ragged { expected: 2, found: 3 }));
        assert_eq!(e.to_string(), "the row has 3 fields, where the header has 2 (row 2, line 3, byte 1)");
        let e = read_all(b"id,name\n1\n", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!(e.kind, ReadErrorKind::Ragged { expected: 2, found: 1 });
        // A record over several lines is named by the line it starts on.
        let e = read_all(b"a,b\n\"x\ny\",1,2\n", b',', ReadLimits::FILE).unwrap_err();
        assert_eq!((e.row, e.line), (Some(1), 2));
    }

    #[test]
    fn csv_reader_caps_values_records_and_columns() {
        let limits = ReadLimits { value: 4, record: 6, columns: 3, depth: 128 };
        assert!(read_all(b"a,b\n1234,12\n", b',', limits).is_ok());
        let e = read_all(b"a,b\n12345,1\n", b',', limits).unwrap_err();
        assert_eq!((e.row, e.kind), (Some(1), ReadErrorKind::ValueTooLong { max: 4 }));
        assert_eq!(read_all(b"a,b\n\"12345\",1\n", b',', limits).unwrap_err().kind, ReadErrorKind::ValueTooLong { max: 4 });
        assert_eq!(read_all(b"a,b\n1234,123\n", b',', limits).unwrap_err().kind, ReadErrorKind::RecordTooLong { max: 6 });
        assert_eq!(read_all(b"a,b,c,d\n", b',', limits).unwrap_err().kind, ReadErrorKind::TooManyColumns { max: 3 });
        assert_eq!(read_all(b"a\n,,,\n", b',', limits).unwrap_err().kind, ReadErrorKind::TooManyColumns { max: 3 });
        assert_eq!(ReadLimits::FILE, ReadLimits { value: 256 * 1024 * 1024, record: 256 * 1024 * 1024, columns: 10_000, depth: 128 });
    }

    /// A source that hands out at most `step` bytes a read, so records cross the reader's chunks.
    struct Steps<'a>(&'a [u8], usize);

    impl std::io::Read for Steps<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.1.min(buf.len()).min(self.0.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    proptest! {
        /// Any bytes, any delimiter, small caps: an answer, never a panic, and only as many values
        /// as the caps allow.
        #[test]
        fn csv_reader_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..400), d in prop::sample::select(vec![b',', b';', b'\t', b'"']), step in 1usize..9) {
            let limits = ReadLimits { value: 16, record: 40, columns: 6, depth: 4 };
            if let Ok(mut r) = CsvReader::new(Steps(&bytes, step), d, limits) {
                prop_assert!(r.header().len() <= 6);
                while let Ok(Some(rec)) = r.next_record() {
                    prop_assert!(rec.values.len() == r.header().len() && rec.values.iter().all(|v| v.text().map_or(0, str::len) <= 16));
                }
            }
        }

        /// What the writer writes, the reader reads back: the names, and each cell, NULL and `""`
        /// kept apart, whatever the chunks the file comes in.
        #[test]
        fn csv_written_reads_back(
            delimiter in prop::sample::select(Delimiter::ALL.to_vec()),
            names in prop::collection::vec(".*", 1..5),
            rows in prop::collection::vec(prop::collection::vec(cell(), 5), 0..6),
            step in 1usize..64,
        ) {
            let columns: Vec<Column> = names.iter().map(|n| Column::untyped(n)).collect();
            let rows: Vec<Vec<Option<String>>> = rows.into_iter().map(|r| r.into_iter().take(names.len()).collect()).collect();
            let w = CsvWriter::new(CsvOptions { delimiter, header: true });
            let mut out = String::new();
            let Ok(()) = w.start(&mut out, &columns);
            for row in &rows {
                let Ok(()) = w.row(&mut out, row);
            }
            let mut r = CsvReader::new(Steps(out.as_bytes(), step), delimiter.byte(), ReadLimits::FILE).unwrap();
            prop_assert_eq!(r.header(), &names[..]);
            let mut back = Vec::new();
            while let Some(rec) = r.next_record().unwrap() {
                back.push(rec.values.iter().map(|v| v.text().map(str::to_owned)).collect::<Vec<_>>());
            }
            prop_assert_eq!(back, rows);
        }
    }

    proptest! {
        /// Any names, cells and options: no panic, and the text reads back as the cells, NULL and
        /// `""` kept apart.
        #[test]
        fn csv_writer_never_panics(
            delimiter in prop::sample::select(Delimiter::ALL.to_vec()),
            header in any::<bool>(),
            names in prop::collection::vec(".*", 1..5),
            rows in prop::collection::vec(prop::collection::vec(cell(), 1..5), 0..6),
        ) {
            let options = CsvOptions { delimiter, header };
            let columns: Vec<Column> = names.iter().map(|n| Column::untyped(n)).collect();
            let w = CsvWriter::new(options);
            let mut out = String::new();
            let Ok(()) = w.start(&mut out, &columns);
            for row in &rows {
                let Ok(()) = w.row(&mut out, row);
            }
            let mut want: Vec<Vec<Option<String>>> = Vec::new();
            if header {
                want.push(names.iter().cloned().map(Some).collect());
            }
            want.extend(rows.iter().cloned());
            prop_assert_eq!(read(&out, delimiter.byte()), want);
        }
    }
}
