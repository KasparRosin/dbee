//! `database.import` into a new PostgreSQL database: the file's statements run through dbee's own
//! connection to the database it made ([`dbee_dump::exec`]), inside one transaction, checked by
//! the PostgreSQL dump allowlist. No client tool runs for a plain file. The new database is made
//! first, from a connection of dbee's own to the server's current database, and dropped again when
//! the import fails or is cancelled, so a failed import leaves nothing behind.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_config::DbKind;
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{ApplyGate, Connection, DbError, Purpose, QUERY_LIMITS};
use dbee_dump::exec::{self, Exec, ExecError, PostgresFilter};
use dbee_dump::inspect::{self, Inspected, Kind};
use dbee_sql::dumpfilter::postgres::Target as PgTarget;
use dbee_sql::dumpfilter::trailer::Maker;
use dbee_sql::splitter::SplitError;
use serde_json::json;

use super::inspect::{mismatch, read_failed};
use super::{DatabaseError, MadeBy};
use crate::jobs::Stop;
use crate::transfers::side::SideConnect;
use crate::transfers::{ServerError, Started, TransferFrom, TransferKind, Warning, WarningCode, Words, cancelled, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session};

/// What the command decided, for the job.
pub(super) struct NewDatabase {
    pub connection: ConnectionId,
    pub path: PathBuf,
    pub name: String,
    pub keep_owners: bool,
}

/// A database name as PostgreSQL reads a quoted identifier.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Checks a new database's name: what PostgreSQL takes as a name.
pub(super) fn check_name(name: &str) -> Result<(), EngineError> {
    if name.is_empty() {
        return Err(super::bad("`name` must name the new database"));
    }
    if name.len() > inspect::PG_NAME_BYTES {
        return Err(super::bad(format!("`name` is {} bytes; PostgreSQL takes at most {}", name.len(), inspect::PG_NAME_BYTES)));
    }
    if name.contains('\0') {
        return Err(super::bad("`name` holds a NUL character"));
    }
    Ok(())
}

/// Starts the import job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: NewDatabase) -> Result<Outcome, EngineError> {
    s.browse(crate::Which::Id(plan.connection))?;
    let control = SideConnect::of(s, plan.connection)?;
    let target = SideConnect::of(s, plan.connection)?.with_database(&plan.name);
    let size = std::fs::metadata(&plan.path).map(|m| m.len()).ok();
    let progress = Arc::new(Progress::new(None, size, None));
    let stop = Arc::new(Stop::default());
    let t = Started {
        kind: TransferKind::DatabaseImport,
        connection: plan.connection,
        from: TransferFrom::Database(Some(plan.name.clone())),
        file: Some(plan.path.clone()),
        stop: Arc::clone(&stop),
        progress: Arc::clone(&progress),
    };
    let work = move |_: crate::JobId| async move { run(plan, control, target, &stop, &progress).await };
    let job = crate::transfers::start(s, "database.import", t, work, |_| {});
    Ok(Outcome::Started(job))
}

async fn run(plan: NewDatabase, control: SideConnect, target: SideConnect, stop: &Stop, progress: &Progress) -> Result<Json, EngineError> {
    let file = plan.path.clone();
    let read = match tokio::task::spawn_blocking(move || inspect::inspect(&file)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let facts = read.map_err(|os| read_failed(plan.path.clone(), os))?;
    let maker = check_file(&facts)?;
    let control = control.open(Purpose::Browse, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let made = format!("CREATE DATABASE {}", quoted(&plan.name));
    control.run_untyped(&made, QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let ran = into_new(&plan, &facts, maker, target, stop, progress).await;
    match ran {
        Ok(done) => Ok(done),
        Err(e) => {
            progress.set_step(Some(Step::Cleaning));
            // The import's own connection is ended by now; a session still on the database
            // (none of dbee's) is ended by the drop.
            let drop = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", quoted(&plan.name));
            if let Err(d) = control.run_untyped(&drop, QUERY_LIMITS).await {
                log::warn!("the new database of a failed import could not be dropped: {}", d.code());
            }
            Err(e)
        }
    }
}

/// The trailer a file must end with, or why it cannot be imported into PostgreSQL.
fn check_file(facts: &Inspected) -> Result<Maker, EngineError> {
    match facts.kind {
        Kind::PgSql => {}
        Kind::PgArchive => {
            // An archive goes through `pg_restore -f -` first, which is not wired yet.
            return Err(super::comes_later());
        }
        Kind::Sql => {
            let why = Words::new("unknownMaker", "No known tool made this file, so dbee cannot tell whether it is complete.");
            let what = Words::new("useDumpTool", "Export the database again with pg_dump or dbee, as plain SQL or an archive.");
            return Err(DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
                .into_error("No known tool made this file; nothing was imported."));
        }
        other => {
            let (why, _) = mismatch(other, DbKind::Postgres);
            let file_kind = super::inspect::dump_kind(other);
            return Err(DatabaseError::DumpMismatch { file_kind, connection_kind: "postgres".into() }.into_error(why.message));
        }
    }
    if facts.complete != Some(true) {
        let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
        return Err(
            DatabaseError::DumpIncomplete { made_by }.into_error("The file ends early: it has no end mark, so it was cut; nothing was imported.")
        );
    }
    Ok(Maker::PgDump)
}

async fn into_new(
    plan: &NewDatabase,
    facts: &Inspected,
    maker: Maker,
    target: SideConnect,
    stop: &Stop,
    progress: &Progress,
) -> Result<Json, EngineError> {
    let conn = target.open(Purpose::Transfer, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let schemas = column(conn.as_ref(), "SELECT nspname FROM pg_catalog.pg_namespace").await?;
    let settings = column(conn.as_ref(), "SELECT name FROM pg_catalog.pg_settings").await?;
    let mut filter =
        PostgresFilter(PgTarget { keep_owners: plan.keep_owners, file_has_drops: facts.has_drops, schemas: &schemas, settings: Some(&settings) });
    let gate = ApplyGate::default();
    let mut running = std::pin::pin!(exec::run(Exec { conn: conn.as_ref(), file: &plan.path, maker, filter: &mut filter, progress, gate: &gate }));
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
            // The executor's ROLLBACK may not have reached the server: ending the session rolls
            // back whatever it left open before the failure is reported.
            conn.close().await;
            return Err(exec_failed(e, &plan.path, MadeBy { tool: "pg_dump".into(), version: None }));
        }
    };
    progress.bytes.store(std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    let warnings: Vec<Warning> = done
        .settings_dropped
        .iter()
        .map(|name| Warning {
            code: WarningCode::SettingDropped,
            object: Some(name.clone()),
            message: format!("The file sets {name}, which this server does not know; the setting was left out."),
        })
        .collect();
    Ok(json!({
        "into": "new",
        "database": plan.name,
        "path": plan.path,
        "statements": done.statements,
        "rows": done.rows,
        "warnings": warnings,
        "tool": Json::Null,
        "replaced": Json::Null,
    }))
}

async fn column(conn: &dyn Connection, sql: &str) -> Result<Vec<String>, EngineError> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    Ok(r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect())
}

/// An executor's error as the command answers it; `made_by`, the tool that made the file.
pub(super) fn exec_failed(e: ExecError, path: &std::path::Path, made_by: MadeBy) -> EngineError {
    let message = e.to_string();
    match e {
        ExecError::Incomplete => DatabaseError::DumpIncomplete { made_by }.into_error(format!("{message}; nothing was imported.")),
        ExecError::Read(os) => read_failed(path.to_owned(), os),
        ExecError::Split(e) => {
            let line = match &e {
                SplitError::TooLong { line, .. }
                | SplitError::Cut { line, .. }
                | SplitError::Encoding { line }
                | SplitError::Nul { line }
                | SplitError::CopyLine { line }
                | SplitError::Delimiter { line }
                | SplitError::TooManyNames { line } => Some(*line),
                SplitError::Finished => None,
            };
            let why = Words::new("cannotSplit", format!("{e}."));
            let what = Words::new("checkFile", "Check that the file is the whole dump, as its tool wrote it.");
            DatabaseError::DumpRefused { why, object: None, statement: None, line, what_to_do: what }
                .into_error(format!("{message}; nothing was imported."))
        }
        ExecError::Refused { why, line, statement } => {
            let words = Words::new("notAllowed", format!("{why}."));
            let what = Words::new("removeStatement", "Remove that statement from the file and import it again.");
            DatabaseError::DumpRefused { why: words, object: None, statement: Some(statement), line: Some(line), what_to_do: what }
                .into_error(format!("Line {line}: {why}; nothing was imported."))
        }
        ExecError::Server { line, statement, error, known } => {
            let r = ServerError {
                server_code: error.code.clone(),
                message: error.message.clone(),
                detail: error.detail.clone(),
                hint: error.hint.clone(),
                line: (line > 0).then_some(line),
                statement: Some(statement),
                known: known.as_ref().map(|k| k.cause),
                object: known.and_then(|k| k.object),
                ..ServerError::default()
            };
            DatabaseError::Server(r).into_error(format!("{message}; nothing was imported."))
        }
        ExecError::Charset { .. } => {
            let why = Words::new("notAllowed", format!("{message}."));
            let what = Words::new("removeStatement", "Remove that statement from the file and import it again.");
            DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }.into_error(message)
        }
        ExecError::Db { error, .. } => db_failed(&error),
        ExecError::Cancelled => cancelled(),
        ExecError::CommitUnknown(error) => {
            db_failed(&DbError::Other(format!("the connection failed during COMMIT, so whether the import committed is unknown: {error}")))
        }
    }
}
