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
    /// What the account may not read ([`my_rights`]): left out of the file, so the tool neither
    /// stops at it nor writes part of it.
    pub leave_out: Vec<MyObjects>,
}

/// The first `mysqldump` major measured to dump masking policies (`--skip-masking-policies`).
pub const MY_MASKING_POLICIES: u32 = 26;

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
/// - the whole database: routines, events and triggers; picked tables: their triggers only;
///   structure only: `--no-data`; data only: `--no-create-info --skip-triggers`; a kind in
///   `leave_out` is not asked for (`--skip-triggers`, `--skip-masking-policies` for `mysqldump`
///   26 and newer);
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
    if family == ToolFamily::Mysql && tool.major >= MY_MASKING_POLICIES && !kept(MyObjects::MaskingPolicies) {
        cmd.flag("--skip-masking-policies");
    }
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
    cmd.flag(if e.what != What::Data && kept(MyObjects::Triggers) { "--triggers" } else { "--skip-triggers" });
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

// ---- What a MySQL-family account may read ---------------------------------------------------

/// The kinds of object a whole MySQL-family database dump holds besides its tables, which the
/// server shows the tool only with a right of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MyObjects {
    Events,
    Routines,
    Triggers,
    /// MySQL's masking policies, which `mysqldump` from 26 on dumps by default.
    MaskingPolicies,
}

/// What `SHOW GRANTS` says the account may read of a database's events, routines and triggers:
/// for each kind left out, the right it lacks, as the warning names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MyRights {
    pub missing: Vec<(MyObjects, &'static str)>,
    /// With triggers in `missing`: the tables of the database whose triggers the account may read
    /// all the same (it holds `TRIGGER` on those tables alone). The tool dumps their triggers and
    /// no other table's.
    pub triggers_of: Vec<String>,
}

/// At most this many `SHOW GRANTS` lines are read; an account with more has rights dbee does not
/// know, so nothing is left out for it.
pub const MY_GRANT_LINES_MAX: usize = 10_000;

/// Reads `grants` (the lines of `SHOW GRANTS` of the current account) for `database`, a database
/// of a `family` server at `server`:
/// - events: `EVENT` on `*.*` or on the database (`SHOW EVENTS` fails without it, and the tool with it);
/// - triggers: `TRIGGER` on `*.*` or on the database (the server lists only the triggers of tables
///   the account holds it on);
/// - routines: MySQL 8.0.20 and newer `SHOW_ROUTINE` or `SELECT` on `*.*`, or `CREATE ROUTINE`,
///   `ALTER ROUTINE` or `EXECUTE` on `*.*` or on the database; older MySQL and MariaDB `SELECT` on
///   `mysql.proc` (MariaDB also `SHOW CREATE ROUTINE`); without it the server shows the account
///   no routine;
/// - masking policies, when `masking`: `SELECT` on `performance_schema.column_masking_policy`,
///   which `mysqldump` 26 and newer reads on every MySQL server (without it the tool says so and
///   goes on without them).
///
/// The lines hold the rights of the account's active roles: MySQL adds them to the account's own
/// lines, MariaDB lists each role's own. `ALL PRIVILEGES` holds every right. A partial revoke
/// (`REVOKE … ON db.* FROM …`, MySQL's `partial_revokes`) takes a right off the database it names.
/// Of one grantee's database rows the server applies one: the row naming the database without a
/// wildcard when there is one, so a pattern's rights do not add to it. More lines than
/// [`MY_GRANT_LINES_MAX`] cannot be told: nothing is left out, so the tool tries and says itself
/// what it cannot read.
pub fn my_rights(grants: &[String], database: &str, family: crate::tools::ToolFamily, server: crate::tools::Version, masking: bool) -> MyRights {
    if grants.len() > MY_GRANT_LINES_MAX {
        return MyRights::default();
    }
    let lines: Vec<Grant> = grants.iter().filter_map(|g| grant_line(g)).collect();
    let has = |privilege: &str, on: Option<&str>| held(&lines, privilege, on);
    let on_table = |privilege: &str, db: &str, table: &str| {
        lines.iter().any(|g| !g.revoke && g.names(privilege) && matches!(&g.scope, Scope::Table(d, t) if d == db && t == table))
    };
    let mysql8 = family == crate::tools::ToolFamily::Mysql && (server.major, server.minor, server.patch) >= (8, 0, 20);
    let routines = if mysql8 {
        has("SHOW_ROUTINE", None) || has("SELECT", None) || ["CREATE ROUTINE", "ALTER ROUTINE", "EXECUTE"].iter().any(|p| has(p, Some(database)))
    } else {
        has("SELECT", Some("mysql"))
            || on_table("SELECT", "mysql", "proc")
            || (family == crate::tools::ToolFamily::Mariadb && has("SHOW CREATE ROUTINE", Some(database)))
    };
    let mut rights = MyRights::default();
    if !has("EVENT", Some(database)) {
        rights.missing.push((MyObjects::Events, "EVENT"));
    }
    if !routines {
        rights.missing.push((MyObjects::Routines, if mysql8 { "SHOW_ROUTINE" } else { "SELECT on mysql.proc" }));
    }
    if !has("TRIGGER", Some(database)) {
        rights.missing.push((MyObjects::Triggers, "TRIGGER"));
        rights.triggers_of = lines
            .iter()
            .filter(|g| !g.revoke && g.names("TRIGGER"))
            .filter_map(|g| match &g.scope {
                Scope::Table(d, t) if d == database => Some(t.clone()),
                _ => None,
            })
            .collect();
        rights.triggers_of.sort();
        rights.triggers_of.dedup();
    }
    if masking && !has("SELECT", Some("performance_schema")) && !on_table("SELECT", "performance_schema", "column_masking_policy") {
        rights.missing.push((MyObjects::MaskingPolicies, "SELECT on performance_schema.column_masking_policy"));
    }
    rights
}

/// Whether `lines` hold `privilege` on `*.*` or, with `on`, on that database.
fn held(lines: &[Grant], privilege: &str, on: Option<&str>) -> bool {
    let Some(db) = on else {
        return lines.iter().any(|g| !g.revoke && g.scope == Scope::Global && g.names(privilege));
    };
    if lines.iter().any(|g| g.revoke && g.names(privilege) && matches!(&g.scope, Scope::Database(name) if name == db)) {
        return false;
    }
    let row = |g: &Grant| !g.revoke && matches!(&g.scope, Scope::Database(p) if like(p, db));
    let exact_row = |g: &Grant| row(g) && matches!(&g.scope, Scope::Database(p) if exact(p));
    lines.iter().filter(|g| g.names(privilege)).any(|g| match &g.scope {
        Scope::Global => !g.revoke,
        Scope::Database(_) => exact_row(g) || (row(g) && !lines.iter().any(|o| o.grantee == g.grantee && exact_row(o))),
        Scope::Table(..) => false,
    })
}

/// What a grant line is on.
#[derive(Debug, PartialEq, Eq)]
enum Scope {
    Global,
    /// A database name or pattern (`shop`, `shop\_%`).
    Database(String),
    Table(String, String),
}

/// A `GRANT <privileges> ON <object> TO <grantee>` line, or a partial revoke's
/// `REVOKE <privileges> ON <database>.* FROM <grantee>`.
struct Grant {
    revoke: bool,
    /// Upper case.
    privileges: Vec<String>,
    scope: Scope,
    /// The account, or one of its roles (MariaDB lists a role's lines under the role's name).
    grantee: String,
}

impl Grant {
    /// Whether the line names `privilege`, or all privileges.
    fn names(&self, privilege: &str) -> bool {
        self.privileges.iter().any(|p| p == privilege || p == "ALL" || p == "ALL PRIVILEGES")
    }
}

/// A `GRANT` or `REVOKE` line on an object; `None` for a role's grant, a routine's, a proxy's, or
/// a line dbee does not read.
fn grant_line(line: &str) -> Option<Grant> {
    let line = line.trim();
    let (revoke, rest, to) = match line.strip_prefix("GRANT ") {
        Some(rest) => (false, rest, " TO "),
        None => (true, line.strip_prefix("REVOKE ")?, " FROM "),
    };
    let (privs, rest) = rest.split_once(" ON ")?;
    let (object, grantee) = rest.split_once(to)?;
    let (db, table) = object_of(object.trim())?;
    let mut list = Vec::new();
    let (mut depth, mut current) = (0u32, String::new());
    for c in privs.chars() {
        match c {
            '(' => depth = depth.saturating_add(1),
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => list.push(std::mem::take(&mut current)),
            c if depth == 0 => current.push(c),
            _ => {}
        }
    }
    list.push(current);
    let privileges = list.into_iter().map(|p| p.trim().to_ascii_uppercase()).filter(|p| !p.is_empty()).collect();
    let scope = match (db, table) {
        (None, None) => Scope::Global,
        (Some(db), None) => Scope::Database(db),
        (Some(db), Some(table)) => Scope::Table(db, table),
        (None, Some(_)) => return None,
    };
    let grantee = grantee.split_whitespace().next().unwrap_or_default().to_owned();
    Some(Grant { revoke, privileges, scope, grantee })
}

/// Whether a grant's database name holds no wildcard: no `%` or `_` that a `\` does not escape.
fn exact(pattern: &str) -> bool {
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '%' | '_' => return false,
            _ => {}
        }
    }
    true
}

/// `*.*`, `` `db`.* `` or `` `db`.`table` `` as its names (`None` for `*`).
fn object_of(object: &str) -> Option<(Option<String>, Option<String>)> {
    let (db, rest) = name_of(object)?;
    let rest = rest.strip_prefix('.')?;
    let (table, rest) = name_of(rest)?;
    rest.is_empty().then_some((db, table))
}

/// A leading `*`, `` `name` `` (a `` ` `` doubled inside) or bare name, and what follows it.
fn name_of(s: &str) -> Option<(Option<String>, &str)> {
    if let Some(rest) = s.strip_prefix('*') {
        return Some((None, rest));
    }
    if let Some(body) = s.strip_prefix('`') {
        let mut name = String::new();
        let mut chars = body.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == '`' {
                if chars.peek().is_some_and(|(_, n)| *n == '`') {
                    chars.next();
                    name.push('`');
                    continue;
                }
                return Some((Some(name), &body[i + 1..]));
            }
            name.push(c);
        }
        return None;
    }
    let end = s.find('.').unwrap_or(s.len());
    let name = &s[..end];
    (!name.is_empty() && !name.contains(char::is_whitespace)).then(|| (Some(name.to_owned()), &s[end..]))
}

/// Whether a grant's database `pattern` takes `name`: `%` any run, `_` any one character, `\` the
/// next character itself.
fn like(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    // can[j]: the pattern so far takes the first j characters of the name.
    let mut can = vec![false; n.len().saturating_add(1)];
    if let Some(first) = can.first_mut() {
        *first = true;
    }
    let mut i = 0;
    while let Some(&c) = p.get(i) {
        let mut next = vec![false; can.len()];
        let (literal, step) = match c {
            '\\' => (Some(p.get(i + 1).copied().unwrap_or('\\')), 2),
            '%' => {
                let mut any = false;
                for (j, slot) in next.iter_mut().enumerate() {
                    any = any || can.get(j).copied().unwrap_or(false);
                    *slot = any;
                }
                can = next;
                i += 1;
                continue;
            }
            '_' => (None, 1),
            c => (Some(c), 1),
        };
        for j in 0..n.len() {
            if can.get(j).copied().unwrap_or(false)
                && literal.is_none_or(|l| n.get(j) == Some(&l))
                && let Some(slot) = next.get_mut(j + 1)
            {
                *slot = true;
            }
        }
        can = next;
        i += step;
    }
    can.last().copied().unwrap_or(false)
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

    fn grants(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| (*l).to_owned()).collect()
    }

    /// What `SHOW GRANTS` lets the account read: every kind with `ALL` or the right on `*.*` or
    /// the database (a pattern too); each kind it lacks, with the right named.
    #[test]
    fn my_rights_from_show_grants() {
        use crate::tools::{ToolFamily::*, Version};
        let v = |major, minor, patch| Version { major, minor, patch };
        let missing = |g: &[&str], family, server, masking| my_rights(&grants(g), "shop_1", family, server, masking).missing;
        let root = ["GRANT ALL PRIVILEGES ON *.* TO `root`@`%` WITH GRANT OPTION"];
        assert_eq!(missing(&root, Mysql, v(8, 0, 40), true), []);
        assert_eq!(missing(&root, Mariadb, v(11, 8, 2), false), []);
        let ro = ["GRANT USAGE ON *.* TO `ro`@`%`", "GRANT SELECT, SHOW VIEW, LOCK TABLES ON `shop_1`.* TO `ro`@`%`"];
        assert_eq!(
            missing(&ro, Mysql, v(8, 0, 40), true),
            [
                (MyObjects::Events, "EVENT"),
                (MyObjects::Routines, "SHOW_ROUTINE"),
                (MyObjects::Triggers, "TRIGGER"),
                (MyObjects::MaskingPolicies, "SELECT on performance_schema.column_masking_policy")
            ]
        );
        // `mysqldump` 26 reads its masking policies from performance_schema, whatever the server.
        let masking = [ro[1], "GRANT SELECT ON `performance_schema`.`column_masking_policy` TO `ro`@`%`"];
        assert_eq!(missing(&masking, Mysql, v(8, 0, 40), true).len(), 3);
        assert_eq!(missing(&[ro[1], "GRANT SELECT ON `performance\\_schema`.* TO `ro`@`%`"], Mysql, v(8, 0, 40), true).len(), 3);
        assert_eq!(missing(&ro, Mariadb, v(10, 11, 8), false)[1], (MyObjects::Routines, "SELECT on mysql.proc"));
        assert_eq!(missing(&ro, Mysql, v(5, 7, 44), false)[1], (MyObjects::Routines, "SELECT on mysql.proc"));
        // A pattern takes the database; `\_` is an underscore only; a table grant is not the database's.
        let pattern = ["GRANT EVENT, TRIGGER, EXECUTE ON `shop\\_%`.* TO `u`@`%`", "GRANT SELECT ON `mysql`.`proc` TO `u`@`%`"];
        assert_eq!(missing(&pattern, Mysql, v(8, 0, 40), false), []);
        assert_eq!(missing(&pattern, Mariadb, v(10, 11, 8), false), []);
        let other = ["GRANT EVENT, TRIGGER ON `shopx1`.* TO `u`@`%`", "GRANT TRIGGER ON `shop_1`.`t` TO `u`@`%`"];
        let other = my_rights(&grants(&other), "shop_1", Mysql, v(8, 0, 40), false);
        assert_eq!(other.missing.len(), 3);
        // The TRIGGER right on a table of the database: that table's triggers are read all the same.
        assert_eq!(other.triggers_of, ["t"]);
        // An unescaped `_` in a grant is any one character, as the server reads it.
        assert_eq!(my_rights(&grants(&["GRANT EVENT ON `shop_1`.* TO `u`@`%`"]), "shopx1", Mysql, v(8, 0, 40), false).missing.len(), 2);
        // Global SELECT or SHOW_ROUTINE shows MySQL 8's routines; a routine's own grant is no right
        // on the database.
        let global = ["GRANT SELECT, EVENT, TRIGGER ON *.* TO `u`@`%`", "GRANT EXECUTE ON PROCEDURE `shop_1`.`p` TO `u`@`%`"];
        assert_eq!(missing(&global, Mysql, v(8, 0, 40), true), []);
        assert_eq!(missing(&["GRANT SHOW_ROUTINE,EVENT,TRIGGER ON *.* TO `u`@`%`"], Mysql, v(8, 4, 0), false), []);
        assert_eq!(missing(&["nothing dbee reads"], Mysql, v(8, 0, 40), false).len(), 3);
    }

    /// MySQL 8's partial revoke (`partial_revokes=ON`): a right granted on `*.*` and revoked on
    /// one database, by its name as written, is not held on that database.
    #[test]
    fn my_rights_partial_revoke() {
        use crate::tools::{ToolFamily::*, Version};
        let v = Version { major: 8, minor: 0, patch: 46 };
        let lines = grants(&["GRANT SELECT, SHOW VIEW, LOCK TABLES, EVENT, TRIGGER ON *.* TO `d`@`%`", "REVOKE EVENT, TRIGGER ON `shop_1`.* FROM `d`@`%`"]);
        assert_eq!(my_rights(&lines, "shop_1", Mysql, v, false).missing, [(MyObjects::Events, "EVENT"), (MyObjects::Triggers, "TRIGGER")]);
        assert_eq!(my_rights(&lines, "shopx1", Mysql, v, false).missing, []);
    }

    /// Of one account's database rows the server applies one: the row naming the database exactly
    /// (no wildcard) when there is one, so a pattern's rights do not add to it. A role's rows are
    /// the role's own.
    #[test]
    fn my_rights_exact_database_row_hides_patterns() {
        use crate::tools::{ToolFamily::*, Version};
        let v = Version { major: 10, minor: 11, patch: 19 };
        let proc = "GRANT SELECT ON `mysql`.`proc` TO `g`@`%`";
        let two = grants(&["GRANT SELECT, SHOW VIEW ON `shop\\_1`.* TO `g`@`%`", "GRANT EVENT, TRIGGER ON `shop\\_%`.* TO `g`@`%`", proc]);
        assert_eq!(my_rights(&two, "shop_1", Mariadb, v, false).missing, [(MyObjects::Events, "EVENT"), (MyObjects::Triggers, "TRIGGER")]);
        // Another database the pattern takes and no exact row names: the pattern's rights hold.
        assert_eq!(my_rights(&two, "shop_2", Mariadb, v, false).missing, []);
        let role = grants(&["GRANT SELECT ON `shop\\_1`.* TO `g`@`%`", "GRANT `r` TO `g`@`%`", "GRANT EVENT, TRIGGER ON `shop\\_%`.* TO `r`", proc]);
        assert_eq!(my_rights(&role, "shop_1", Mariadb, v, false).missing, []);
    }

    /// The rights of the account's active roles are in its lines: MySQL 8 adds them to the
    /// account's own lines, MariaDB lists the role's own. A role line alone gives nothing.
    #[test]
    fn my_rights_through_roles() {
        use crate::tools::{ToolFamily::*, Version};
        let v = |major, minor, patch| Version { major, minor, patch };
        let mysql = grants(&[
            "GRANT USAGE ON *.* TO `c`@`%`",
            "GRANT SHOW_ROUTINE ON *.* TO `c`@`%`",
            "GRANT SELECT, LOCK TABLES, SHOW VIEW, EVENT, TRIGGER ON `shop_1`.* TO `c`@`%`",
            "GRANT `rb`@`%` TO `c`@`%`",
        ]);
        assert_eq!(my_rights(&mysql, "shop_1", Mysql, v(8, 0, 46), false).missing, []);
        let tables_only = grants(&["GRANT USAGE ON *.* TO `f`@`%`", "GRANT SELECT, LOCK TABLES, SHOW VIEW ON `shop_1`.* TO `f`@`%`", "GRANT `ra`@`%` TO `f`@`%`"]);
        assert_eq!(my_rights(&tables_only, "shop_1", Mysql, v(8, 0, 46), false).missing.len(), 3);
        let mariadb = grants(&[
            "GRANT `rb` TO `c`@`%`",
            "GRANT USAGE ON *.* TO `c`@`%` IDENTIFIED BY PASSWORD '*BB9C7CD8C31AFA10A3B9C98E1579F9FD27CA28FC'",
            "GRANT USAGE ON *.* TO `rb`",
            "GRANT SELECT, LOCK TABLES, SHOW VIEW, EVENT, TRIGGER ON `shop_1`.* TO `rb`",
            "GRANT SELECT ON `mysql`.`proc` TO `rb`",
            "SET DEFAULT ROLE `rb` FOR `c`@`%`",
        ]);
        assert_eq!(my_rights(&mariadb, "shop_1", Mariadb, v(10, 11, 19), false).missing, []);
        for role in ["GRANT `reader`@`%` TO `ro`@`%`", "GRANT `reader`@`%`,`dumper`@`%` TO `ro`@`%`", "GRANT `reader` TO `ro`@`%`"] {
            let lines = grants(&["GRANT USAGE ON *.* TO `ro`@`%`", role]);
            assert_eq!(my_rights(&lines, "shop_1", Mysql, v(8, 0, 46), false).missing.len(), 3, "{role}");
            assert_eq!(my_rights(&lines, "shop_1", Mariadb, v(13, 0, 2), false).missing.len(), 3, "{role}");
        }
    }

    /// A reply of more lines than are read: what the account may read is not known, so nothing is
    /// left out and the tool tries.
    #[test]
    fn my_rights_not_known_leave_nothing_out() {
        use crate::tools::{ToolFamily::*, Version};
        let v = Version { major: 8, minor: 0, patch: 40 };
        let ro = "GRANT USAGE ON *.* TO `ro`@`%`";
        assert_eq!(my_rights(&grants(&[ro, "GRANT PROXY ON ``@`` TO `ro`@`%`"]), "shop_1", Mysql, v, false).missing.len(), 3);
        let many: Vec<String> = std::iter::repeat_n(ro.to_owned(), MY_GRANT_LINES_MAX + 1).collect();
        assert_eq!(my_rights(&many, "shop_1", Mysql, v, false).missing, []);
        assert_eq!(my_rights(&many[..MY_GRANT_LINES_MAX], "shop_1", Mysql, v, false).missing.len(), 3);
    }

    /// What the account may not read is not asked for: no `--events`, no `--routines`,
    /// `--skip-triggers`, and `--skip-masking-policies` only for `mysqldump` 26 and newer.
    #[test]
    fn left_out_kinds_are_not_asked_for() {
        let all = vec![MyObjects::Events, MyObjects::Routines, MyObjects::Triggers, MyObjects::MaskingPolicies];
        let e = MyExport { what: What::Both, tables: Vec::new(), leave_out: all };
        let args = my_args(ToolFamily::Mysql, 26, &e, None);
        assert!(args.contains(&"--skip-masking-policies".to_owned()) && args.contains(&"--skip-triggers".to_owned()), "{args:?}");
        assert!(!args.iter().any(|a| a == "--events" || a == "--routines" || a == "--triggers"), "{args:?}");
        assert!(!my_args(ToolFamily::Mysql, 8, &e, None).contains(&"--skip-masking-policies".to_owned()));
        assert!(!my_args(ToolFamily::Mariadb, 13, &e, None).contains(&"--skip-masking-policies".to_owned()));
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
