//! What a file brings to a replace of an open database, read before anything changes.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::Path;

use dbee_sql::Dialect;
use dbee_sql::dumpfilter::postgres::rows_table;
use dbee_sql::splitter::{Piece, Splitter};

/// The most tables one file of rows may fill.
pub const ROWS_TABLES_MAX: usize = 1000;

/// A table a statement of the file fills: its schema when the statement names one, and its name,
/// each as the server folds it.
pub type Named = (Option<String>, String);

/// The tables a PostgreSQL file of rows fills (the targets of its `INSERT INTO` and `COPY`
/// statements), each once, in file order; at most [`ROWS_TABLES_MAX`] + 1, so that a file of
/// more is known to be one. `compressed`: the file is gzip.
pub fn rows_tables(path: &Path, compressed: bool) -> Result<Vec<Named>, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    if compressed { tables_in(flate2::read::MultiGzDecoder::new(BufReader::new(f))) } else { tables_in(f) }
}

/// [`rows_tables`] of what `r` reads.
fn tables_in(mut r: impl Read) -> Result<Vec<Named>, String> {
    let mut split = Splitter::new(Dialect::Postgres);
    let mut out: Vec<Named> = Vec::new();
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

/// The tables of the statements `split` has ready, added to `out`.
fn take(split: &mut Splitter, out: &mut Vec<Named>) -> Result<(), String> {
    while let Some(piece) = split.next_piece().map_err(|e| e.to_string())? {
        if let Piece::Statement(st) = piece
            && let Some(t) = rows_table(&st)
            && out.len() <= ROWS_TABLES_MAX
            && !out.contains(&t)
        {
            out.push(t);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables_of(text: &str) -> Vec<Named> {
        tables_in(text.as_bytes()).unwrap()
    }

    /// Each table once, in file order, folded as the server folds names; COPY data and strings
    /// that read like statements name nothing.
    #[test]
    fn the_tables_a_file_of_rows_fills() {
        let text = "INSERT INTO \"Odd Name\" (\"a\") VALUES ('INSERT INTO x VALUES (1);');\n\
                    COPY Shop.T (a) FROM stdin;\nINSERT INTO y\n\\.\n\
                    INSERT INTO \"Odd Name\" VALUES (2);\nSELECT pg_catalog.setval('shop.s', 1, true);\n";
        assert_eq!(tables_of(text), vec![(None, "Odd Name".to_owned()), (Some("shop".to_owned()), "t".to_owned())]);
    }

    /// A file that fills more tables than one import may stops counting one past the limit.
    #[test]
    fn counting_stops_one_past_the_limit() {
        let text: String = (0..ROWS_TABLES_MAX + 5).map(|i| format!("INSERT INTO t{i} VALUES (1);\n")).collect();
        assert_eq!(tables_of(&text).len(), ROWS_TABLES_MAX + 1);
    }
}
