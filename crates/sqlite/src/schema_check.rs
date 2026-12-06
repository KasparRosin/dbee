//! Whether an entry of `sqlite_schema` is one statement that makes one object, as SQLite itself
//! reads it: each entry is built, in order, into a scratch database in memory.

use std::collections::HashSet;

use dbee_driver::{DbError, SchemaEntry};
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::{Batch, Connection};

/// One answer per entry ([`dbee_driver::Connection::schema_entries_alone`]).
pub(crate) fn alone(entries: &[SchemaEntry]) -> Result<Vec<bool>, DbError> {
    let db = Connection::open_in_memory().map_err(|e| DbError::Other(e.to_string()))?;
    Ok(entries.iter().map(|e| one(&db, e)).collect())
}

/// The objects `sqlite_schema` lists.
fn objects(db: &Connection) -> Option<HashSet<(String, String)>> {
    let mut read = db.prepare("SELECT type, name FROM sqlite_schema").ok()?;
    let rows = read.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok()?;
    rows.collect::<Result<HashSet<_>, _>>().ok()
}

fn one(db: &Connection, e: &SchemaEntry) -> bool {
    // SQLite's parser stops at a NUL, where a reader of the file (the `sqlite3` shell drops the
    // rest of the line) need not: what was judged would not be all that is written.
    if e.sql.contains('\0') {
        return false;
    }
    let Some(before) = objects(db) else { return false };
    let mut batch = Batch::new(db, &e.sql);
    let Ok(Some(mut first)) = batch.next() else { return false };
    let built = first.raw_execute().is_ok();
    drop(first);
    // Anything after the first statement, even a statement SQLite cannot prepare, is more.
    if !matches!(batch.next(), Ok(None)) {
        return false;
    }
    if !built {
        return true;
    }
    let Some(after) = objects(db) else { return false };
    let made: Vec<&(String, String)> = after.difference(&before).collect();
    let shadow = format!("{}_", e.name);
    made.contains(&&(e.kind.clone(), e.name.clone()))
        && made.iter().all(|(kind, name)| {
            (kind == &e.kind && name == &e.name)
                || name.starts_with("sqlite_autoindex_")
                || name == "sqlite_sequence"
                || (kind == "table" && e.kind == "table" && name.starts_with(&shadow))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: &str, name: &str, sql: &str) -> SchemaEntry {
        SchemaEntry { kind: kind.into(), name: name.into(), sql: sql.into() }
    }

    #[test]
    fn sqlite_decides_what_one_entry_is() {
        let entries = [
            entry("table", "t", "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b UNIQUE)"),
            entry("trigger", "tr", "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1 AS begin; END"),
            entry(
                "trigger",
                "evil",
                "CREATE TRIGGER evil AFTER INSERT ON t BEGIN SELECT 1 AS begin; END;\nSELECT edit('', 'touch x');\nSELECT 1 AS end",
            ),
            entry("view", "v", "CREATE VIEW v AS SELECT 4\n/\n2 AS x"),
            entry("view", "w", "CREATE VIEW w AS SELECT 1; SELECT 2"),
            entry("table", "n", "CREATE TABLE named_otherwise(a)"),
            entry("table", "f", "CREATE VIRTUAL TABLE f USING fts5(a)"),
            // SQLite's parser stops at a NUL; a file's reader may not.
            entry("table", "z", "CREATE TABLE z(a)\0 /*\n;SELECT edit('', 'touch x');\n-- */"),
        ];
        let got = alone(&entries).unwrap();
        assert_eq!(got, vec![true, true, false, true, false, false, true, false]);
    }
}
