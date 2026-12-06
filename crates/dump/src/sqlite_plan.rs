//! What a SQLite dump brings to a replace of an open SQLite database, read before anything
//! changes: the objects it makes (by kind and name, and the table an index or a trigger is on)
//! and the tables it fills.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::Path;

use dbee_sql::Dialect;
use dbee_sql::dumpfilter::sqlite::{Touch, touch};
use dbee_sql::splitter::{Piece, Splitter};

/// The most objects and filled tables one file may name for a replace.
pub const OBJECTS_MAX: usize = 100_000;

/// An object a SQLite dump makes: `kind` one of `table`, `index`, `view`, `trigger`; names as
/// SQLite compares them (ASCII letters lower case).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Made {
    pub kind: &'static str,
    pub name: String,
    /// The table an index or a trigger is on.
    pub on: Option<String>,
}

/// What a SQLite dump makes and fills.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SqliteFile {
    /// Each object once, in file order.
    pub made: Vec<Made>,
    /// The tables its `INSERT INTO` statements fill, each once, in file order.
    pub fills: Vec<String>,
}

/// What the SQLite dump at `path` makes and fills. `compressed`: the file is gzip.
pub fn sqlite_file(path: &Path, compressed: bool) -> Result<SqliteFile, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    if compressed { read(flate2::read::MultiGzDecoder::new(BufReader::new(f))) } else { read(f) }
}

/// [`sqlite_file`] of what `r` reads.
fn read(mut r: impl Read) -> Result<SqliteFile, String> {
    let mut split = Splitter::new(Dialect::Sqlite);
    let mut out = SqliteFile::default();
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

fn take(split: &mut Splitter, out: &mut SqliteFile) -> Result<(), String> {
    while let Some(piece) = split.next_piece().map_err(|e| e.to_string())? {
        let Piece::Statement(st) = piece else { continue };
        match touch(&st) {
            Touch::Creates { kind, name, on } => {
                if out.made.len() >= OBJECTS_MAX {
                    return Err(format!("the file makes more than {OBJECTS_MAX} objects"));
                }
                let made = Made { kind, name, on };
                if !out.made.contains(&made) {
                    out.made.push(made);
                }
            }
            Touch::Fills(table) => {
                if !out.fills.contains(&table) {
                    if out.fills.len() >= OBJECTS_MAX {
                        return Err(format!("the file fills more than {OBJECTS_MAX} tables"));
                    }
                    out.fills.push(table);
                }
            }
            Touch::ClearsCounters | Touch::Nothing => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each object once with its kind and the table it is on, and each filled table once; a
    /// string that reads like a statement makes nothing.
    #[test]
    fn what_a_sqlite_dump_makes_and_fills() {
        let text = "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE TABLE \"P\"(id INTEGER PRIMARY KEY, n TEXT);\n\
                    INSERT INTO P VALUES(1,'CREATE TABLE x(a);');\nINSERT INTO \"p\" VALUES(2,'b');\n\
                    CREATE INDEX pi ON p(n);\nCREATE TRIGGER pt AFTER INSERT ON P BEGIN SELECT 1; END;\n\
                    CREATE VIEW v AS SELECT * FROM p;\nDELETE FROM sqlite_sequence;\nCOMMIT;\n";
        let f = read(text.as_bytes()).unwrap();
        let made = |kind, name: &str, on: Option<&str>| Made { kind, name: name.into(), on: on.map(str::to_owned) };
        assert_eq!(f.made, [made("table", "p", None), made("index", "pi", Some("p")), made("trigger", "pt", Some("p")), made("view", "v", None)]);
        assert_eq!(f.fills, ["p"]);
    }
}
