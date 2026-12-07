//! Whether a dump file is complete, from its last bytes: each tool ends a finished dump with its
//! own last line, and a file cut short (a full disk, a killed tool, a partial copy) lacks it. Read
//! before any statement runs.

/// The tool that made a dump file, by its last line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Maker {
    /// `pg_dump` plain SQL, and `pg_restore -f -`: `-- PostgreSQL database dump complete`, then
    /// comment lines and, from 17.6 on, `\unrestrict <key>`.
    PgDump,
    /// `mysqldump` and `mariadb-dump`: `-- Dump completed` (with the date unless
    /// `--skip-dump-date`).
    MysqlDump,
    /// dbee's own SQLite dump: `-- dbee SQLite dump complete`.
    DbeeSqlite,
    /// The sqlite3 shell's `.dump`: `COMMIT;`.
    Sqlite3Shell,
    /// dbee's own SQL file of rows (`-- dbee rows export (<engine>)` first):
    /// `-- dbee rows export complete`.
    DbeeRows,
}

/// How many of a file's last bytes [`complete`] needs.
pub const TAIL: usize = 4096;

/// Whether `tail`, a file's last bytes (at most [`TAIL`] are read), ends as a complete dump of
/// `maker` does: its last line that is not blank, a comment marker (`--`) or a psql
/// `\unrestrict` line is the tool's own.
pub fn complete(maker: Maker, tail: &[u8]) -> bool {
    let from = tail.len().saturating_sub(TAIL);
    let tail = tail.get(from..).unwrap_or(&[]);
    let text = String::from_utf8_lossy(tail);
    let mut lines = text.lines().map(|l| l.trim_end_matches('\r').trim_end()).rev().filter(|l| !l.is_empty());
    match maker {
        Maker::PgDump => lines.find(|l| *l != "--" && !l.starts_with("\\unrestrict ")).is_some_and(|l| l == "-- PostgreSQL database dump complete"),
        Maker::MysqlDump => lines.next().is_some_and(|l| l == "-- Dump completed" || l.starts_with("-- Dump completed on ")),
        Maker::DbeeSqlite => lines.next() == Some("-- dbee SQLite dump complete"),
        Maker::Sqlite3Shell => lines.next() == Some("COMMIT;"),
        Maker::DbeeRows => lines.next() == crate::export::FILE_END.strip_suffix('\n'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_file_is_incomplete_for_every_maker() {
        // Each file, and where its trailer line starts.
        let whole: [(Maker, &[u8], &str); 5] = [
            (
                Maker::DbeeRows,
                b"-- dbee rows export (PostgreSQL)\nINSERT INTO \"t\" (\"a\") VALUES\n  (1);\n-- dbee rows export complete\n",
                "-- dbee rows export complete",
            ),
            (Maker::PgDump, b"COPY t FROM stdin;\n1\n\\.\n\n\n--\n-- PostgreSQL database dump complete\n--\n\n\\unrestrict abc\n\n", "-- PostgreSQL"),
            (Maker::MysqlDump, b"UNLOCK TABLES;\n/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;\n\n-- Dump completed on 2026-12-05 20:00:00\n", "-- Dump"),
            (Maker::DbeeSqlite, b"INSERT INTO t VALUES(1);\nCOMMIT;\n-- dbee SQLite dump complete\n", "-- dbee"),
            (Maker::Sqlite3Shell, b"INSERT INTO t VALUES(1);\r\nCOMMIT;\r\n", "COMMIT"),
        ];
        for (maker, file, trailer) in whole {
            assert!(complete(maker, file), "{maker:?}");
            let text = String::from_utf8_lossy(file);
            let at = text.rfind(trailer).unwrap();
            for end in 0..at + trailer.len() {
                assert!(!complete(maker, &file[..end]), "{maker:?} cut at {end}");
            }
        }
    }

    #[test]
    fn another_makers_trailer_is_not_complete() {
        assert!(!complete(Maker::PgDump, b"-- Dump completed on 2026-12-05\n"));
        assert!(!complete(Maker::MysqlDump, b"--\n-- PostgreSQL database dump complete\n--\n"));
        assert!(!complete(Maker::Sqlite3Shell, b"-- dbee SQLite dump complete\n"));
        assert!(!complete(Maker::DbeeSqlite, b"COMMIT;\n"));
        // The trailer followed by more SQL is a file that went on.
        assert!(!complete(Maker::PgDump, b"-- PostgreSQL database dump complete\nDROP TABLE t;\n"));
    }
}
