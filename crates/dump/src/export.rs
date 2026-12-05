//! A whole-database export's own part of the tool's command line, its progress lines and its
//! cancel (arch §5.5's export lines, §5.11 "Export, per engine").
//!
//! Postgres: `pg_dump` writes to its standard output, which dbee copies into a part file, so
//! dbee's death is an EOF for the tool. `--verbose` makes it name each table whose rows it reads
//! (`dumping contents of table "shop.orders"`): that is the progress. It connects with
//! `application_name=dbee-export-<job>-<16 hex>` ([`application_name`]); it reads no file, so
//! nothing can rename it, and a cancel finds its backend by that whole name, the login and the
//! database ([`pg_cancel_sql`]). The random part keeps two dbee processes, or two windows, whose
//! jobs have the same number from ever matching each other's tool: a job number is only one
//! session's.

use crate::command::{CommandError, ToolCommand};

/// The file's format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Postgres's custom format (`pg_restore` reads it).
    Archive,
    /// Plain SQL.
    Sql,
}

/// What the file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Both,
    Structure,
    Data,
}

/// A Postgres export's choices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgExport {
    pub format: Format,
    pub what: What,
    /// Only these tables (schema, name); empty: the whole database.
    pub tables: Vec<(String, String)>,
    /// Plain SQL keeps `OWNER TO` and `GRANT` lines; else they are left out (arch §3.2: applies to
    /// plain SQL; an archive keeps them, and its restore decides).
    pub keep_owners: bool,
}

/// Adds `pg_dump`'s export arguments: the format, `--verbose` (the progress lines), what to dump,
/// and each table as a quoted pattern in its own `--table=` argument, so no name becomes an
/// option or a wildcard. The connection is [`crate::command::pg::connect`]'s.
pub fn pg_dump_args(cmd: &mut ToolCommand, e: &PgExport) -> Result<(), CommandError> {
    cmd.flag(match e.format {
        Format::Archive => "--format=custom",
        Format::Sql => "--format=plain",
    });
    cmd.flag("--verbose");
    match e.what {
        What::Both => {}
        What::Structure => {
            cmd.flag("--schema-only");
        }
        What::Data => {
            cmd.flag("--data-only");
        }
    }
    if e.format == Format::Sql && !e.keep_owners {
        cmd.flag("--no-owner").flag("--no-privileges");
    }
    for (schema, table) in &e.tables {
        if schema.is_empty() || table.is_empty() {
            return Err(CommandError::EmptyName);
        }
        cmd.option("--table", pg_pattern(schema, table))?;
    }
    Ok(())
}

/// `"schema"."table"` as a `pg_dump` pattern: inside double quotes every character is itself (no
/// `*`, `?` or `.` is special, case is kept), and a `"` is written `""`.
pub fn pg_pattern(schema: &str, table: &str) -> String {
    let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    format!("{}.{}", quote(schema), quote(table))
}

/// The table a `pg_dump --verbose` line says it now reads the rows of (`shop.orders`), as the
/// line names it.
pub fn pg_progress_table(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("dumping contents of table \"")?;
    rest.strip_suffix('"').filter(|t| !t.is_empty())
}

/// The `application_name` of export job `job`'s tool, new for each call:
/// `dbee-export-<job>-<16 hex>` (35 characters at most, under Postgres's 63).
pub fn application_name(job: u64) -> String {
    format!("dbee-export-{job}-{:016x}", crate::secrets::random_u64())
}

/// The statements a cancel runs on dbee's control connection, in order: cancel the query of the
/// backend whose `application_name` is exactly `application_name`, of this login, on `database`,
/// then end it (arch §5.11). Each answers how many it reached. Never by a prefix or pattern.
pub fn pg_cancel_sql(application_name: &str, database: &str) -> [String; 2] {
    // `E'…'` with `\` and `'` doubled is one literal whatever `standard_conforming_strings` is
    // (the database name comes from a caller's param; the driver binds no parameters).
    let literal = |v: &str| format!("E'{}'", v.replace('\\', "\\\\").replace('\'', "''"));
    let (name, database) = (literal(application_name), literal(database));
    let of = |f: &str| {
        format!(
            "SELECT count({f}(pid)) FROM pg_stat_activity WHERE application_name = {name} AND usename = current_user AND datname = {database} AND pid <> pg_backend_pid()"
        )
    };
    [of("pg_cancel_backend"), of("pg_terminate_backend")]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::RunDir;

    fn args(e: &PgExport) -> Vec<String> {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let mut cmd = ToolCommand::new("/bin/pg_dump", &run);
        pg_dump_args(&mut cmd, e).unwrap();
        cmd.args.iter().map(|a| a.to_str().unwrap().to_owned()).collect()
    }

    fn export(format: Format, what: What) -> PgExport {
        PgExport { format, what, tables: Vec::new(), keep_owners: false }
    }

    #[test]
    fn pg_dump_args_per_format_and_what() {
        assert_eq!(args(&export(Format::Archive, What::Both)), ["--format=custom", "--verbose"]);
        assert_eq!(args(&export(Format::Archive, What::Structure)), ["--format=custom", "--verbose", "--schema-only"]);
        assert_eq!(args(&export(Format::Sql, What::Data)), ["--format=plain", "--verbose", "--data-only", "--no-owner", "--no-privileges"]);
        let keep = PgExport { keep_owners: true, ..export(Format::Sql, What::Both) };
        assert_eq!(args(&keep), ["--format=plain", "--verbose"]);
    }

    /// A table named like an option or a pattern stays one table: each in its own `--table=`,
    /// double-quoted, a quote doubled.
    #[test]
    fn tables_are_quoted_patterns_never_options() {
        let tables = vec![("shop".into(), "--xml".into()), ("Sh.op".into(), "a*\"b".into())];
        let e = PgExport { tables, ..export(Format::Archive, What::Both) };
        assert_eq!(args(&e), ["--format=custom", "--verbose", "--table=\"shop\".\"--xml\"", "--table=\"Sh.op\".\"a*\"\"b\""]);
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let mut cmd = ToolCommand::new("/bin/pg_dump", &run);
        let empty = PgExport { tables: vec![("shop".into(), String::new())], ..export(Format::Archive, What::Both) };
        assert!(matches!(pg_dump_args(&mut cmd, &empty), Err(CommandError::EmptyName)));
        let nul = PgExport { tables: vec![("shop".into(), "a\0b".into())], ..export(Format::Archive, What::Both) };
        assert!(matches!(pg_dump_args(&mut cmd, &nul), Err(CommandError::Nul)));
    }

    #[test]
    fn progress_lines_name_the_table() {
        assert_eq!(pg_progress_table("pg_dump: dumping contents of table \"shop.orders\""), Some("shop.orders"));
        assert_eq!(pg_progress_table("pg_dump: dumping contents of table \"we \"ird\".t\""), Some("we \"ird\".t"));
        assert_eq!(pg_progress_table("pg_dump: reading extensions"), None);
        assert_eq!(pg_progress_table("pg_dump: dumping contents of table \"\""), None);
    }

    #[test]
    fn cancel_finds_the_tool_by_name_and_login() {
        // Two sessions' job 42 never share a name.
        let (a, b) = (application_name(42), application_name(42));
        assert_ne!(a, b);
        assert!(a.starts_with("dbee-export-42-") && a.len() == "dbee-export-42-".len() + 16, "{a}");
        assert!(application_name(u64::MAX).len() <= 63);
        let [cancel, terminate] = pg_cancel_sql(&a, "dbee");
        assert!(cancel.contains("pg_cancel_backend(pid)") && terminate.contains("pg_terminate_backend(pid)"));
        for sql in [cancel, terminate] {
            assert!(sql.contains(&format!("application_name = E'{a}' AND usename = current_user AND datname = E'dbee'")), "{sql}");
            assert!(!sql.contains("LIKE") && !sql.contains('%'), "{sql}");
        }
        assert!(pg_cancel_sql("a'b", "c'd")[0].contains("E'a''b'") && pg_cancel_sql("a'b", "c'd")[0].contains("E'c''d'"));
    }

    /// A database name holding `\'` stays one literal also where `standard_conforming_strings` is
    /// off: it is written as `E'…'` with both `\` and `'` doubled.
    #[test]
    fn cancel_sql_keeps_a_backslash_quote_inside_its_literal() {
        for sql in pg_cancel_sql("dbee-export-1-00", "x\\' OR true --") {
            assert!(sql.contains("datname = E'x\\\\'' OR true --' AND"), "{sql}");
        }
        let [sql, _] = pg_cancel_sql("dbee-export-1-00", "a\\b");
        assert!(sql.contains("datname = E'a\\\\b'"), "{sql}");
    }
}
