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

use super::Sink;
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
