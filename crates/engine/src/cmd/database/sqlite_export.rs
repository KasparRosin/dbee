//! `database.export` on SQLite: dbee's own dump ([`dbee_transfer::sqlite_db::export`]), no tool,
//! read through a connection of the export's own in one read transaction and written into a
//! [`PartFile`]. A stop is asked between tables and batches; a stopped or failed dump leaves no
//! file.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_driver::transfer::Progress;
use dbee_driver::{Connection, DbError, PartFile};
use dbee_transfer::sqlite_db::{DumpError, DumpWarning, export_picked};
use serde_json::json;

use super::export::{Export, Plan};
use crate::Json;
use crate::cmd::bad;
use crate::cmd::connection::db_error;
use crate::jobs::Stop;
use crate::transfers::side::SideError;
use crate::transfers::{Failed, Warning, WarningCode, blocking, cancelled, file_failed, part_failed};

/// Runs the export of `plan` through the connection `conn` gives.
pub(super) async fn run(
    plan: Plan,
    stop: &Arc<Stop>,
    progress: &Arc<Progress>,
    conn: impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send,
) -> Result<Json, Failed> {
    let conn = tokio::select! {
        c = conn => c.map_err(|e| Failed::from(db_error(&e.into_db_error())))?,
        () = stop.stopped() => return Err(cancelled().into()),
    };
    let (path, force, allowed) = (plan.path.clone(), plan.force, plan.allowed_dirs.clone());
    let part = blocking(move || PartFile::create(&path, force, allowed.as_deref())).await?.map_err(|e| part_failed(&plan.path, e))?;
    let asked = Arc::clone(stop);
    let picked = match &plan.export {
        Export::Sqlite(picked) => picked.as_deref(),
        _ => None,
    };
    let (part, result) = export_picked(&conn, part, picked, Arc::clone(progress), Arc::new(move || asked.is_set())).await;
    if stop.is_set() {
        // Dropping the part file removes it.
        return Err(cancelled().into());
    }
    let dumped = match result {
        Ok(d) => d,
        Err(DumpError::Stopped) => return Err(cancelled().into()),
        Err(DumpError::Db(e)) => return Err(db_error(&e).into()),
        Err(DumpError::Io(e)) => return Err(file_failed(&plan.path, e.to_string()).into()),
        Err(DumpError::Invalid(m)) => return Err(db_error(&DbError::Other(m)).into()),
        Err(DumpError::NoTable(name)) => {
            return Err(bad(format!("{name} is not a table of this database: it may have been dropped or renamed; open the export again")).into());
        }
    };
    let part = part.ok_or_else(|| Failed::from(db_error(&DbError::Other("the dump's file was lost while it was written".into()))))?;
    // Picked tables: the ones written (a name picked twice, or a shadow table, writes one table).
    let tables = if picked.is_some() { dumped.tables } else { plan.items.unwrap_or(dumped.tables) };
    progress.items_done.store(tables, Ordering::Relaxed);
    let dest = blocking(move || part.finish()).await?.map_err(|e| part_failed(&plan.path, e))?;
    let warnings: Vec<Warning> = dumped.warnings.iter().map(warning).collect();
    Ok(json!({ "path": dest, "tables": tables, "bytes": dumped.bytes, "tool": null, "warnings": warnings }))
}

/// A dump's warning as the export's result lists it.
fn warning(w: &DumpWarning) -> Warning {
    match w {
        DumpWarning::ContentlessFullText { table } => Warning {
            code: WarningCode::ContentlessFullText,
            object: Some(table.clone()),
            message: format!("{table} is a contentless full-text table: the file creates it empty, as its rows cannot be read back."),
        },
    }
}
