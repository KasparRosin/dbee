//! `database.import` with `into: "replace"` on PostgreSQL, for a file that holds rows only (dbee's
//! own rows files, `pg_dump --data-only`): the rows of the tables the file fills are replaced,
//! all or nothing, in one transaction on dbee's own connection.
//!
//! The transaction first takes the locks of what the file replaces ([`hold`]): another session
//! that writes to those tables or uses those sequences makes the import wait, saying so, and its
//! rows never stay beside the file's. The import then reads again what `inspectFile` showed
//! (`confirmed`, required: a replace without it is refused before anything is read) and refuses
//! when it is not the same.
//!
//! Before anything changes, the file is read once for the tables its `INSERT` and `COPY`
//! statements name. They go into one schema, the import's `schema` (else the connection's
//! `current_schema()`): each must be a table of that schema, and a name beginning `pg_` is
//! refused, so that no name of the file can reach a catalog. Then, in one transaction: dbee sets
//! the search path to `pg_catalog, <schema>, pg_temp` (the server's own types and functions
//! first), deletes the rows of those tables, and runs the file through the executor and the
//! allowlist's rows mode, which passes rows into those tables only. Any error, refusal or cancel
//! rolls everything back. A table the file fills that another table's foreign key references is
//! refused before anything changes (its DELETE would fail, or cascade into that other table).
//! Row security is off for the run: a policy that would hide rows from the DELETE fails the
//! import instead of leaving those rows beside the file's. The foreign keys among the tables the
//! file fills are dropped for the run and added again, checked, before `COMMIT`, so tables that
//! reference each other in a circle are replaced together. A user's triggers on the tables run
//! for each row deleted and inserted, as they do for pg_dump's own restore. A file that writes
//! large objects besides rows is refused: large objects are not replaced. A sequence value the file sets (`pg_dump --data-only`) runs once
//! every row is in, after the deferred keys are checked, just before `COMMIT`: PostgreSQL keeps
//! a sequence's value when the transaction rolls back. A `COMMIT` that fails after that (a lost
//! connection) leaves those sequences at the file's values and every row as it was.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_driver::transfer::Progress;
use dbee_driver::{ApplyGate, Connection, Purpose, QUERY_LIMITS};
use dbee_dump::exec::{self, Exec, ExecError, RowsFilter};
use dbee_dump::inspect::Inspected;
use dbee_dump::plan::{Named, ROWS_TABLES_MAX, rows_tables};
use dbee_sql::Dialect;
use dbee_sql::dumpfilter::postgres::{Rows, Target as PgTarget};
use serde_json::json;

use super::import::exec_failed;
use super::inspect::read_failed;
use super::{DatabaseError, Dependent, ForeignKeyFails, MadeBy};
use crate::jobs::Stop;
use crate::transfers::side::SideConnect;
use crate::transfers::{Failed, Started, TransferFrom, TransferKind, Words, cancelled, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

mod hold;
pub(super) mod whole;

pub(super) use hold::{keep, sealed, stamped};

/// What the command decided, for the job.
pub(super) struct Replace {
    pub connection: ConnectionId,
    pub path: PathBuf,
    /// The schema the rows go into; `None`: the connection's `current_schema()`.
    pub schema: Option<String>,
    /// The token of the inspection the user confirmed (`replaces.token`).
    pub confirmed: String,
    /// Where `pg_restore` is looked for, for an archive; `None` when the connection is gone.
    pub restore: Option<super::import::Restore>,
    /// The tables picked from an archive; `None`: all of it.
    pub tables: Option<Vec<dbee_core::TableRef>>,
}

/// Starts the replace job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: Replace) -> Result<Outcome, EngineError> {
    if let Some(why) = super::replace_refused(s, plan.connection) {
        let message = why.message.clone();
        return Err(DatabaseError::ReplaceRefused { objects: Vec::new(), what_to_do: why }.into_error(message));
    }
    s.browse(Which::Id(plan.connection))?;
    let side = SideConnect::of(s, plan.connection)?;
    let database = s.state.connection(Which::Id(plan.connection)).map(|c| c.config.database.clone()).unwrap_or_default();
    let size = std::fs::metadata(&plan.path).ok().map(|m| m.len());
    let progress = Arc::new(Progress::new(None, size, None));
    let stop = Arc::new(Stop::default());
    let t = Started {
        kind: TransferKind::DatabaseImport,
        connection: plan.connection,
        from: TransferFrom::Database(Some(database.clone())),
        file: Some(plan.path.clone()),
        stop: Arc::clone(&stop),
        progress: Arc::clone(&progress),
    };
    // Cleared when the job ends, however it ends (`Session::job_ended`).
    let job = s.jobs.next_id();
    if let Some(c) = s.state.connection_mut(Which::Id(plan.connection)) {
        c.replacing = Some((job, database));
    }
    let connection = plan.connection;
    let work = move |_: crate::JobId| async move { run(plan, side, &stop, &progress).await };
    // Once the replace has committed, the catalog is read again (a whole replace may change a
    // table's columns); then the open table tabs of the connection show the rows it has now (a
    // tab with staged edits keeps them and its rows).
    let then = move |s: &mut Session| {
        if let Err(e) = crate::cmd::connection::refresh_then(s, connection, move |s| reload_tabs(s, connection)) {
            log::info!("the catalog was not read again after a replace: {}", e.code());
            reload_tabs(s, connection);
        }
    };
    Ok(Outcome::Started(crate::transfers::start(s, "database.import", t, work, then)))
}

/// Loads again the open table tabs of `connection` (a tab with staged edits keeps them).
fn reload_tabs(s: &mut Session, connection: crate::ConnectionId) {
    let tabs: Vec<crate::TabId> = s
        .state
        .tabs
        .iter()
        .filter_map(|t| match t {
            crate::Tab::Table(t) if t.connection == connection => Some(t.id),
            _ => None,
        })
        .collect();
    for tab in tabs {
        if let Err(e) = crate::cmd::table::reload_tab(s, tab) {
            log::info!("a table tab was not reloaded after a replace: {}", e.code());
        }
    }
}

async fn run(plan: Replace, side: SideConnect, stop: &Stop, progress: &Progress) -> Result<Json, Failed> {
    let facts = super::import::inspected(&plan.path, stop).await?;
    if plan.tables.is_some() && (facts.kind != dbee_dump::inspect::Kind::PgArchive || facts.data_only) {
        return Err(crate::cmd::bad("tables are picked only from a PostgreSQL archive that makes them: import the whole file").into());
    }
    if facts.kind == dbee_dump::inspect::Kind::PgArchive && facts.compressed {
        return Err(crate::cmd::bad("pg_restore does not read a gzipped archive: unzip it, then replace from the archive").into());
    }
    if facts.kind == dbee_dump::inspect::Kind::PgArchive && facts.data_only {
        return Err(crate::cmd::bad(
            "an archive of rows only does not replace the rows of tables: export the rows as SQL, or replace from an archive of the whole database",
        )
        .into());
    }
    // A dump that makes objects replaces them; a file of rows replaces rows.
    if !facts.data_only && facts.engine == Some("PostgreSQL") && facts.tool.as_ref().is_none_or(|(t, _)| t != "dbee") {
        return whole::run(&plan, &facts, side, stop, progress).await;
    }
    let maker = check_file(&facts)?;
    let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
    let conn = side.open(Purpose::Transfer, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let schema = match plan.schema.clone() {
        Some(schema) => schema,
        None => first(conn.as_ref(), "SELECT pg_catalog.current_schema()")
            .await?
            .ok_or_else(|| crate::cmd::bad("the connection has no current schema: name the schema the rows go into"))?,
    };
    catalog_path(conn.as_ref()).await?;
    let (path, compressed) = (plan.path.clone(), facts.compressed);
    let named = match tokio::task::spawn_blocking(move || rows_tables(&path, compressed)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let named = named.map_err(|os| read_failed(plan.path.clone(), os))?;
    if named.large_objects {
        return Err(large_objects().into());
    }
    let first = plan_rows(conn.as_ref(), &schema, named.clone()).await?;
    let stamp = hold::stamp_until_stopped(&plan.path, stop).await?;
    if stop.is_set() {
        return Err(cancelled().into());
    }
    let p = match locked(conn.as_ref(), &plan, &schema, named, &first, facts.compressed, stamp.as_ref(), stop, progress).await {
        Ok(p) => p,
        Err(e) => {
            conn.close().await;
            return Err(e);
        }
    };
    let d = Dialect::Postgres;
    let quoted = |name: &str| d.ident(name).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())));
    let mut before = vec![format!("SET LOCAL search_path = pg_catalog, {}, pg_temp", quoted(&schema)?), "SET LOCAL row_security = off".to_owned()];
    // The keys among the relations are set aside while their rows go and come, so that tables
    // referencing each other in a circle can be emptied and filled in any order; each is added
    // again before COMMIT, which checks every row against it.
    for k in &p.keys {
        before.push(format!("ALTER TABLE {} DROP CONSTRAINT {}", k.on, quoted(&k.name)?));
    }
    // A partitioned table is emptied with its partitions; a plain table without its inheritance
    // children, which the file does not name.
    for t in &p.filled {
        let only = if t.kind == "p" { "" } else { "ONLY " };
        before.push(format!("DELETE FROM {only}{}", t.quoted()?));
    }
    // A user's trigger or rule can keep a row the DELETE meant to remove: each relation is
    // checked empty before the file's first row goes in.
    for (i, r) in p.set.iter().enumerate() {
        before.push(kept_check(i, r)?);
    }
    let mut after = Vec::with_capacity(p.keys.len());
    for k in &p.keys {
        after.push(format!("ALTER TABLE {} ADD CONSTRAINT {} {}", k.on, quoted(&k.name)?, k.definition));
    }
    let settings = column(conn.as_ref(), "SELECT name FROM pg_catalog.pg_settings").await?;
    let tables = p.tables.clone();
    let mut filter = RowsFilter::new(PgTarget {
        keep_owners: false,
        file_has_drops: false,
        schemas: &[],
        settings: Some(&settings),
        rows: Some(Rows { schema: &schema, tables: &tables, sequences: &p.sequences }),
    });
    let gate = ApplyGate::default();
    let mut checked = hold::Unchanged { inner: &mut filter, before: stamp.as_ref(), path: &plan.path };
    let x = Exec { conn: conn.as_ref(), file: &plan.path, maker, filter: &mut checked, progress, gate: &gate };
    let mut running = std::pin::pin!(exec::run_begun(x, &before, &after));
    let ran = tokio::select! {
        biased;
        ran = &mut running => ran,
        () = stop.stopped() => {
            if gate.cancel() && conn.canceller().cancel().await.is_err() {
                log::info!("a cancel request was not delivered");
            }
            running.await
        }
    };
    let done = match ran {
        Ok(done) => done,
        Err(e) => {
            conn.close().await;
            // A cancel that came once COMMIT was on its way did not stop it: the failure is the
            // COMMIT's own.
            if stop.is_set() && !gate.committing() {
                return Err(cancelled().into());
            }
            if let Some(failed) = key_failed(&e, &p.keys, &after).map(Failed::from).or_else(|| rows_kept(&e, &p.set)) {
                return Err(failed);
            }
            return Err(exec_failed(e, &plan.path, made_by).into());
        }
    };
    conn.close().await;
    progress.bytes.store(std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    Ok(json!({
        "into": "replace",
        "database": Json::Null,
        "schema": schema,
        "tables": tables,
        "path": plan.path,
        "statements": done.statements,
        "rows": done.rows,
        "warnings": [],
        "tool": Json::Null,
        "replaced": { "rowsOf": p.set.iter().map(Rel::shown).collect::<Vec<_>>() },
    }))
}

/// Opens the replace's transaction on `conn` and takes, before anything changes, the locks of
/// what `first` (the plan read before the transaction) replaces: each table it fills (with its
/// partitions and children), `EXCLUSIVE` so that other sessions may still read the old rows, or
/// `ACCESS EXCLUSIVE` when foreign keys among them are set aside for the run; and each sequence
/// the file sets, rewritten by `RESTART` so that its value is kept in the transaction (the
/// file's own `setval` then runs on the rewritten one, both undone by a rollback). Then the plan
/// is read again, as the replace will run it, and compared with what the user confirmed: the
/// file's `stamp` was read before the locks, and under them only its length and time are read.
#[allow(clippy::too_many_arguments)]
async fn locked(
    conn: &dyn Connection,
    plan: &Replace,
    schema: &str,
    named: dbee_dump::plan::RowsFile,
    first: &RowsPlan,
    compressed: bool,
    stamp: Option<&hold::Stamped>,
    stop: &Stop,
    progress: &Progress,
) -> Result<RowsPlan, Failed> {
    hold::begin(conn).await?;
    let mode = if first.keys.is_empty() { "EXCLUSIVE" } else { "ACCESS EXCLUSIVE" };
    let mut steps = Vec::with_capacity(first.filled.len().saturating_add(first.sequences.len()));
    for t in &first.filled {
        steps.push((format!("LOCK TABLE {} IN {mode} MODE", t.quoted()?), t.shown()));
    }
    for q in &first.sequences {
        steps.push((format!("ALTER SEQUENCE {}.{} RESTART", ident(schema)?, ident(q)?), format!("{schema}.{q}")));
    }
    hold::take(conn, &steps, stop, progress).await?;
    let p = plan_rows(conn, schema, named).await?;
    let now = super::inspect::replaces(conn, &plan.path, compressed, Some(schema.to_owned())).await.map(|r| hold::stamped_as(r, stamp, &plan.path));
    hold::confirm(&plan.confirmed, now)?;
    Ok(p)
}

/// The trailer the file must end with, or why it cannot replace rows on PostgreSQL.
fn check_file(facts: &Inspected) -> Result<dbee_sql::dumpfilter::trailer::Maker, EngineError> {
    if !facts.data_only && facts.tool.as_ref().is_some_and(|(t, _)| t == "dbee") {
        let why = Words::new("noRows", "This file holds no rows: it was exported from an empty table, so it names no table to replace.");
        let what = Words::new("exportRows", "Export the table again once it has rows, or empty the table yourself.");
        return Err(DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
            .into_error("This file holds no rows and names no table; nothing was imported."));
    }
    if !facts.data_only {
        return Err(crate::cmd::bad("only a file of rows replaces into an open database yet: import a whole dump into a new database"));
    }
    if facts.engine != Some("PostgreSQL") {
        let why = Words::new("otherEngine", "This file holds rows of another engine; it loads only into that engine.");
        let what = Words::new("useDumpTool", "Export the rows again from a PostgreSQL connection.");
        return Err(DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
            .into_error("This file holds rows of another engine; nothing was imported."));
    }
    match facts.maker().filter(|_| facts.complete == Some(true)) {
        Some(maker) => Ok(maker),
        None => {
            let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
            Err(DatabaseError::DumpIncomplete { made_by }.into_error("The file ends early: it has no end mark, so it was cut; nothing was imported."))
        }
    }
}

/// The tables of `named` as names of `schema`, each checked before anything changes: in that
/// schema, not beginning `pg_`, a table (plain or partitioned) the schema has.
async fn checked_tables(conn: &dyn Connection, schema: &str, named: Vec<Named>) -> Result<Vec<String>, Failed> {
    if named.is_empty() {
        return Err(crate::cmd::bad("the file names no table to fill").into());
    }
    if named.len() > ROWS_TABLES_MAX {
        return Err(crate::cmd::bad(format!("the file fills more than {ROWS_TABLES_MAX} tables")).into());
    }
    let refused = |name: &str, why: String| {
        let dependent =
            Dependent { kind: "table".into(), schema: Some(schema.to_owned()), name: name.to_owned(), depends_on: String::new(), change: None };
        let what = Words::new("checkTable", what_to_do("checkTable"));
        Failed::from(DatabaseError::ReplaceRefused { objects: vec![dependent], what_to_do: what }.into_error(format!("{why}; nothing was imported.")))
    };
    let mut tables = Vec::with_capacity(named.len());
    for (in_schema, table) in named {
        if let Some(other) = in_schema.filter(|s| s != schema) {
            return Err(refused(&table, format!("The file fills {other}.{table}, outside {schema}, the schema the rows go into")));
        }
        if table.starts_with("pg_") {
            return Err(refused(
                &table,
                format!("The file fills a table named {table}: a name beginning pg_ is the server's own, so a file of rows never fills one"),
            ));
        }
        let d = Dialect::Postgres;
        let lit = |v: &str| d.literal(v).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())));
        let sql = format!(
            "SELECT c.relkind::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {}",
            lit(schema)?,
            lit(&table)?
        );
        match first(conn, &sql).await?.as_deref() {
            Some("r" | "p") => tables.push(table),
            Some(_) => return Err(refused(&table, format!("{schema}.{table} is not a table, so the file's rows cannot replace its rows"))),
            None => return Err(refused(&table, format!("{schema} has no table {table}: the file's rows have nowhere to go"))),
        }
    }
    Ok(tables)
}

/// Sets `conn`'s search path to `pg_catalog, pg_temp` for the session, before dbee's own reads of
/// the catalog: an operator or function another role made in a schema of the default path (in
/// `public`, by default, up to PostgreSQL 14) is then never chosen for them, and the definitions
/// the catalog prints name every object with its schema.
pub(in crate::cmd::database) async fn catalog_path(conn: &dyn Connection) -> Result<(), Failed> {
    first(conn, "SELECT pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', false)").await.map(|_| ())
}

async fn first(conn: &dyn Connection, sql: &str) -> Result<Option<String>, Failed> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
    Ok(r.rows.into_iter().next().and_then(|row| row.into_iter().next().flatten()))
}

async fn column(conn: &dyn Connection, sql: &str) -> Result<Vec<String>, Failed> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
    Ok(r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect())
}

async fn rows(conn: &dyn Connection, sql: &str) -> Result<Vec<Vec<String>>, Failed> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
    Ok(r.rows.into_iter().map(|row| row.into_iter().map(Option::unwrap_or_default).collect()).collect())
}

fn lit(v: &str) -> Result<String, Failed> {
    Dialect::Postgres.literal(v).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))
}

fn ident(v: &str) -> Result<String, Failed> {
    Dialect::Postgres.ident(v).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))
}

/// A relation of the catalog, by its oid.
#[derive(Clone, Debug)]
pub(super) struct Rel {
    pub oid: String,
    pub schema: String,
    pub name: String,
    /// `relkind`: `r` a table, `p` a partitioned one.
    pub kind: String,
}

impl Rel {
    /// `schema.name`, as the user reads it.
    pub fn shown(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    pub(super) fn quoted(&self) -> Result<String, Failed> {
        Ok(format!("{}.{}", ident(&self.schema)?, ident(&self.name)?))
    }
}

fn rel_of(row: Vec<String>) -> Option<Rel> {
    let mut c = row.into_iter();
    Some(Rel { oid: c.next()?, schema: c.next()?, name: c.next()?, kind: c.next()? })
}

/// `oids` as a list of oid literals for `IN (…)`; `0` for none, which no relation has.
fn oid_list(rels: &[Rel]) -> Result<String, Failed> {
    if rels.is_empty() {
        return Ok("0".into());
    }
    let mut out = Vec::with_capacity(rels.len());
    for r in rels {
        out.push(format!("{}::pg_catalog.oid", lit(&r.oid)?));
    }
    Ok(out.join(", "))
}

/// What a replace of rows will do, decided before anything changes.
pub(super) struct RowsPlan {
    /// The tables the file fills, as it names them, and the same as relations.
    pub tables: Vec<String>,
    filled: Vec<Rel>,
    /// Every relation whose rows go: the filled tables and, for a partitioned one, its
    /// partitions at every level; in schema and name order.
    pub set: Vec<Rel>,
    keys: Vec<Key>,
    /// The sequences of the schema whose values the file sets.
    sequences: Vec<String>,
}

/// The relations whose rows a replace filling `tables` (relations of the catalog) deletes: each
/// table, and the partitions of a partitioned one at every level; in schema and name order.
pub(super) async fn emptied(conn: &dyn Connection, filled: &[Rel]) -> Result<Vec<Rel>, Failed> {
    let list = oid_list(filled)?;
    let sql = format!(
        "SELECT c.oid::text, n.nspname::text, c.relname::text, c.relkind::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid IN ( \
         SELECT f.oid FROM pg_catalog.pg_class f WHERE f.oid IN ({list}) \
         UNION SELECT t.relid FROM pg_catalog.pg_class f, pg_catalog.pg_partition_tree(f.oid) t WHERE f.oid IN ({list}) AND f.relkind = 'p') \
         ORDER BY 2, 3"
    );
    Ok(rows(conn, &sql).await?.into_iter().filter_map(rel_of).collect())
}

/// The relations of `schema` named `tables`, in that order; a name the schema lacks is left out.
pub(super) async fn relations(conn: &dyn Connection, schema: &str, tables: &[String]) -> Result<Vec<Rel>, Failed> {
    let mut out = Vec::with_capacity(tables.len());
    for t in tables {
        let sql = format!(
            "SELECT c.oid::text, n.nspname::text, c.relname::text, c.relkind::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {}",
            lit(schema)?,
            lit(t)?
        );
        out.extend(rows(conn, &sql).await?.into_iter().filter_map(rel_of));
    }
    Ok(out)
}

/// The refusal of a replace before anything changes: `objects`, and why; `whatToDo` says what
/// the user can do about it.
pub(super) fn refused(objects: Vec<Dependent>, code: &str, why: String) -> Failed {
    let what = Words::new(code, what_to_do(code));
    Failed::from(DatabaseError::ReplaceRefused { objects, what_to_do: what }.into_error(format!("{why}; nothing was imported.")))
}

/// The refusal of a replace called without `confirmed`: it runs only what an inspection of the
/// file showed.
pub(super) fn not_inspected() -> EngineError {
    let why = "A replace runs only what an inspection of the file showed, and this one was not given it: inspect the file first, then import it with what the inspection answered; nothing was imported.";
    DatabaseError::ReplaceRefused { objects: Vec::new(), what_to_do: Words::new("inspectFirst", what_to_do("inspectFirst")) }
        .into_error(why.to_owned())
}

/// What the user can do about a refused replace of `code`.
fn what_to_do(code: &str) -> &'static str {
    match code {
        "otherSchema" => "Choose a schema of your own as SCHEMA, the one the file's tables are in.",
        "checkTable" => "Choose the schema that has the file's tables as SCHEMA, or import the file into a new database.",
        "dropRule" => "Drop the rule first, or import the file into a new database.",
        "checkSequence" => "Choose the schema that has the sequence as SCHEMA, or remove the file's setval line for it.",
        "fillReferencingTables" => {
            "Export the referencing tables' rows into the same file and import them together, or drop those foreign keys first."
        }
        "rowsKept" => "Disable the trigger that keeps the rows, import again, then enable it.",
        "exportDependents" => "Export those objects together with the rest, or drop them first; then inspect the file again.",
        "importIntoNew" => "Import the file into a new database instead.",
        "detachFirst" => {
            "Detach that table from its parent first (DETACH PARTITION or NO INHERIT), or import the file into a new database; then inspect the file again."
        }
        "renameIndex" => "Rename or drop that index in the database, or import the file into a new database; then inspect the file again.",
        "inspectFirst" => {
            "Inspect the file with database.inspectFile (the same path, schema and tables), then import it again with its replaces.token as confirmed."
        }
        "exportInParts" => "Export the rows again in parts that each set fewer sequences (pg_dump -t picks them), and import each part.",
        "useCleanFile" => {
            "Export the database again as an archive with Export Database…, or with pg_dump --clean, or import the file into a new database."
        }
        _ => "Inspect the file again and confirm what it shows.",
    }
}

/// Checks everything the file and the catalog say before anything changes, and decides what
/// the replace will delete, set aside and add again.
async fn plan_rows(conn: &dyn Connection, schema: &str, file: dbee_dump::plan::RowsFile) -> Result<RowsPlan, Failed> {
    if dbee_sql::dumpfilter::postgres::is_system_schema(schema) {
        let why = format!("{schema} is one of the server's own schemas: a file of rows never replaces rows there");
        return Err(refused(Vec::new(), "otherSchema", why));
    }
    if file.sequences.len() > ROWS_TABLES_MAX {
        let why = format!("The file sets more than {ROWS_TABLES_MAX} sequences, more than dbee checks before a replace");
        return Err(refused(Vec::new(), "exportInParts", why));
    }
    let tables = checked_tables(conn, schema, file.tables).await?;
    let filled = relations(conn, schema, &tables).await?;
    let set = emptied(conn, &filled).await?;
    no_rules(conn, &set).await?;
    no_outside_keys(conn, &set).await?;
    let keys = keys_among(conn, &set).await?;
    let mut sequences = Vec::with_capacity(file.sequences.len());
    for (in_schema, name) in file.sequences {
        let sql = format!(
            "SELECT c.relkind::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {}",
            lit(&in_schema)?,
            lit(&name)?
        );
        if in_schema != schema || first(conn, &sql).await?.as_deref() != Some("S") {
            let dependent =
                Dependent { kind: "sequence".into(), schema: Some(in_schema.clone()), name: name.clone(), depends_on: String::new(), change: None };
            let why = format!("The file sets the sequence {in_schema}.{name}, which {schema} does not have");
            return Err(refused(vec![dependent], "checkSequence", why));
        }
        sequences.push(name);
    }
    Ok(RowsPlan { tables, filled, set, keys, sequences })
}

/// Refuses when a relation whose rows go has a rule: a rule on DELETE or INSERT can keep the
/// old rows or write elsewhere, and the import could not say the rows were replaced.
async fn no_rules(conn: &dyn Connection, set: &[Rel]) -> Result<(), Failed> {
    let sql = format!(
        "SELECT r.rulename::text, n.nspname::text, c.relname::text FROM pg_catalog.pg_rewrite r \
         JOIN pg_catalog.pg_class c ON c.oid = r.ev_class JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE r.ev_class IN ({}) AND r.rulename <> '_RETURN' ORDER BY 2, 3, 1 LIMIT 100",
        oid_list(set)?
    );
    let objects: Vec<Dependent> = rows(conn, &sql)
        .await?
        .into_iter()
        .filter_map(|row| {
            let mut c = row.into_iter();
            let (name, in_schema, table) = (c.next()?, c.next()?, c.next()?);
            Some(Dependent { kind: "rule".into(), depends_on: format!("{in_schema}.{table}"), schema: Some(in_schema), name, change: None })
        })
        .collect();
    let Some(one) = objects.first() else { return Ok(()) };
    let why = format!(
        "The rule {} on {} could keep or move rows when dbee deletes them, so the rows would not be replaced as the file says",
        one.name, one.depends_on
    );
    Err(refused(objects, "dropRule", why))
}

/// Refuses when a foreign key from a table outside `set`, in any schema, references a relation
/// of it, an ancestor of one (a key on a partitioned table reaches its partitions' rows) or a
/// partition of one: the DELETE would fail on it or, with `ON DELETE CASCADE` or `SET NULL`,
/// change that table's rows too. The refusal names every such key (at most 100).
async fn no_outside_keys(conn: &dyn Connection, set: &[Rel]) -> Result<(), Failed> {
    let objects = outside_keys(conn, set).await?;
    if objects.is_empty() {
        return Ok(());
    }
    let named: Vec<String> =
        objects.iter().take(5).map(|o| format!("{}.{} (on {})", o.schema.as_deref().unwrap_or_default(), o.name, o.depends_on)).collect();
    let more = match objects.len().saturating_sub(named.len()) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let (keys, they) = if objects.len() == 1 { ("The foreign key", "references a table") } else { ("The foreign keys", "reference tables") };
    let why = format!(
        "{keys} {}{more} {they} whose rows the file replaces: a file of rows replaces only tables no other table references",
        named.join(", ")
    );
    Err(refused(objects, "fillReferencingTables", why))
}

/// The foreign keys that [`no_outside_keys`] refuses, each as `{kind: "foreignKey", schema,
/// name: "<table>.<key>", dependsOn: "<schema>.<table>"}`, at most 100.
pub(super) async fn outside_keys(conn: &dyn Connection, set: &[Rel]) -> Result<Vec<Dependent>, Failed> {
    let list = oid_list(set)?;
    let sql = format!(
        "SELECT con.conname::text, cn.nspname::text, cl.relname::text, pn.nspname::text || '.' || pl.relname::text \
         FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class cl ON cl.oid = con.conrelid JOIN pg_catalog.pg_namespace cn ON cn.oid = cl.relnamespace \
         JOIN pg_catalog.pg_class pl ON pl.oid = con.confrelid JOIN pg_catalog.pg_namespace pn ON pn.oid = pl.relnamespace \
         WHERE con.contype = 'f' AND con.conrelid NOT IN ({list}) AND con.confrelid IN ( \
           SELECT s.oid FROM pg_catalog.pg_class s WHERE s.oid IN ({list}) \
           UNION SELECT a.relid FROM pg_catalog.pg_class s, pg_catalog.pg_partition_ancestors(s.oid) a WHERE s.oid IN ({list}) \
           UNION SELECT t.relid FROM pg_catalog.pg_class s, pg_catalog.pg_partition_tree(s.oid) t WHERE s.oid IN ({list})) \
         ORDER BY 2, 3, 1 LIMIT 100"
    );
    let mut objects: Vec<Dependent> = rows(conn, &sql)
        .await?
        .into_iter()
        .filter_map(|row| {
            let mut c = row.into_iter();
            let (name, in_schema, table, parent) = (c.next()?, c.next()?, c.next()?, c.next()?);
            Some(Dependent { kind: "foreignKey".into(), schema: Some(in_schema), name: format!("{table}.{name}"), depends_on: parent, change: None })
        })
        .collect();
    objects.dedup();
    Ok(objects)
}

/// A foreign key between two relations whose rows go (or of one onto itself).
struct Key {
    name: String,
    /// The relation holding it, quoted; and both ends as the user reads them.
    on: String,
    table: String,
    references: String,
    /// `pg_get_constraintdef`'s text, every name in it qualified.
    definition: String,
}

/// The foreign keys among `set`, in either direction, as declared (a partition's copy of its
/// parent's key goes and comes with it). Read with the search path set to `pg_catalog` alone,
/// so that their definitions name every table with its schema.
async fn keys_among(conn: &dyn Connection, set: &[Rel]) -> Result<Vec<Key>, Failed> {
    let list = oid_list(set)?;
    first(conn, "SELECT pg_catalog.set_config('search_path', 'pg_catalog', false)").await?;
    let sql = format!(
        "SELECT con.conname::text, cn.nspname::text, cl.relname::text, pn.nspname::text, pl.relname::text, pg_catalog.pg_get_constraintdef(con.oid) \
         FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class cl ON cl.oid = con.conrelid JOIN pg_catalog.pg_namespace cn ON cn.oid = cl.relnamespace \
         JOIN pg_catalog.pg_class pl ON pl.oid = con.confrelid JOIN pg_catalog.pg_namespace pn ON pn.oid = pl.relnamespace \
         WHERE con.contype = 'f' AND con.conparentid = 0::pg_catalog.oid AND con.conrelid IN ({list}) AND con.confrelid IN ({list}) ORDER BY 2, 3, 1"
    );
    let mut keys = Vec::new();
    for row in rows(conn, &sql).await? {
        let mut c = row.into_iter();
        let (Some(name), Some(cs), Some(ct), Some(ps), Some(pt), Some(definition)) = (c.next(), c.next(), c.next(), c.next(), c.next(), c.next())
        else {
            continue;
        };
        keys.push(Key {
            name,
            on: format!("{}.{}", ident(&cs)?, ident(&ct)?),
            table: format!("{cs}.{ct}"),
            references: format!("{ps}.{pt}"),
            definition,
        });
    }
    Ok(keys)
}

/// The statement that fails when relation `r` (the `i`th of the set) still has a row after the
/// DELETEs; [`rows_kept`] reads its failure.
fn kept_check(i: usize, r: &Rel) -> Result<String, Failed> {
    // The cast reads the row, so the server evaluates it only for a row that is there (a
    // constant one would be evaluated, and fail, as the statement is planned).
    Ok(format!("SELECT CAST({} || pg_catalog.left(x::text, 0) AS integer) FROM ONLY {} x LIMIT 1", lit(&format!("{KEPT}{i}"))?, r.quoted()?))
}

/// The text a failed [`kept_check`] carries before the relation's place in the set.
const KEPT: &str = "dbee: rows kept in relation ";

/// What the import answers when a relation kept rows after its DELETE (a user's trigger that
/// returned no row, for one): named, nothing changed.
fn rows_kept(e: &ExecError, set: &[Rel]) -> Option<Failed> {
    let ExecError::Server { error, .. } = e else { return None };
    let at = error.message.split(KEPT).nth(1)?;
    let digits: String = at.chars().take_while(char::is_ascii_digit).collect();
    let r = set.get(digits.parse::<usize>().ok()?)?;
    let shown = r.shown();
    let dependent = Dependent { kind: "table".into(), schema: Some(r.schema.clone()), name: r.name.clone(), depends_on: String::new(), change: None };
    let why = format!(
        "{shown} kept rows when dbee deleted them (a trigger of the table's can keep a row), so its rows would not be replaced as the file says"
    );
    Some(refused(vec![dependent], "rowsKept", why))
}

/// `foreignKeyFails` when `e` is the server refusing to add one of `keys` again (`after`, in
/// the same order) because a new row references nothing.
fn key_failed(e: &ExecError, keys: &[Key], after: &[String]) -> Option<EngineError> {
    let ExecError::Server { statement, error, .. } = e else { return None };
    if error.code != "23503" {
        return None;
    }
    let at = after.iter().position(|sql| exec::statement_head(sql.as_bytes()) == *statement)?;
    let k = keys.get(at)?;
    let sample = error.detail.as_deref().map(key_sample).unwrap_or(Json::Null);
    let message =
        format!("The new rows of {} reference rows {} does not have (foreign key {}); nothing was imported.", k.table, k.references, k.name);
    let fails = ForeignKeyFails { constraint: k.name.clone(), table: k.table.clone(), references: k.references.clone(), sample };
    Some(DatabaseError::ForeignKeyFails(fails).into_error(message))
}

/// The key a server's `Key (a, b)=(1, 2) is not present …` names, as `{column: value}`; when the
/// columns and values cannot be paired, `{key: <the text between the brackets>}`.
fn key_sample(detail: &str) -> Json {
    let Some((columns, rest)) = detail.strip_prefix("Key (").and_then(|r| r.split_once(")=(")) else { return Json::Null };
    let values = rest.rsplit_once(") is not present").map_or(rest, |(v, _)| v);
    let (columns, values): (Vec<&str>, Vec<&str>) = (columns.split(", ").collect(), values.split(", ").collect());
    if columns.len() != values.len() {
        return json!({ "key": values.join(", ") });
    }
    Json::Object(columns.into_iter().zip(values).map(|(c, v)| (c.to_owned(), json!(v))).collect())
}

/// The refusal of a file of rows that writes large objects too.
fn large_objects() -> EngineError {
    let why = Words::new(
        "largeObjects",
        "This file holds large objects besides rows: replacing the rows of tables leaves large objects as they are, so the file would not be imported whole.",
    );
    let what = Words::new(
        "leaveOutLargeObjects",
        "Export the rows again with pg_dump --data-only and --schema or --table, which leave large objects out, or import the whole dump into a new database.",
    );
    DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
        .into_error("This file holds large objects besides rows, and a replace of rows does not replace large objects; nothing was imported.")
}

#[cfg(test)]
mod tests {
    use super::key_sample;
    use serde_json::json;

    /// The sample of a key the server names; one whose values hold the separator stays whole.
    #[test]
    fn the_key_a_server_names() {
        assert_eq!(key_sample("Key (b_id)=(99) is not present in table \"b\"."), json!({ "b_id": "99" }));
        assert_eq!(key_sample("Key (a, b)=(1, x) is not present in table \"p\"."), json!({ "a": "1", "b": "x" }));
        assert_eq!(key_sample("Key (a)=(x, y) is not present in table \"p\"."), json!({ "key": "x, y" }));
        assert_eq!(key_sample("something else"), json!(null));
    }
}
