//! CSV.

use super::Sink;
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
