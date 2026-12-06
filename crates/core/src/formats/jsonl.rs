//! JSON Lines: one JSON object per row, each on its own line ending in `\n`, by the
//! value rules of [`super::json`]. No rows, no lines. UTF-8, no byte order mark.

use std::io::Read;

use super::Sink;
use super::json::{JsonRecord, ObjectWriter, Scanner};
use super::read::{ReadError, ReadErrorKind, ReadLimits};
use crate::cell::{Cell, Column};

/// Writes JSON Lines: [`JsonLinesWriter::row`] per row.
#[derive(Clone, Debug, Default)]
pub struct JsonLinesWriter {
    object: ObjectWriter,
}

impl JsonLinesWriter {
    pub fn new(columns: &[Column]) -> JsonLinesWriter {
        JsonLinesWriter { object: ObjectWriter::new(columns) }
    }

    pub fn row<S: Sink>(&self, out: &mut S, cells: &[Cell]) -> Result<(), S::Error> {
        self.object.write(out, cells)?;
        out.push_byte(b'\n')
    }
}

/// Reads JSON Lines: one object per line, read as [`JsonReader`] reads an array's objects (the
/// object counting as nesting 1). Empty lines are skipped; a line with more than its object is an
/// error that names the row and the line.
pub struct JsonLinesReader<R> {
    scanner: Scanner<R>,
    rows: u64,
}

impl<R: Read> JsonLinesReader<R> {
    pub fn new(source: R, limits: ReadLimits) -> Result<JsonLinesReader<R>, ReadError> {
        Ok(JsonLinesReader { scanner: Scanner::new(source, limits)?, rows: 0 })
    }

    /// The file started with a UTF-8 byte order mark.
    pub fn bom(&self) -> bool {
        self.scanner.input.bom()
    }

    /// The next line's object; `None` after the last.
    pub fn next_record(&mut self) -> Result<Option<JsonRecord>, ReadError> {
        let row = self.rows.saturating_add(1);
        let s = &mut self.scanner;
        if s.skip_space(Some(row))?.is_none() {
            return Ok(None);
        }
        let line = s.input.line();
        let fields = s.object(row, 1)?;
        match s.skip(Some(row), b" \t")? {
            None | Some(b'\n' | b'\r') => {}
            Some(_) => return Err(s.input.error(Some(row), ReadErrorKind::Syntax("the end of the line after the object"))),
        }
        self.rows = row;
        Ok(Some(JsonRecord { row, line, fields }))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::cell::TypeClass;
    use crate::formats::read::RawValue;

    fn column(name: &str, class: TypeClass) -> Column {
        Column { name: name.into(), class, ..Column::default() }
    }

    fn lines(columns: &[Column], rows: &[Vec<Option<&str>>]) -> String {
        let w = JsonLinesWriter::new(columns);
        let mut out = String::new();
        for row in rows {
            let cells: Vec<Cell> = row.iter().map(|v| v.map(str::to_owned)).collect();
            let Ok(()) = w.row(&mut out, &cells);
        }
        out
    }

    #[test]
    fn jsonl_one_object_per_line() {
        let columns = [column("id", TypeClass::Number), column("doc", TypeClass::Json), column("note", TypeClass::Text)];
        let text = lines(&columns, &[vec![Some("1"), Some("{\"a\": 1}"), Some("two\nlines")], vec![Some("2"), None, Some("")]]);
        assert_eq!(text, "{\"id\": 1, \"doc\": {\"a\": 1}, \"note\": \"two\\nlines\"}\n{\"id\": 2, \"doc\": null, \"note\": \"\"}\n");
        for line in text.lines() {
            assert!(serde_json::from_str::<serde_json::Value>(line).unwrap().is_object(), "{line}");
        }
        assert_eq!(lines(&columns, &[]), "", "no rows, no lines");
    }

    /// A JSON value that holds line breaks between its tokens (Postgres `json` keeps its input
    /// text) stays on its record's line: a database value cannot split a record or forge one.
    #[test]
    fn a_json_value_with_line_breaks_stays_on_its_line() {
        let columns = [column("id", TypeClass::Number), column("doc", TypeClass::Json)];
        let doc = "{\r\n  \"a\": 1,\n  \"b\": \"x\\ny\"\n}\n{\"forged\": true}";
        let text = lines(&columns, &[vec![Some("1"), Some("{\n  \"a\": 1,\r\n  \"b\": \"x\\ny\"\r}")], vec![Some("2"), Some(doc)]]);
        assert_eq!(text.lines().count(), 2, "{text}");
        let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["doc"], serde_json::json!({"a": 1, "b": "x\ny"}));
        // Not one JSON value: written as a string, its line breaks escaped.
        let second: serde_json::Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(second["doc"], serde_json::json!(doc));
    }

    fn read_lines(text: &str) -> Result<Vec<JsonRecord>, ReadError> {
        let mut r = JsonLinesReader::new(text.as_bytes(), ReadLimits::FILE)?;
        let mut records = Vec::new();
        while let Some(rec) = r.next_record()? {
            records.push(rec);
        }
        Ok(records)
    }

    #[test]
    fn jsonl_reader_line_numbers() {
        let text = "{\"id\": 1, \"n\": 1.50}\r\n\n  \n{\"id\": 2, \"note\": \"two\\nlines\"}\n{\"id\": 3}";
        let records = read_lines(text).unwrap();
        let at: Vec<(u64, u64)> = records.iter().map(|r| (r.row, r.line)).collect();
        assert_eq!(at, [(1, 1), (2, 4), (3, 5)]);
        assert_eq!(records[0].fields[1], ("n".to_owned(), RawValue::Number("1.50".into())));
        assert_eq!(records[1].fields[1].1, RawValue::Text("two\nlines".into()));
        assert!(read_lines("").unwrap().is_empty());
        assert!(read_lines("\n\n").unwrap().is_empty());
        // A bad line is named by its row and line.
        let e = read_lines("{\"id\": 1}\n\n{\"id\": 2} {\"id\": 3}\n").unwrap_err();
        assert_eq!((e.row, e.line, e.kind), (Some(2), 3, ReadErrorKind::Syntax("the end of the line after the object")));
        let e = read_lines("{\"id\": 1}\n[1]\n").unwrap_err();
        assert_eq!((e.row, e.line, e.kind), (Some(2), 2, ReadErrorKind::NotAnObject));
        let e = read_lines("{\"id\": 1}\n{\"id\": \"caf\u{e9}\", \"x\": 1,}\n").unwrap_err();
        assert_eq!((e.row, e.line), (Some(2), 2));
        // Nesting starts at the object: 1.
        let limits = ReadLimits { depth: 2, ..ReadLimits::FILE };
        assert!(JsonLinesReader::new(&b"{\"a\": [1]}"[..], limits).unwrap().next_record().is_ok());
        let e = JsonLinesReader::new(&b"{\"a\": [[1]]}"[..], limits).unwrap().next_record().unwrap_err();
        assert_eq!(e.kind, ReadErrorKind::TooDeep { max: 2 });
    }

    proptest! {
        /// Any bytes: an answer, never a panic.
        #[test]
        fn jsonl_reader_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..300)) {
            let limits = ReadLimits { value: 16, record: 40, columns: 4, depth: 4 };
            if let Ok(mut r) = JsonLinesReader::new(&bytes[..], limits) {
                while let Ok(Some(rec)) = r.next_record() {
                    prop_assert!(rec.fields.len() <= 4);
                }
            }
        }

        /// What the writer writes, the reader reads back.
        #[test]
        fn jsonl_written_reads_back(rows in prop::collection::vec(prop::collection::vec(prop::option::of(".{0,20}"), 2), 0..6)) {
            let columns = [column("a", TypeClass::Text), column("b", TypeClass::Text)];
            let w = JsonLinesWriter::new(&columns);
            let mut out = String::new();
            for row in &rows {
                let Ok(()) = w.row(&mut out, row);
            }
            let values: Vec<Vec<Option<String>>> =
                read_lines(&out).unwrap().iter().map(|r| r.fields.iter().map(|(_, v)| v.text().map(str::to_owned)).collect()).collect();
            prop_assert_eq!(values, rows);
        }
    }

    proptest! {
        #[test]
        fn jsonl_writer_never_panics(rows in proptest::collection::vec(proptest::collection::vec(proptest::option::of(".{0,40}"), 0..4), 0..6)) {
            let columns = [column("a", TypeClass::Json), column("b", TypeClass::Number), column("c", TypeClass::Text)];
            let w = JsonLinesWriter::new(&columns);
            let mut out = String::new();
            for row in &rows {
                let Ok(()) = w.row(&mut out, row);
            }
            prop_assert_eq!(out.lines().count(), rows.len());
            for line in out.lines() {
                prop_assert!(crate::json::is_valid(line), "{}", line);
            }
        }
    }
}
