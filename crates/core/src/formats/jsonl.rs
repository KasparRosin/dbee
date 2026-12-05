//! JSON Lines (flows §2.2): one JSON object per row, each on its own line ending in `\n`, by the
//! value rules of [`super::json`]. No rows, no lines. UTF-8, no byte order mark.

use super::Sink;
use super::json::ObjectWriter;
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::cell::TypeClass;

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
