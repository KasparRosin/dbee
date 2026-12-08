//! A whole-database export's own part of the tool's command line, its progress lines and its
//! cancel: Postgres's `pg_dump`, and MySQL's and MariaDB's `mysqldump` and `mariadb-dump`.
//!
//! Postgres: `pg_dump` writes to its standard output, which dbee copies into a part file, so
//! dbee's death is an EOF for the tool. `--verbose` makes it name each table whose rows it reads
//! (`dumping contents of table "shop.orders"`): that is the progress. It connects with
//! `application_name=dbee-export-<job>-<16 hex>` ([`application_name`]); it reads no file, so
//! nothing can rename it, and a cancel finds its backend by that whole name, the login and the
//! database ([`pg_cancel_sql`]). The random part keeps two dbee processes, or two windows, whose
//! jobs have the same number from ever matching each other's tool: a job number is only one
//! session's.

use std::path::Path;

use crate::command::{CommandError, ToolCommand};
use crate::tools::{ToolFamily, Version};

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
    /// Plain SQL keeps `OWNER TO` and `GRANT` lines; else they are left out. This applies to plain
    /// SQL only: an archive keeps them, and its restore decides.
    pub keep_owners: bool,
    /// Each table is given with `--table-and-children` (`pg_dump` 16 and newer): its partitions,
    /// at every level, and its inheritance children come with it. Else with `--table`, which
    /// takes the table alone: the caller then lists those itself ([`pg_children_sql`]).
    pub and_children: bool,
}

/// The first `pg_dump` with `--table-and-children`.
pub const PG_TABLE_AND_CHILDREN: u32 = 16;

/// Adds `pg_dump`'s export arguments: the format, `--verbose` (the progress lines), what to dump,
/// and each table as a quoted pattern in its own `--table=` (or `--table-and-children=`)
/// argument, so no name becomes an option or a wildcard. The connection is
/// [`crate::command::pg::connect`]'s.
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
        cmd.option(if e.and_children { "--table-and-children" } else { "--table" }, pg_pattern(schema, table))?;
    }
    Ok(())
}

/// At most this many partitions and inheritance children are listed for a `pg_dump` older than
/// 16; a pick with more is refused (each is one argument of the tool's command line).
pub const PG_CHILDREN_MAX: usize = 10_000;

/// The statement that lists every partition (at every level) and inheritance child of `tables`
/// that is not itself one of them, as rows `(schema, name)` ordered by schema and name: what
/// `pg_dump --table-and-children` would take with them. Names are `E'…'` literals with `\` and
/// `'` doubled, so the statement means the same whatever `standard_conforming_strings` is.
pub fn pg_children_sql(tables: &[(String, String)]) -> String {
    let picked: Vec<String> = tables.iter().map(|(schema, table)| format!("({}, {})", e_literal(schema), e_literal(table))).collect();
    format!(
        "WITH RECURSIVE picked(oid) AS (SELECT c.oid FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE (n.nspname::text, c.relname::text) IN (VALUES {})), \
         tree(oid) AS (SELECT oid FROM picked UNION SELECT i.inhrelid FROM pg_catalog.pg_inherits i JOIN tree t ON i.inhparent = t.oid) \
         SELECT n.nspname, c.relname FROM tree t JOIN pg_catalog.pg_class c ON c.oid = t.oid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE t.oid NOT IN (SELECT oid FROM picked) ORDER BY 1, 2",
        picked.join(", ")
    )
}

/// `"schema"."table"` as a `pg_dump` pattern: inside double quotes every character is itself (no
/// `*`, `?` or `.` is special, case is kept), and a `"` is written `""`.
pub(crate) fn pg_pattern(schema: &str, table: &str) -> String {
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

/// `v` as `E'…'` with `\` and `'` doubled: one literal whatever `standard_conforming_strings` is.
fn e_literal(v: &str) -> String {
    format!("E'{}'", v.replace('\\', "\\\\").replace('\'', "''"))
}

/// The statements a cancel runs on dbee's control connection, in order: cancel the query of the
/// backend whose `application_name` is exactly `application_name`, of this login, on `database`,
/// then end it. Each answers how many it reached. Never by a prefix or pattern.
pub fn pg_cancel_sql(application_name: &str, database: &str) -> [String; 2] {
    // The database name comes from a caller's param; the driver binds no parameters.
    let (name, database) = (e_literal(application_name), e_literal(database));
    let of = |f: &str| {
        format!(
            "SELECT count({f}(pid)) FROM pg_stat_activity WHERE application_name = {name} AND usename = current_user AND datname = {database} AND pid <> pg_backend_pid()"
        )
    };
    [of("pg_cancel_backend"), of("pg_terminate_backend")]
}

// ---- MySQL and MariaDB ------------------------------------------------------------------------

/// A MySQL or MariaDB export's choices. The file is always plain SQL: the MySQL-family tools
/// write no other format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MyExport {
    pub what: What,
    /// Only these tables of the database; empty: the whole database, with its routines and events.
    pub tables: Vec<String>,
    /// What the tool would stop at: not asked for.
    pub leave_out: Vec<MyObjects>,
}

/// The line a complete `mysqldump` or `mariadb-dump` file ends with (`-- Dump completed on …`);
/// a dump cut short has none.
pub const MY_TRAILER: &str = "-- Dump completed";

/// Adds `mysqldump`'s or `mariadb-dump`'s export arguments after
/// [`crate::command::mysql::connect`]'s, then the database and its picked tables after `--`:
/// - `--plugin-dir=<dir>` when given: the tool's own client plugins (`mysql_native_password` is
///   one for MySQL's tools from 8.4 on, loaded only from the folder the tool was built for);
/// - `--verbose` (the progress lines), `--single-transaction` (InnoDB tables read in one
///   snapshot; other engines' tables are not), `--default-character-set=utf8mb4` (a 5.7 tool
///   would read 3-byte `utf8` and lose characters), `--hex-blob`, `--max-allowed-packet=1G` (the
///   most either tool takes: `mysqldump`'s own 24 MiB would fail on a larger cell; the tool reads
///   no option file but dbee's, so nothing else sets it);
/// - MySQL's tools: `--no-tablespaces` (tablespaces need the PROCESS privilege and belong to the
///   server, not the database), `--set-gtid-purged=OFF` (the server's transaction ids are no
///   part of one database), and from 8.0 on `--column-statistics=0` (a newer tool would ask an
///   older server for histograms it does not have);
/// - the whole database: routines, events and triggers, but no kind in `leave_out`; picked
///   tables: their triggers only; structure only: `--no-data`; data only: `--no-create-info
///   --skip-triggers`;
/// - `--result-file=<file>` when given: the tool writes the file itself (on Windows, where its
///   standard output would translate line ends).
///
/// No `--databases`: a single database's dump then holds no `CREATE DATABASE` and no `USE`, so
/// it loads into any database.
#[allow(clippy::too_many_arguments, reason = "each is one decision of the caller's")]
pub fn my_dump_args(
    cmd: &mut ToolCommand,
    family: ToolFamily,
    tool: Version,
    e: &MyExport,
    database: &str,
    plugin_dir: Option<&Path>,
    result_file: Option<&Path>,
) -> Result<(), CommandError> {
    if let Some(dir) = plugin_dir {
        cmd.option("--plugin-dir", dir)?;
    }
    cmd.flag("--verbose").flag("--single-transaction").flag("--default-character-set=utf8mb4").flag("--hex-blob").flag("--max-allowed-packet=1G");
    if family == ToolFamily::Mysql {
        cmd.flag("--no-tablespaces").flag("--set-gtid-purged=OFF");
        if tool.major >= 8 {
            cmd.flag("--column-statistics=0");
        }
    }
    let kept = |o: MyObjects| !e.leave_out.contains(&o);
    if e.what == What::Structure {
        cmd.flag("--no-data");
    }
    if e.what == What::Data {
        cmd.flag("--no-create-info");
    } else if e.tables.is_empty() {
        if kept(MyObjects::Routines) {
            cmd.flag("--routines");
        }
        if kept(MyObjects::Events) {
            cmd.flag("--events");
        }
    }
    cmd.flag(if e.what == What::Data { "--skip-triggers" } else { "--triggers" });
    if let Some(file) = result_file {
        cmd.option("--result-file", file)?;
        cmd.stdout = false;
    }
    let mut names = vec![database];
    names.extend(e.tables.iter().map(String::as_str));
    cmd.names(&names)?;
    Ok(())
}

/// The folder of a MySQL-family tool's client plugins, `<tool's folder>/../lib/plugin`, when it
/// exists; `real` is the tool's path with links resolved.
pub fn plugin_dir(real: &Path) -> Option<std::path::PathBuf> {
    let dir = real.parent()?.parent()?.join("lib").join("plugin");
    dir.is_dir().then_some(dir)
}

/// The kinds of object of a whole MySQL-family database at which the dump tool stops when the
/// account may not read them: events it may not list (`show events` refused), and routines when
/// it may not read the code of one it sees (`SHOW CREATE` answers the code as NULL). Triggers and
/// routines the server hides from the account the tool leaves out with no word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MyObjects {
    Events,
    Routines,
}

/// The table a `mysqldump --verbose` or `mariadb-dump --verbose` line says it now dumps
/// (`-- Retrieving table structure for table customers...`), as the line names it.
pub fn my_progress_table(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("-- Retrieving table structure for table ")?;
    let rest = rest.strip_suffix("...").unwrap_or(rest);
    let rest = rest.strip_prefix('`').and_then(|r| r.strip_suffix('`')).unwrap_or(rest);
    (!rest.is_empty()).then_some(rest)
}

/// Whether the end of a MySQL-family dump (its last bytes) holds the trailer [`MY_TRAILER`].
pub fn my_dump_complete(tail: &[u8]) -> bool {
    tail.windows(MY_TRAILER.len()).any(|w| w == MY_TRAILER.as_bytes())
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
        PgExport { format, what, tables: Vec::new(), keep_owners: false, and_children: false }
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

    /// A 16+ tool takes each picked table with its partitions and inheritance children; an older
    /// one gets each by name.
    #[test]
    fn picked_tables_take_their_children() {
        let tables = vec![("shop".into(), "events".into())];
        let e = PgExport { tables, and_children: true, ..export(Format::Archive, What::Both) };
        assert_eq!(args(&e), ["--format=custom", "--verbose", "--table-and-children=\"shop\".\"events\""]);
        let sql = pg_children_sql(&[("sh'op".into(), "a\\b".into()), ("shop".into(), "events".into())]);
        assert!(sql.contains("IN (VALUES (E'sh''op', E'a\\\\b'), (E'shop', E'events'))"), "{sql}");
        assert!(sql.contains("pg_catalog.pg_inherits"), "{sql}");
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

    fn my_args(family: ToolFamily, major: u32, e: &MyExport, result: Option<&Path>) -> Vec<String> {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let mut cmd = ToolCommand::new("/bin/mysqldump", &run);
        my_dump_args(&mut cmd, family, Version { major, minor: 0, patch: 0 }, e, "shop", Some(Path::new("/x/lib/plugin")), result).unwrap();
        assert_eq!(cmd.stdout, result.is_none());
        cmd.args.iter().map(|a| a.to_str().unwrap().to_owned()).collect()
    }

    /// What the tool would stop at is not asked for: no `--events`, no `--routines`; triggers
    /// are, and masking policies are never named (`mysqldump` 26 goes on without those it may
    /// not read).
    #[test]
    fn left_out_kinds_are_not_asked_for() {
        let e = MyExport { what: What::Both, tables: Vec::new(), leave_out: vec![MyObjects::Events, MyObjects::Routines] };
        for (family, major) in [(ToolFamily::Mysql, 26), (ToolFamily::Mysql, 8), (ToolFamily::Mariadb, 13)] {
            let args = my_args(family, major, &e, None);
            assert!(args.contains(&"--triggers".to_owned()), "{args:?}");
            assert!(!args.iter().any(|a| a == "--events" || a == "--routines" || a.contains("masking")), "{args:?}");
        }
    }

    /// The whole database with its routines and events; no `--databases`, so no `CREATE
    /// DATABASE` or `USE`; MySQL's own flags only for MySQL's tools; names after `--`.
    #[test]
    fn mysql_family_args_per_family_and_what() {
        let whole = MyExport { what: What::Both, tables: Vec::new(), leave_out: Vec::new() };
        let common = [
            "--plugin-dir=/x/lib/plugin",
            "--verbose",
            "--single-transaction",
            "--default-character-set=utf8mb4",
            "--hex-blob",
            "--max-allowed-packet=1G",
        ];
        let mysql: Vec<&str> = common
            .iter()
            .copied()
            .chain(["--no-tablespaces", "--set-gtid-purged=OFF", "--column-statistics=0", "--routines", "--events", "--triggers", "--", "shop"])
            .collect();
        assert_eq!(my_args(ToolFamily::Mysql, 26, &whole, None), mysql);
        let five: Vec<&str> = common
            .iter()
            .copied()
            .chain(["--no-tablespaces", "--set-gtid-purged=OFF", "--routines", "--events", "--triggers", "--", "shop"])
            .collect();
        assert_eq!(my_args(ToolFamily::Mysql, 5, &whole, None), five);
        let maria: Vec<&str> = common.iter().copied().chain(["--routines", "--events", "--triggers", "--", "shop"]).collect();
        assert_eq!(my_args(ToolFamily::Mariadb, 13, &whole, None), maria);
        let picked = MyExport { what: What::Data, tables: vec!["--xml".into(), "a b".into()], leave_out: Vec::new() };
        let args = my_args(ToolFamily::Mariadb, 13, &picked, None);
        assert_eq!(args[args.len() - 6..], ["--no-create-info", "--skip-triggers", "--", "shop", "--xml", "a b"]);
        let structure = MyExport { what: What::Structure, tables: vec!["t".into()], leave_out: Vec::new() };
        assert!(my_args(ToolFamily::Mysql, 8, &structure, None).ends_with(&[
            "--no-data".into(),
            "--triggers".into(),
            "--".into(),
            "shop".into(),
            "t".into()
        ]));
        for a in my_args(ToolFamily::Mysql, 26, &whole, None) {
            assert!(!a.starts_with("--databases") && !a.starts_with("--all-databases") && !a.starts_with("-B"), "{a}");
        }
    }

    /// On Windows the tool writes the part file itself (`--result-file`), and dbee reads no
    /// standard output from it.
    #[test]
    fn result_file_replaces_standard_output() {
        let whole = MyExport { what: What::Both, tables: Vec::new(), leave_out: Vec::new() };
        let args = my_args(ToolFamily::Mysql, 26, &whole, Some(Path::new("C:\\out\\x.sql.part")));
        assert_eq!(args[args.len() - 3..], ["--result-file=C:\\out\\x.sql.part", "--", "shop"]);
    }

    #[test]
    fn mysql_family_progress_and_trailer() {
        assert_eq!(my_progress_table("-- Retrieving table structure for table `customers`..."), Some("customers"));
        assert_eq!(my_progress_table("-- Retrieving table structure for table orders..."), Some("orders"));
        assert_eq!(my_progress_table("-- Sending SELECT query..."), None);
        assert!(my_dump_complete(b"...\n-- Dump completed on 2026-12-05 19:00:00\n"));
        assert!(!my_dump_complete(b"INSERT INTO `t` VALUES (1);\n"));
    }
}
