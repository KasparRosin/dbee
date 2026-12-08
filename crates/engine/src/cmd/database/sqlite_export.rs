//! `database.export` on SQLite: a copy of the database file by SQLite's own `VACUUM INTO`
//! ([`Driver::copy_file`]), through a connection of the export's own that opens the file
//! read-only, into a [`PartFile`] moved onto the destination when the copy is whole: the file
//! there is replaced whole or not at all. The copy holds what is committed in the database. A
//! cancel interrupts it; a stopped or failed copy leaves no file.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_driver::transfer::Progress;
use dbee_driver::{Driver, PartFile};
use serde_json::json;

use super::export::{Plan, internal};
use crate::Json;
use crate::cmd::connection::db_error;
use crate::jobs::Stop;
use crate::transfers::{Failed, blocking, cancelled, part_failed};

/// Runs the export of `plan` through `driver`, SQLite's.
pub(super) async fn run(plan: Plan, driver: Arc<dyn Driver>, stop: &Arc<Stop>, progress: &Arc<Progress>) -> Result<Json, Failed> {
    let from = plan.config.file.clone().ok_or_else(|| Failed::from(internal("the connection names no file")))?;
    let (path, force, allowed) = (plan.path.clone(), plan.force, plan.allowed_dirs.clone());
    let part = blocking(move || PartFile::create(&path, force, allowed.as_deref())).await?.map_err(|e| part_failed(&plan.path, e))?;
    let asked = Arc::clone(stop);
    let copied = driver.copy_file(&from, part.part_path(), plan.allowed_dirs.as_deref(), Arc::new(move || asked.is_set())).await;
    // Dropped on the way out, the part file is removed.
    if stop.is_set() {
        return Err(cancelled().into());
    }
    copied.map_err(|e| Failed::from(db_error(&e)))?;
    // SQLite does not sync the copy: finishing syncs it through the part file's own handle.
    let dest = blocking(move || part.finish()).await?.map_err(|e| part_failed(&plan.path, e))?;
    let bytes = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    progress.bytes.store(bytes, Ordering::Relaxed);
    if let Some(tables) = plan.items {
        progress.items_done.store(tables, Ordering::Relaxed);
    }
    Ok(json!({ "path": dest, "tables": plan.items, "bytes": bytes, "tool": null, "warnings": [] }))
}
