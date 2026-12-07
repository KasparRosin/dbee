//! What a SQLite dump brings to a replace of an open SQLite database, read before anything
//! changes: the objects it makes (by kind and name, and the table an index or a trigger is on)
//! and the tables it fills.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::Path;

use dbee_sql::Dialect;
use dbee_sql::dumpfilter::Verdict;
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
    /// The `PRAGMA user_version` and `application_id` it sets, name and value, in file order.
    pub settings: Vec<(String, String)>,
    /// The file as it was read.
    pub stamp: Stamp,
    /// The first statement the SQLite allowlist refuses, which ends any import of the file.
    pub refused: Option<Refused>,
}

/// A statement of the file the SQLite allowlist refuses: the line it starts on, its first words
/// and why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refused {
    pub line: u64,
    pub statement: String,
    pub why: String,
}

/// The file as it was read: its length, its modification time and a hash of its bytes (FNV-1a,
/// 64 bits), all taken while it is read, so that a file changed since is told apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    pub bytes: u64,
    pub hash: u64,
    /// Nanoseconds since the Unix epoch; 0 when the system does not give it.
    pub modified: u128,
}

/// A reader that hashes and counts what it passes on.
struct Hashing<R> {
    inner: R,
    bytes: u64,
    hash: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        for b in buf.get(..n).unwrap_or(&[]) {
            self.hash ^= u64::from(*b);
            self.hash = self.hash.wrapping_mul(0x0100_0000_01b3);
        }
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }
}

/// The modification time of `m` as [`Stamp::modified`] has it.
fn modified(m: &std::fs::Metadata) -> u128 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
}

/// The words of a file that changed while dbee read it.
pub const CHANGED: &str = "the file changed while dbee read it";

/// Reads the file at `path` through `f` (given the hashing reader), then the rest of it unread
/// by `f`, and its [`Stamp`]; refuses a file whose length or modification time changed during
/// the read.
fn stamped<T>(path: &Path, f: impl FnOnce(&mut Hashing<File>) -> Result<T, String>) -> Result<(T, Stamp), String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let before = file.metadata().map_err(|e| e.to_string())?;
    let mut hashed = Hashing { inner: file, bytes: 0, hash: 0xcbf2_9ce4_8422_2325 };
    let out = f(&mut hashed)?;
    std::io::copy(&mut hashed, &mut std::io::sink()).map_err(|e| e.to_string())?;
    let after = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if after.len() != hashed.bytes || modified(&after) != modified(&before) {
        return Err(CHANGED.into());
    }
    Ok((out, Stamp { bytes: hashed.bytes, hash: hashed.hash, modified: modified(&before) }))
}

/// The [`Stamp`] of the file at `path`, read whole.
pub fn stamp(path: &Path) -> Result<Stamp, String> {
    stamped(path, |_| Ok(())).map(|((), s)| s)
}

/// What the SQLite dump at `path` makes and fills. `compressed`: the file is gzip.
/// A file changed during the read is refused ([`CHANGED`]).
pub fn sqlite_file(path: &Path, compressed: bool) -> Result<SqliteFile, String> {
    let (mut out, stamp) = stamped(path, |f| if compressed { read(flate2::read::MultiGzDecoder::new(BufReader::new(f))) } else { read(f) })?;
    out.stamp = stamp;
    Ok(out)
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
        if out.refused.is_none()
            && let Verdict::Refuse { why } = dbee_sql::dumpfilter::sqlite::statement(&st)
        {
            out.refused = Some(Refused { line: st.line, statement: crate::exec::statement_head(&st.text), why });
        }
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
            Touch::Sets { name, value } => {
                if out.settings.len() >= OBJECTS_MAX {
                    return Err(format!("the file sets more than {OBJECTS_MAX} settings"));
                }
                out.settings.push((name, value));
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

    /// The stamp is the file's length, modification time and a hash of its bytes as on disk
    /// (gzipped bytes for a gzipped file): the same file gives the same stamp, one byte more or
    /// one byte other another.
    #[test]
    fn the_stamp_tells_a_changed_file() {
        let dir = std::env::temp_dir().join(format!("dbee-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("d.sql");
        let text = "CREATE TABLE t(a);\nINSERT INTO t VALUES(1);\n";
        std::fs::write(&path, text).unwrap();
        let read = sqlite_file(&path, false).unwrap();
        assert_eq!(read.stamp.bytes, text.len() as u64);
        assert_ne!(read.stamp.modified, 0);
        assert_eq!(stamp(&path).unwrap(), read.stamp);
        let t = std::fs::metadata(&path).unwrap().modified().unwrap();
        for other in ["CREATE TABLE t(a);\nINSERT INTO t VALUES(2);\n", "CREATE TABLE t(a);\nINSERT INTO t VALUES(1);\n\n"] {
            std::fs::write(&path, other).unwrap();
            // The same modification time: the bytes alone tell it.
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();
            assert_ne!(stamp(&path).unwrap(), read.stamp, "{other:?}");
        }
        let gz = dir.join("d.sql.gz");
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, text.as_bytes()).unwrap();
        let bytes = enc.finish().unwrap();
        std::fs::write(&gz, &bytes).unwrap();
        let read = sqlite_file(&gz, true).unwrap();
        assert_eq!(read.made.len(), 1);
        assert_eq!(read.stamp.bytes, bytes.len() as u64);
        assert_eq!(stamp(&gz).unwrap(), read.stamp);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
