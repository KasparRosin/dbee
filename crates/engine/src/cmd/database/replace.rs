//! `database.import` with `into: "replace"` on PostgreSQL, for a file that holds rows only (dbee's
//! own rows files, `pg_dump --data-only`): the rows of the tables the file fills are replaced,
//! all or nothing, in one transaction on dbee's own connection.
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
//! import instead of leaving those rows beside the file's. The tables are emptied with the tables
//! that reference others first. A sequence value the file sets (`pg_dump --data-only`) runs once
//! every row is in, after the deferred keys are checked, just before `COMMIT`: PostgreSQL keeps
//! a sequence's value when the transaction rolls back. A `COMMIT` that fails after that (a lost
//! connection) leaves those sequences at the file's values and every row as it was.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_driver::transfer::Progress;
use dbee_driver::{ApplyGate, Connection, Purpose, QUERY_LIMITS};
use dbee_dump::exec::{self, Exec, RowsFilter};
use dbee_dump::inspect::{self, Inspected};
use dbee_dump::plan::{Named, ROWS_TABLES_MAX, rows_tables};
use dbee_sql::Dialect;
use dbee_sql::dumpfilter::postgres::{Rows, Target as PgTarget};
use serde_json::json;

use super::import::exec_failed;
use super::inspect::read_failed;
use super::{DatabaseError, Dependent, MadeBy};
use crate::jobs::Stop;
use crate::transfers::side::SideConnect;
use crate::transfers::{Failed, Started, TransferFrom, TransferKind, Words, cancelled, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

/// What the command decided, for the job.
pub(super) struct Replace {
    pub connection: ConnectionId,
    pub path: PathBuf,
    /// The schema the rows go into; `None`: the connection's `current_schema()`.
    pub schema: Option<String>,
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
    let id = plan.connection;
    let job = s.jobs.next_id();
    if let Some(c) = s.state.connection_mut(Which::Id(id)) {
        c.replacing = Some((job, database));
    }
    let work = move |_: crate::JobId| async move { run(plan, side, &stop, &progress).await };
    let started = crate::transfers::start(s, "database.import", t, work, move |s| {
        if let Some(c) = s.state.connection_mut(Which::Id(id)) {
            c.replacing = None;
        }
    });
    Ok(Outcome::Started(started))
}

async fn run(plan: Replace, side: SideConnect, stop: &Stop, progress: &Progress) -> Result<Json, Failed> {
    let file = plan.path.clone();
    let read = match tokio::task::spawn_blocking(move || inspect::inspect(&file)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let facts = read.map_err(|os| read_failed(plan.path.clone(), os))?;
    let maker = check_file(&facts)?;
    let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
    let conn = side.open(Purpose::Transfer, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let schema = match plan.schema.clone() {
        Some(schema) => schema,
        None => first(conn.as_ref(), "SELECT pg_catalog.current_schema()")
            .await?
            .ok_or_else(|| crate::cmd::bad("the connection has no current schema: name the schema the rows go into"))?,
    };
    let (path, compressed) = (plan.path.clone(), facts.compressed);
    let named = match tokio::task::spawn_blocking(move || rows_tables(&path, compressed)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let named = named.map_err(|os| read_failed(plan.path.clone(), os))?;
    let tables = checked_tables(conn.as_ref(), &schema, named).await?;
    no_outside_keys(conn.as_ref(), &schema, &tables).await?;
    let emptied = referencing_first(conn.as_ref(), &schema, &tables).await?;
    if stop.is_set() {
        return Err(cancelled().into());
    }
    let d = Dialect::Postgres;
    let quoted = |name: &str| d.ident(name).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())));
    let mut before = vec![format!("SET LOCAL search_path = pg_catalog, {}, pg_temp", quoted(&schema)?), "SET LOCAL row_security = off".to_owned()];
    for t in &emptied {
        before.push(format!("DELETE FROM {}.{}", quoted(&schema)?, quoted(t)?));
    }
    let settings = column(conn.as_ref(), "SELECT name FROM pg_catalog.pg_settings").await?;
    let mut filter = RowsFilter::new(PgTarget {
        keep_owners: false,
        file_has_drops: false,
        schemas: &[],
        settings: Some(&settings),
        rows: Some(Rows { schema: &schema, tables: &tables }),
    });
    let gate = ApplyGate::default();
    let x = Exec { conn: conn.as_ref(), file: &plan.path, maker, filter: &mut filter, progress, gate: &gate };
    let mut running = std::pin::pin!(exec::run_with(x, &before));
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
            if stop.is_set() {
                return Err(cancelled().into());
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
        "replaced": { "rowsOf": tables },
    }))
}

/// The trailer the file must end with, or why it cannot replace rows on PostgreSQL.
fn check_file(facts: &Inspected) -> Result<dbee_sql::dumpfilter::trailer::Maker, EngineError> {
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
        let dependent = Dependent { kind: "table".into(), schema: Some(schema.to_owned()), name: name.to_owned(), depends_on: String::new() };
        let what = Words::new("checkTable", why.clone());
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

async fn first(conn: &dyn Connection, sql: &str) -> Result<Option<String>, Failed> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
    Ok(r.rows.into_iter().next().and_then(|row| row.into_iter().next().flatten()))
}

async fn column(conn: &dyn Connection, sql: &str) -> Result<Vec<String>, Failed> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
    Ok(r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect())
}

/// Refuses when a foreign key of a table the file does not fill references one it fills: the
/// DELETE would fail on it or, with `ON DELETE CASCADE`, empty that table's rows too.
async fn no_outside_keys(conn: &dyn Connection, schema: &str, tables: &[String]) -> Result<(), Failed> {
    let d = Dialect::Postgres;
    let lit = |v: &str| d.literal(v).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())));
    let mut list = Vec::with_capacity(tables.len());
    for t in tables {
        list.push(lit(t)?);
    }
    let (schema_lit, list) = (lit(schema)?, list.join(", "));
    let sql = format!(
        "SELECT con.conname::text, cn.nspname::text, cl.relname::text, pl.relname::text \
         FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class cl ON cl.oid = con.conrelid JOIN pg_catalog.pg_namespace cn ON cn.oid = cl.relnamespace \
         JOIN pg_catalog.pg_class pl ON pl.oid = con.confrelid JOIN pg_catalog.pg_namespace pn ON pn.oid = pl.relnamespace \
         WHERE con.contype = 'f' AND con.conparentid = 0 AND pn.nspname = {schema_lit} AND pl.relname IN ({list}) \
         AND NOT (cn.nspname = {schema_lit} AND cl.relname IN ({list})) ORDER BY 2, 3, 1 LIMIT 100"
    );
    let r = conn.run_untyped(&sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
    let objects: Vec<Dependent> = r
        .rows
        .into_iter()
        .filter_map(|row| {
            let mut c = row.into_iter();
            let (name, in_schema, table, parent) = (c.next()??, c.next()??, c.next()??, c.next()??);
            Some(Dependent {
                kind: "foreignKey".into(),
                schema: Some(in_schema),
                name: format!("{table}.{name}"),
                depends_on: format!("{schema}.{parent}"),
            })
        })
        .collect();
    let Some(one) = objects.first() else { return Ok(()) };
    let why = format!(
        "The foreign key {} references {}, whose rows the file replaces: a file of rows replaces only tables no other table references",
        one.name, one.depends_on
    );
    let what = Words::new("fillReferencingTables", why.clone());
    Err(DatabaseError::ReplaceRefused { objects, what_to_do: what }.into_error(format!("{why}; nothing was imported.")).into())
}

/// `tables` in the order their rows are deleted: a table another of them references by a foreign
/// key after that other, so that no DELETE leaves a row of the set referencing nothing. Tables
/// that reference each other in a circle keep their order; the server then refuses the DELETE
/// and the import changes nothing.
async fn referencing_first(conn: &dyn Connection, schema: &str, tables: &[String]) -> Result<Vec<String>, Failed> {
    let d = Dialect::Postgres;
    let lit = |v: &str| d.literal(v).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())));
    let mut list = Vec::with_capacity(tables.len());
    for t in tables {
        list.push(lit(t)?);
    }
    let (schema_lit, list) = (lit(schema)?, list.join(", "));
    let sql = format!(
        "SELECT cl.relname::text, pl.relname::text FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class cl ON cl.oid = con.conrelid JOIN pg_catalog.pg_namespace cn ON cn.oid = cl.relnamespace \
         JOIN pg_catalog.pg_class pl ON pl.oid = con.confrelid JOIN pg_catalog.pg_namespace pn ON pn.oid = pl.relnamespace \
         WHERE con.contype = 'f' AND cn.nspname = {schema_lit} AND pn.nspname = {schema_lit} \
         AND cl.relname IN ({list}) AND pl.relname IN ({list}) AND cl.oid <> pl.oid"
    );
    let r = conn.run_untyped(&sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
    let edges: Vec<(String, String)> = r
        .rows
        .into_iter()
        .filter_map(|row| {
            let mut c = row.into_iter();
            Some((c.next()??, c.next()??))
        })
        .collect();
    Ok(children_first(tables, &edges))
}

/// `tables` with each child of `edges` (`(child, parent)`) before its parents; what a circle
/// leaves keeps its order, after the rest.
fn children_first(tables: &[String], edges: &[(String, String)]) -> Vec<String> {
    let mut left: Vec<&String> = tables.iter().collect();
    let mut out = Vec::with_capacity(tables.len());
    loop {
        // A table no table still left references comes next.
        let free = left.iter().position(|t| !edges.iter().any(|(child, parent)| parent == *t && child != parent && left.contains(&child)));
        match free {
            Some(at) => out.push(left.remove(at).clone()),
            None => break,
        }
    }
    out.extend(left.into_iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::children_first;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A referencing table's rows go before those of the table it references; a circle keeps
    /// the file's order.
    #[test]
    fn referencing_tables_are_emptied_first() {
        let edges = |v: &[(&str, &str)]| v.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect::<Vec<_>>();
        let order = children_first(&names(&["customers", "orders", "lines"]), &edges(&[("orders", "customers"), ("lines", "orders")]));
        assert_eq!(order, names(&["lines", "orders", "customers"]));
        let order = children_first(&names(&["a", "b", "c"]), &edges(&[("a", "b"), ("b", "a")]));
        assert_eq!(order, names(&["c", "a", "b"]));
        assert_eq!(children_first(&names(&["t"]), &[]), names(&["t"]));
    }
}
