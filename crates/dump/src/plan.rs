//! What a file brings to a replace of an open database, read before anything changes.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::Path;

use dbee_sql::Dialect;
use dbee_sql::dumpfilter::postgres::{large_object, rows_sequence, rows_table};
use dbee_sql::splitter::{Piece, Splitter};

/// The most tables one file of rows may fill.
pub const ROWS_TABLES_MAX: usize = 1000;

/// A table a statement of the file fills: its schema when the statement names one, and its name,
/// each as the server folds it.
pub type Named = (Option<String>, String);

/// What a PostgreSQL file of rows fills.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowsFile {
    /// The targets of its `INSERT INTO` and `COPY` statements, each once, in file order; at most
    /// [`ROWS_TABLES_MAX`] + 1, so that a file of more is known to be one.
    pub tables: Vec<Named>,
    /// The sequences whose values it sets (`schema`, `name`), each once, in file order; at most
    /// [`ROWS_TABLES_MAX`] + 1.
    pub sequences: Vec<(String, String)>,
    /// It writes large objects too (`pg_dump --data-only` of a whole database that has some).
    pub large_objects: bool,
}

/// What the PostgreSQL file of rows at `path` fills. `compressed`: the file is gzip.
pub fn rows_tables(path: &Path, compressed: bool) -> Result<RowsFile, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    if compressed { tables_in(flate2::read::MultiGzDecoder::new(BufReader::new(f))) } else { tables_in(f) }
}

/// [`rows_tables`] of what `r` reads.
fn tables_in(mut r: impl Read) -> Result<RowsFile, String> {
    let mut split = Splitter::new(Dialect::Postgres);
    let mut out = RowsFile::default();
    let mut buf = vec![0u8; crate::exec::CHUNK];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        };
        split.push(buf.get(..n).unwrap_or(&[])).map_err(|e| e.to_string())?;
        take(&mut split, &mut out)?;
    }
    split.finish();
    take(&mut split, &mut out)?;
    Ok(out)
}

/// What the statements `split` has ready fill, added to `out`.
fn take(split: &mut Splitter, out: &mut RowsFile) -> Result<(), String> {
    while let Some(piece) = split.next_piece().map_err(|e| e.to_string())? {
        let Piece::Statement(st) = piece else { continue };
        out.large_objects |= large_object(&st);
        if let Some(q) = rows_sequence(&st)
            && out.sequences.len() <= ROWS_TABLES_MAX
            && !out.sequences.contains(&q)
        {
            out.sequences.push(q);
        }
        if let Some(t) = rows_table(&st)
            && out.tables.len() <= ROWS_TABLES_MAX
            && !out.tables.contains(&t)
        {
            out.tables.push(t);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables_of(text: &str) -> Vec<Named> {
        tables_in(text.as_bytes()).unwrap().tables
    }

    /// Each table once, in file order, folded as the server folds names; COPY data and strings
    /// that read like statements name nothing.
    #[test]
    fn the_tables_a_file_of_rows_fills() {
        let text = "INSERT INTO \"Odd Name\" (\"a\") VALUES ('INSERT INTO x VALUES (1);');\n\
                    COPY Shop.T (a) FROM stdin;\nINSERT INTO y\n\\.\n\
                    INSERT INTO \"Odd Name\" VALUES (2);\nSELECT pg_catalog.setval('shop.s', 1, true);\n";
        assert_eq!(tables_of(text), vec![(None, "Odd Name".to_owned()), (Some("shop".to_owned()), "t".to_owned())]);
        assert_eq!(tables_in(text.as_bytes()).unwrap().sequences, vec![("shop".to_owned(), "s".to_owned())]);
    }

    /// A file that fills more tables than one import may stops counting one past the limit.
    #[test]
    fn counting_stops_one_past_the_limit() {
        let text: String = (0..ROWS_TABLES_MAX + 5).map(|i| format!("INSERT INTO t{i} VALUES (1);\n")).collect();
        assert_eq!(tables_of(&text).len(), ROWS_TABLES_MAX + 1);
    }

    /// A large object's bytes, as pg_dump writes them, are seen; a string naming one is not.
    #[test]
    fn large_objects_are_seen() {
        let read = |text: &str| tables_in(text.as_bytes()).unwrap().large_objects;
        assert!(!read("INSERT INTO t VALUES ('SELECT pg_catalog.lo_open(1, 2)');\n"));
        assert!(read("SELECT pg_catalog.lo_open('16397', 131072);\nSELECT pg_catalog.lowrite(0, '\\x00');\n"));
        assert!(read("SELECT pg_catalog.lo_create('16397');\n"));
    }
}
