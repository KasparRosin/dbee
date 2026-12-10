//! The SQL INSERT writer: a result's rows as `INSERT`
//! statements for a named table, in the dialect of the engine they came from, each value written
//! by [`Dialect::value`] (the literal the grid's edits use), NULL as `NULL`.
//!
//! A statement holds up to [`ROWS_PER_INSERT`] rows and about [`INSERT_BYTES`] (a larger row is a
//! statement of its own), so each stays under any server's packet limit and a file can be run a
//! statement at a time. A column the engine computes (`GENERATED ALWAYS AS`) is left out, as no
//! engine takes a value for it; a Postgres identity `GENERATED ALWAYS` keeps its values with
//! `OVERRIDING SYSTEM VALUE`. UTF-8, no byte order mark.

use dbee_core::formats::Sink;
use dbee_core::{Cell, ColumnInfo, Generated};

use crate::{Dialect, SqlError};

/// The most rows one `INSERT` holds.
pub const ROWS_PER_INSERT: usize = 100;
/// About the most bytes one `INSERT` holds: its next row starts another statement once it would
/// pass this.
pub const INSERT_BYTES: usize = 1024 * 1024;

/// Why a row was not written.
#[derive(Debug, PartialEq)]
pub enum InsertError<E> {
    /// A value has no literal in the dialect (a NUL where the statement cannot hold one, binary
    /// text that is not hex).
    Value { column: String, error: SqlError },
    /// The sink failed.
    Sink(E),
}

impl<E: std::fmt::Display> std::fmt::Display for InsertError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InsertError::Value { column, error } => write!(f, "a value of column {column} cannot be written as SQL: {error}"),
            InsertError::Sink(e) => e.fmt(f),
        }
    }
}

/// Writes `INSERT` statements: [`InsertWriter::row`] per row, [`InsertWriter::finish`] at the
/// end. With no rows it writes nothing.
///
/// ```text
/// INSERT INTO "orders" ("id", "note") VALUES
///   (1, 'paid'),
///   (2, NULL);
/// ```
#[derive(Clone, Debug)]
pub struct InsertWriter {
    dialect: Dialect,
    /// `INSERT INTO … VALUES`, or the dialect's insert of defaults when every column is computed.
    head: String,
    /// The result's columns, `None` for one left out.
    columns: Vec<Option<ColumnInfo>>,
    every_column_computed: bool,
    /// Each cell is already its value's SQL literal ([`InsertWriter::literal_cells`]).
    literal_cells: bool,
    in_statement: usize,
    statement_bytes: usize,
    tuple: String,
}

/// The first line of every file of `INSERT`s ([`InsertWriter::start`]): a comment naming it as
/// rows dbee wrote and the engine whose literals it holds, which an import reads to know the file.
/// MariaDB's files are MySQL's: the same literals. No version and no table name.
pub fn file_mark(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => "-- dbee rows export (PostgreSQL)\n",
        Dialect::MySql => "-- dbee rows export (MySQL)\n",
        Dialect::Sqlite => "-- dbee rows export (SQLite)\n",
    }
}

/// The last line of every file of `INSERT`s ([`InsertWriter::end`]), after its last statement:
/// a file without it was cut (a partial copy, a full disk), so an import that replaces a table's
/// rows with the file's can refuse it rather than load fewer rows.
pub const FILE_END: &str = "-- dbee rows export complete\n";

/// The line a Postgres file of `INSERT`s says right after its mark ([`InsertWriter::start`]): its
/// text is UTF-8, which a loader whose client encoding is another (SJIS, GBK, BIG5) would read as
/// other characters, a quote among them.
const POSTGRES_ENCODING: &str = "SET client_encoding = 'UTF8';\n";

/// The line of a MySQL file of `INSERT`s read in UTC that sets its loader's zone to the same
/// ([`InsertWriter::start`]).
pub const MYSQL_FILE_HEAD: &str = "SET time_zone = '+00:00';\n";

/// The line that sets a MySQL loader's session to the time zone `zone` (as the server names it:
/// an offset such as `+05:45`, or a zone's name), so that `TIMESTAMP` values read in that zone
/// load back as the same instants.
pub fn mysql_zone_head(zone: &str) -> Result<String, SqlError> {
    Ok(format!("SET time_zone = {};\n", Dialect::MySql.literal(zone)?))
}

/// The lines that set a Postgres loader's session to the `DateStyle` and `IntervalStyle` the
/// values were printed in, so that a date such as `13/01/2000` is read in the order it was written.
pub fn postgres_style_head(date_style: &str, interval_style: &str) -> Result<String, SqlError> {
    let d = Dialect::Postgres;
    Ok(format!("SET DateStyle = {};\nSET IntervalStyle = {};\n", d.literal(date_style)?, d.literal(interval_style)?))
}

impl InsertWriter {
    /// A writer for rows of `columns` (one per cell, in order) into the table named `table`, one
    /// name quoted as the dialect quotes names.
    pub fn new(dialect: Dialect, table: &str, columns: Vec<ColumnInfo>) -> Result<InsertWriter, SqlError> {
        let table_sql = dialect.ident(table)?;
        let columns: Vec<Option<ColumnInfo>> = columns.into_iter().map(|c| (c.generated != Generated::Expression).then_some(c)).collect();
        let names = columns.iter().flatten().map(|c| dialect.ident(&c.name)).collect::<Result<Vec<_>, _>>()?;
        let every_column_computed = names.is_empty();
        let head = if every_column_computed {
            dialect.insert_defaults(&table_sql)
        } else {
            let overriding = if dialect == Dialect::Postgres && columns.iter().flatten().any(|c| c.generated == Generated::Identity) {
                " OVERRIDING SYSTEM VALUE"
            } else {
                ""
            };
            format!("INSERT INTO {table_sql} ({}){overriding} VALUES", names.join(", "))
        };
        Ok(InsertWriter {
            dialect,
            head,
            columns,
            every_column_computed,
            literal_cells: false,
            in_statement: 0,
            statement_bytes: 0,
            tuple: String::new(),
        })
    }

    /// The writer, told that each cell it is given is already its value's SQL literal in its
    /// dialect, written as it is: what the SQLite driver streams for an export in SQL, where each
    /// value keeps a type of its own whatever its column declares. Only a driver's literals may
    /// be given so.
    pub fn literal_cells(mut self, literal: bool) -> InsertWriter {
        self.literal_cells = literal;
        self
    }

    /// What the file says before its first row: [`file_mark`]'s line, which names the file as a
    /// file of rows dbee wrote for this dialect's engine, on Postgres [`POSTGRES_ENCODING`], then
    /// `head`, what a loader needs to read the values as they were printed ([`MYSQL_FILE_HEAD`],
    /// [`mysql_zone_head`], [`postgres_style_head`]; empty for nothing).
    pub fn start<S: Sink>(&self, out: &mut S, head: &str) -> Result<(), S::Error> {
        out.push_str(file_mark(self.dialect))?;
        if self.dialect == Dialect::Postgres {
            out.push_str(POSTGRES_ENCODING)?;
        }
        out.push_str(head)
    }

    /// One row. A value without a literal ends the export with its error: nothing of the row is
    /// written.
    pub fn row<S: Sink>(&mut self, out: &mut S, cells: &[Cell]) -> Result<(), InsertError<S::Error>> {
        if self.every_column_computed {
            out.push_str(&self.head).map_err(InsertError::Sink)?;
            return out.push_str(";\n").map_err(InsertError::Sink);
        }
        self.tuple.clear();
        self.tuple.push('(');
        let mut first = true;
        for (i, column) in self.columns.iter().enumerate() {
            let Some(column) = column else { continue };
            if !std::mem::take(&mut first) {
                self.tuple.push_str(", ");
            }
            match cells.get(i).and_then(Option::as_deref) {
                None => self.tuple.push_str("NULL"),
                Some(text) if self.literal_cells => self.tuple.push_str(text),
                Some(text) => {
                    let value = self.dialect.export_value(column, text).map_err(|error| InsertError::Value { column: column.name.clone(), error })?;
                    self.tuple.push_str(&value);
                }
            }
        }
        self.tuple.push(')');
        if self.in_statement > 0 && (self.in_statement >= ROWS_PER_INSERT || self.statement_bytes.saturating_add(self.tuple.len()) > INSERT_BYTES) {
            self.end_statement(out).map_err(InsertError::Sink)?;
        }
        let lead = if self.in_statement == 0 {
            out.push_str(&self.head).map_err(InsertError::Sink)?;
            self.statement_bytes = self.head.len();
            "\n  "
        } else {
            ",\n  "
        };
        out.push_str(lead).map_err(InsertError::Sink)?;
        out.push_str(&self.tuple).map_err(InsertError::Sink)?;
        self.in_statement += 1;
        self.statement_bytes = self.statement_bytes.saturating_add(lead.len() + self.tuple.len());
        // A large row's text is not kept for the next.
        if self.tuple.capacity() > 64 * 1024 {
            self.tuple = String::new();
        }
        Ok(())
    }

    /// Ends the last statement.
    pub fn finish<S: Sink>(&mut self, out: &mut S) -> Result<(), S::Error> {
        if self.in_statement > 0 { self.end_statement(out) } else { Ok(()) }
    }

    /// The file's end: [`InsertWriter::finish`], then [`FILE_END`], also when no row was written.
    pub fn end<S: Sink>(&mut self, out: &mut S) -> Result<(), S::Error> {
        self.finish(out)?;
        out.push_str(FILE_END)
    }

    fn end_statement<S: Sink>(&mut self, out: &mut S) -> Result<(), S::Error> {
        self.in_statement = 0;
        self.statement_bytes = 0;
        out.push_str(";\n")
    }
}

#[cfg(test)]
mod tests {
    use dbee_core::TypeClass;
    use proptest::prelude::*;

    use super::*;

    fn col(name: &str, class: TypeClass, type_sql: &str) -> ColumnInfo {
        ColumnInfo { name: name.into(), type_sql: type_sql.into(), base_type: type_sql.into(), class, ..ColumnInfo::default() }
    }

    fn sql(d: Dialect, table: &str, columns: Vec<ColumnInfo>, rows: &[Vec<Option<&str>>]) -> String {
        let mut w = InsertWriter::new(d, table, columns).unwrap();
        let mut out = String::new();
        for row in rows {
            let cells: Vec<Cell> = row.iter().map(|v| v.map(str::to_owned)).collect();
            w.row(&mut out, &cells).unwrap();
        }
        let Ok(()) = w.finish(&mut out);
        out
    }

    #[test]
    fn every_file_starts_with_its_mark_then_its_head() {
        let w = |d| InsertWriter::new(d, "t", vec![col("id", TypeClass::Number, "int")]).unwrap();
        let start = |d, head: &str| {
            let mut out = String::new();
            let Ok(()) = w(d).start(&mut out, head);
            out
        };
        // Postgres's says its encoding before anything else, as `pg_dump` does: psql with a client
        // encoding such as SJIS would otherwise read a value's bytes as other characters.
        assert_eq!(start(Dialect::Postgres, ""), "-- dbee rows export (PostgreSQL)\nSET client_encoding = 'UTF8';\n");
        let styled = postgres_style_head("ISO, MDY", "postgres").unwrap();
        assert_eq!(
            start(Dialect::Postgres, &styled),
            "-- dbee rows export (PostgreSQL)\nSET client_encoding = 'UTF8';\nSET DateStyle = 'ISO, MDY';\nSET IntervalStyle = 'postgres';\n"
        );
        assert_eq!(start(Dialect::MySql, MYSQL_FILE_HEAD), "-- dbee rows export (MySQL)\nSET time_zone = '+00:00';\n");
        assert_eq!(start(Dialect::Sqlite, ""), "-- dbee rows export (SQLite)\n");
        // Its last line, after the last statement, and in a file of no rows too.
        let mut w = w(Dialect::MySql);
        let mut out = String::new();
        let Ok(()) = w.end(&mut out);
        assert_eq!(out, "-- dbee rows export complete\n");
        let mut out = String::new();
        w.row(&mut out, &[Some("1".into())]).unwrap();
        let Ok(()) = w.end(&mut out);
        assert_eq!(out, "INSERT INTO `t` (`id`) VALUES\n  (1);\n-- dbee rows export complete\n");
    }

    #[test]
    fn sql_inserts_per_dialect_quote_names_and_values() {
        let row = vec![Some("1"), Some("it's"), None, Some("")];
        // MySQL and MariaDB: backquoted names, binary as 0x…, a backslash as hex.
        let my = vec![
            col("id", TypeClass::Number, "int"),
            col("na`me", TypeClass::Text, "varchar(20)"),
            col("b", TypeClass::Binary, "varbinary(4)"),
            col("t", TypeClass::Text, "text"),
        ];
        assert_eq!(
            sql(Dialect::MySql, "my`t", my.clone(), &[row.clone(), vec![Some("2"), Some("a\\b"), Some("0x00FF"), Some("x")]]),
            "INSERT INTO `my``t` (`id`, `na``me`, `b`, `t`) VALUES\n  (1, 'it''s', NULL, ''),\n  (2, _utf8mb4 X'615C62', 0x00FF, 'x');\n"
        );
        // SQLite: bare numbers, blobs as X'…'.
        let lite = vec![
            col("id", TypeClass::Number, "INTEGER"),
            col("name", TypeClass::Text, "TEXT"),
            col("b", TypeClass::Binary, "BLOB"),
            col("t", TypeClass::Text, "TEXT"),
        ];
        assert_eq!(
            sql(Dialect::Sqlite, "t", lite, &[row.clone(), vec![Some("2"), Some("x"), Some("X'00FF'"), Some("y")]]),
            "INSERT INTO \"t\" (\"id\", \"name\", \"b\", \"t\") VALUES\n  (1, 'it''s', NULL, ''),\n  (2, 'x', X'00FF', 'y');\n"
        );
        // Postgres: each value cast to its column's type; bytea as its own text.
        let pg = vec![
            col("id", TypeClass::Number, "integer"),
            col("na\"me", TypeClass::Text, "text"),
            col("b", TypeClass::Binary, "bytea"),
            col("j", TypeClass::Json, "jsonb"),
        ];
        let text = sql(Dialect::Postgres, "o\"t", pg, &[row, vec![Some("2"), Some("a\\b"), Some("\\x00ff"), Some("{\"a\": 1}")]]);
        assert_eq!(
            text,
            "INSERT INTO \"o\"\"t\" (\"id\", \"na\"\"me\", \"b\", \"j\") VALUES\n  (CAST('1' AS integer), CAST('it''s' AS text), NULL, CAST('' AS jsonb)),\n  \
             (CAST('2' AS integer), CAST($v$a\\b$v$ AS text), CAST($v$\\x00ff$v$ AS bytea), CAST('{\"a\": 1}' AS jsonb));\n"
        );
        // Binary text that is not the engine's own form is an error, not a guess.
        let mut w = InsertWriter::new(Dialect::MySql, "t", my).unwrap();
        let e = w.row(&mut String::new(), &[Some("1".into()), None, Some("zz".into()), None]).unwrap_err();
        assert_eq!(e, InsertError::Value { column: "b".into(), error: SqlError::BadBinary });
        // A name with NUL has no quoting.
        assert!(InsertWriter::new(Dialect::MySql, "a\0b", Vec::new()).is_err());
    }

    #[test]
    fn sql_rows_per_insert() {
        let columns = vec![col("n", TypeClass::Number, "INTEGER")];
        let rows: Vec<Vec<Option<String>>> = (0..250).map(|i| vec![Some(i.to_string())]).collect();
        let rows: Vec<Vec<Option<&str>>> = rows.iter().map(|r| r.iter().map(|v| v.as_deref()).collect()).collect();
        let text = sql(Dialect::Sqlite, "t", columns.clone(), &rows);
        assert_eq!(text.matches("INSERT INTO").count(), 3, "100, 100 and 50 rows");
        assert_eq!(text.matches(";\n").count(), 3);
        assert!(text.contains("\n  (99);\nINSERT INTO \"t\" (\"n\") VALUES\n  (100),"));
        // No rows: nothing.
        assert_eq!(sql(Dialect::Sqlite, "t", columns, &[]), "");
        // Large rows: a statement stays about its bytes, a larger row a statement of its own.
        let text_col = vec![col("t", TypeClass::Text, "TEXT")];
        let big = "x".repeat(400 * 1024);
        let huge = "y".repeat(2 * INSERT_BYTES);
        let text = sql(Dialect::Sqlite, "t", text_col, &[vec![Some(&big)], vec![Some(&big)], vec![Some(&big)], vec![Some(&huge)], vec![Some("z")]]);
        let statements: Vec<&str> = text.split_inclusive(";\n").collect();
        assert_eq!(statements.len(), 4, "two big rows, one big, the huge one alone, then the small one");
        assert!(statements.iter().all(|s| s.len() <= INSERT_BYTES || s.matches("\n  (").count() == 1));
    }

    #[test]
    fn computed_columns_are_left_out_and_identity_kept() {
        let mut computed = col("total", TypeClass::Number, "integer");
        computed.generated = Generated::Expression;
        let mut id = col("id", TypeClass::Number, "integer");
        id.generated = Generated::Identity;
        let text = sql(Dialect::Postgres, "t", vec![id, computed.clone()], &[vec![Some("1"), Some("10")]]);
        assert_eq!(text, "INSERT INTO \"t\" (\"id\") OVERRIDING SYSTEM VALUE VALUES\n  (CAST('1' AS integer));\n");
        let text = sql(Dialect::MySql, "t", vec![computed], &[vec![Some("10")], vec![Some("11")]]);
        assert_eq!(text, "INSERT INTO `t` () VALUES ();\nINSERT INTO `t` () VALUES ();\n");
    }

    #[test]
    fn insert_writer_never_writes_a_type_name_unchecked() {
        for hostile in ["int4));DROP TABLE a;--", "int4) ; DROP TABLE a", "text /* x", "text -- x", "int4(1);", "\"a\"\";DROP", "x'"] {
            let text = sql(Dialect::Postgres, "t", vec![col("c", TypeClass::Text, hostile)], &[vec![Some("a")]]);
            assert_eq!(text, "INSERT INTO \"t\" (\"c\") VALUES\n  ('a');\n", "{hostile}");
        }
        // The shapes the catalog gives stay cast.
        for fine in ["integer", "character varying(20)[]", "\"My Schema\".\"t;\"\"x\"", "numeric(10, 2)", "timestamp(3) with time zone", "int4[3]"] {
            let text = sql(Dialect::Postgres, "t", vec![col("c", TypeClass::Text, fine)], &[vec![Some("a")]]);
            assert_eq!(text, format!("INSERT INTO \"t\" (\"c\") VALUES\n  (CAST('a' AS {fine}));\n"), "{fine}");
        }
    }

    proptest! {
        /// Whatever the server names a table, a column or a type, and whatever the values, the
        /// file is the INSERT statements and nothing else.
        #[test]
        fn any_names_and_values_give_only_the_inserts(
            table in "\\PC{0,12}",
            columns in proptest::collection::vec(("\\PC{0,12}", "[ -~]{0,16}", 0u8..8), 1..4),
            rows in proptest::collection::vec(proptest::collection::vec(proptest::option::of("\\PC{0,12}"), 4), 1..4),
            d in 0u8..3,
        ) {
            let all = [TypeClass::Number, TypeClass::Bool, TypeClass::Text, TypeClass::LongText, TypeClass::Json, TypeClass::DateTime, TypeClass::Binary, TypeClass::Other];
            let dialect = [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite][usize::from(d)];
            let infos: Vec<ColumnInfo> = columns.iter().map(|(n, ty, c)| col(n, all[usize::from(*c)], ty)).collect();
            let Ok(mut w) = InsertWriter::new(dialect, &table, infos) else { return Ok(()) };
            let mut out = String::new();
            let mut written = 0;
            for row in &rows {
                if w.row(&mut out, row).is_ok() {
                    written += 1;
                }
            }
            let Ok(()) = w.finish(&mut out);
            let statements = crate::lexer::statements(dialect, &out);
            prop_assert_eq!(statements.len(), usize::from(written > 0), "{}", out);
            for range in statements {
                prop_assert!(out.get(range).is_some_and(|s| s.starts_with("INSERT INTO ")), "{}", out);
            }
        }

        #[test]
        fn sql_writer_never_panics(
            classes in proptest::collection::vec(0u8..8, 0..5),
            rows in proptest::collection::vec(proptest::collection::vec(proptest::option::of(".{0,30}"), 0..6), 0..8),
            d in 0u8..3,
        ) {
            let all = [TypeClass::Number, TypeClass::Bool, TypeClass::Text, TypeClass::LongText, TypeClass::Json, TypeClass::DateTime, TypeClass::Binary, TypeClass::Other];
            let dialect = [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite][usize::from(d)];
            let columns: Vec<ColumnInfo> = classes.iter().enumerate().map(|(i, c)| col(&format!("c{i}"), all[usize::from(*c)], "text")).collect();
            let mut w = InsertWriter::new(dialect, "t", columns).unwrap();
            let mut out = String::new();
            for row in &rows {
                let _ = w.row(&mut out, row);
            }
            let Ok(()) = w.finish(&mut out);
        }
    }
}
