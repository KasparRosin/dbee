//! What a file brings to a replace of an open database, read before anything changes.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::Path;

use dbee_sql::Dialect;
use dbee_sql::dumpfilter::postgres::{Facts, Made, TablePart, constraints_made, drop_of, large_object, makes, on_table, rows_sequence, rows_table};
use dbee_sql::splitter::{Piece, Splitter, Statement};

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
    let mut out = RowsFile::default();
    each_statement(path, compressed, |st| take(st, &mut out))?;
    Ok(out)
}

/// [`rows_tables`] of what `r` reads.
#[cfg(test)]
fn tables_in(r: impl Read) -> Result<RowsFile, String> {
    let mut out = RowsFile::default();
    statements_in(r, &mut |st| take(st, &mut out))?;
    Ok(out)
}

/// The most objects one whole dump may make for a replace of the open database.
pub const WHOLE_OBJECTS_MAX: usize = 100_000;

/// What a whole PostgreSQL dump makes, for a replace of the open database.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WholeFile {
    /// The objects its `CREATE` statements make in a schema, `(schema, name)` folded as the server
    /// folds names (an index in its table's schema), each once, in file order; at most
    /// [`WHOLE_OBJECTS_MAX`] + 1.
    pub objects: Vec<(String, String)>,
    /// Everything it makes with its class ([`Made`]): `objects`' objects, the schemas it creates
    /// and what it makes in no schema (an extension, a cast …), each once, in file order; at most
    /// [`WHOLE_OBJECTS_MAX`] + 1.
    pub made: Vec<Made>,
    /// It drops what it makes before making it (`--clean`).
    pub has_drops: bool,
    /// What it makes on its tables beside their columns ([`on_table`], [`constraints_made`]):
    /// triggers, rules, policies, constraints, comments, the row-security flags, replica
    /// identities; each once, at most
    /// [`WHOLE_OBJECTS_MAX`].
    pub parts: Vec<TablePart>,
    /// The statements that drop what it makes ([`drop_of`]), each once, in the file order of
    /// the statement that first makes it; at most [`WHOLE_OBJECTS_MAX`] + 1. A file made without
    /// `--clean` replaces with these, run in reverse order, before its own statements.
    pub drops: Vec<String>,
    /// The first object it makes whose exact drop is not written ([`drop_of`]'s `Err`): its
    /// kind's words, such as `operator`.
    pub undroppable: Option<String>,
}

/// What the whole PostgreSQL dump at `path` makes. `compressed`: the file is gzip.
pub fn whole_objects(path: &Path, compressed: bool) -> Result<WholeFile, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    if compressed { whole_objects_in(flate2::read::MultiGzDecoder::new(BufReader::new(file))) } else { whole_objects_in(file) }
}

/// What the whole PostgreSQL dump that `r` reads makes: [`whole_objects`] of a tool's output
/// (`pg_restore -f -`, an archive written as SQL). An error of `r` is the answer's.
pub fn whole_objects_in(r: impl Read) -> Result<WholeFile, String> {
    let mut out = WholeFile::default();
    let mut facts = Facts::default();
    let mut seen = std::collections::HashSet::new();
    let mut kinds = std::collections::HashSet::new();
    let mut parts = std::collections::HashSet::new();
    let mut drops = std::collections::HashSet::new();
    // The first `CREATE VIEW` of each view, which a later `CREATE OR REPLACE VIEW` makes again.
    let mut views: std::collections::HashMap<Made, Vec<u8>> = std::collections::HashMap::new();
    statements_in(r, &mut |st| {
        facts.see(st);
        for p in on_table(st).into_iter().chain(constraints_made(st)) {
            if out.parts.len() < WHOLE_OBJECTS_MAX && parts.insert(p.clone()) {
                out.parts.push(p);
            }
        }
        match drop_of(st) {
            Ok(Some(d)) if out.drops.len() <= WHOLE_OBJECTS_MAX && drops.insert(d.clone()) => out.drops.push(d),
            Ok(_) => {}
            Err(kind) => {
                out.undroppable.get_or_insert(kind);
            }
        }
        let Some(m) = makes(st) else { return };
        let keywords: Vec<&str> = st.keywords.iter().map(String::as_str).collect();
        if keywords.starts_with(&["CREATE", "VIEW"]) && views.len() < WHOLE_OBJECTS_MAX {
            views.entry(m.clone()).or_insert_with(|| st.text.clone());
        } else if keywords.starts_with(&["CREATE", "OR", "REPLACE", "VIEW"])
            && let Some(again) = views.get(&m).and_then(|first| dummy_again(first.as_slice()))
            && out.drops.len() <= WHOLE_OBJECTS_MAX
            && drops.insert(again.clone())
        {
            out.drops.push(again);
        }
        if out.made.len() > WHOLE_OBJECTS_MAX || !kinds.insert(m.clone()) {
            return;
        }
        let o = (m.schema.clone(), m.name.clone());
        if m.in_schema() && seen.insert(o.clone()) {
            out.objects.push(o);
        }
        out.made.push(m);
    })?;
    out.has_drops = facts.has_drops;
    Ok(out)
}

/// The `CREATE VIEW` statement `first` as `CREATE OR REPLACE VIEW`: what `pg_dump --clean` runs
/// for a view it makes twice before it drops what the view's second form reads. `None` when
/// `first` is not UTF-8.
fn dummy_again(first: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(first).ok()?;
    let rest = text.get("CREATE".len()..)?.trim_start();
    Some(format!("CREATE OR REPLACE {};", rest.trim_end().trim_end_matches(';').trim_end()))
}

/// The statements of the PostgreSQL text `sql`, in order.
pub fn statements_of(sql: &str) -> Result<Vec<Statement>, String> {
    let mut out = Vec::new();
    statements_in(sql.as_bytes(), &mut |st| out.push(st.clone()))?;
    Ok(out)
}

/// Calls `f` with each statement of the PostgreSQL file at `path`, in order.
fn each_statement(path: &Path, compressed: bool, mut f: impl FnMut(&Statement)) -> Result<(), String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    if compressed { statements_in(flate2::read::MultiGzDecoder::new(BufReader::new(file)), &mut f) } else { statements_in(file, &mut f) }
}

/// Calls `f` with each statement of what `r` reads, in order.
fn statements_in(mut r: impl Read, f: &mut dyn FnMut(&Statement)) -> Result<(), String> {
    let mut split = Splitter::new(Dialect::Postgres);
    let mut buf = vec![0u8; crate::exec::CHUNK];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        };
        split.push(buf.get(..n).unwrap_or(&[])).map_err(|e| e.to_string())?;
        ready(&mut split, f)?;
    }
    split.finish();
    ready(&mut split, f)
}

/// Calls `f` with each statement `split` has ready.
fn ready(split: &mut Splitter, f: &mut dyn FnMut(&Statement)) -> Result<(), String> {
    while let Some(piece) = split.next_piece().map_err(|e| e.to_string())? {
        if let Piece::Statement(st) = piece {
            f(&st);
        }
    }
    Ok(())
}

/// What statement `st` of a file of rows fills, added to `out`.
fn take(st: &Statement, out: &mut RowsFile) {
    out.large_objects |= large_object(st);
    if let Some(q) = rows_sequence(st)
        && out.sequences.len() <= ROWS_TABLES_MAX
        && !out.sequences.contains(&q)
    {
        out.sequences.push(q);
    }
    if let Some(t) = rows_table(st)
        && out.tables.len() <= ROWS_TABLES_MAX
        && !out.tables.contains(&t)
    {
        out.tables.push(t);
    }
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

    /// The drops of what a whole dump makes are each once, in the order of the statement that
    /// first makes each; a view made twice (as pg_dump writes a view in a loop of views: a dummy,
    /// then `CREATE OR REPLACE VIEW`) is made its dummy again at its second place, as `pg_dump
    /// --clean` does, so that what it reads can be dropped before it; the first object whose drop
    /// is not written is named.
    /// A view made twice whose first `CREATE VIEW` has comments, options or a comment before its
    /// `;`: its dummy again is one statement that makes the same view with the same options.
    #[test]
    fn a_view_made_twice_with_comments_and_options_is_made_its_dummy_again() {
        let text = "CREATE /* a; */ VIEW sc.v WITH (security_barrier = true) AS SELECT 1 AS a -- b;\n;\n\
                    CREATE OR REPLACE VIEW sc.v AS SELECT 2 AS a;\n\
                    CREATE VIEW sc.w AS SELECT 1 AS a -- one\n, 2 AS b WITH LOCAL CHECK OPTION;\n\
                    CREATE OR REPLACE VIEW sc.w AS SELECT 3 AS a, 4 AS b;\n";
        let read = whole_objects_in(text.as_bytes()).unwrap();
        let again: Vec<&String> = read.drops.iter().filter(|d| d.starts_with("CREATE OR REPLACE")).collect();
        assert_eq!(again.len(), 2, "{:?}", read.drops);
        for d in again {
            let st = statements_of(d).unwrap();
            assert_eq!(st.len(), 1, "{d}");
            assert_eq!(st[0].keywords.get(..4), Some(&["CREATE", "OR", "REPLACE", "VIEW"].map(String::from)[..]), "{d}");
            assert!(st[0].text.ends_with(b"1 AS a") || st[0].text.ends_with(b"CHECK OPTION"), "{d}");
        }
        assert!(read.drops.iter().any(|d| d.contains("WITH (security_barrier = true)")), "{:?}", read.drops);
    }

    #[test]
    fn the_drops_of_a_whole_dump_once_each_in_file_order() {
        let text = "CREATE SCHEMA sc;\nCREATE TABLE sc.t (id integer);\nCREATE VIEW sc.v AS SELECT 1 AS a;\n\
                    CREATE OR REPLACE VIEW sc.v AS SELECT id AS a FROM sc.t;\nALTER TABLE ONLY sc.t ADD CONSTRAINT t_pkey PRIMARY KEY (id);\n\
                    CREATE OPERATOR sc.=== (LEFTARG = integer, RIGHTARG = integer, FUNCTION = int4eq);\nCREATE CAST (text AS integer) WITH INOUT;\n";
        let read = whole_objects_in(text.as_bytes()).unwrap();
        assert_eq!(
            read.drops,
            [
                "DROP SCHEMA IF EXISTS \"sc\";",
                "DROP TABLE IF EXISTS \"sc\".\"t\";",
                "DROP VIEW IF EXISTS \"sc\".\"v\";",
                "CREATE OR REPLACE VIEW sc.v AS SELECT 1 AS a;",
                "ALTER TABLE IF EXISTS ONLY \"sc\".\"t\" DROP CONSTRAINT IF EXISTS \"t_pkey\";",
            ]
        );
        assert_eq!(read.undroppable.as_deref(), Some("operator"));
        assert!(!read.has_drops);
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
