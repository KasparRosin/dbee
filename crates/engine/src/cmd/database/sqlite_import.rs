//! `database.import` on SQLite into a new database file: the dump's statements run through
//! dbee's own connection to the file ([`dbee_dump::exec`]), inside one `BEGIN IMMEDIATE`,
//! checked by the SQLite dump allowlist. The file is made empty first, under a name nothing
//! has, and removed again when the import fails or is cancelled, so a failed import leaves no
//! file behind.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_config::{ConnectionConfig, DbKind};
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{ApplyGate, Connection, Driver, Limits, Purpose, Target};
use dbee_dump::exec::{self, Exec, SqliteFilter};
use dbee_dump::inspect::{self, Inspected, Kind};
use dbee_sql::dumpfilter::trailer::Maker;
use serde_json::json;

use super::import::exec_failed;
use super::inspect::{mismatch, read_failed};
use super::{DatabaseError, MadeBy};
use crate::jobs::Stop;
use crate::transfers::{Started, TransferError, TransferFrom, TransferKind, Warning, WarningCode, Words, cancelled, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

/// What the command decided, for the job.
pub(super) struct NewFile {
    pub connection: ConnectionId,
    /// The dump.
    pub path: PathBuf,
    /// The database file the import makes.
    pub file: PathBuf,
}

/// Starts the import job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: NewFile) -> Result<Outcome, EngineError> {
    s.browse(Which::Id(plan.connection))?;
    if plan.file == plan.path {
        return Err(super::bad("`file` is the dump itself; name a new database file"));
    }
    let driver = crate::cmd::connection::driver_for(&s.drivers, DbKind::Sqlite)?;
    let allowed = s.allowed_dirs.clone();
    let size = std::fs::metadata(&plan.path).map(|m| m.len()).ok();
    let progress = Arc::new(Progress::new(None, size, None));
    let stop = Arc::new(Stop::default());
    let t = Started {
        kind: TransferKind::DatabaseImport,
        connection: plan.connection,
        from: TransferFrom::Database(None),
        file: Some(plan.path.clone()),
        stop: Arc::clone(&stop),
        progress: Arc::clone(&progress),
    };
    let work = move |_: crate::JobId| async move { run(plan, driver, allowed, &stop, &progress).await };
    let job = crate::transfers::start(s, "database.import", t, work, |_| {});
    Ok(Outcome::Started(job))
}

async fn run(plan: NewFile, driver: Arc<dyn Driver>, allowed: Option<Vec<PathBuf>>, stop: &Stop, progress: &Progress) -> Result<Json, EngineError> {
    let file = plan.path.clone();
    let read = match tokio::task::spawn_blocking(move || inspect::inspect(&file)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let facts = read.map_err(|os| read_failed(plan.path.clone(), os))?;
    let (maker, made_by) = check_file(&facts)?;
    // What SQLite keeps beside a database file: one already there is someone else's, which the
    // cleanup would remove and SQLite might read as the new file's journal.
    if let Some(beside) = SIDE_FILES.iter().map(|suffix| side_file(&plan.file, suffix)).find(|f| std::fs::symlink_metadata(f).is_ok()) {
        let message = format!("dbee can't make {}: {} is already beside it.", plan.file.display(), beside.display());
        return Err(TransferError::File { path: beside, os: "the file exists".into() }.into_error(message));
    }
    // Made here, empty, so a file that appeared since the command was given is never written to,
    // nor removed by the cleanup.
    if let Err(e) = OpenOptions::new().write(true).create_new(true).open(&plan.file) {
        let message = format!("dbee can't make {}: {e}.", plan.file.display());
        return Err(TransferError::File { path: plan.file.clone(), os: e.to_string() }.into_error(message));
    }
    let ran = into_file(&plan, maker, made_by, driver, allowed, stop, progress).await;
    if ran.is_err() {
        progress.set_step(Some(Step::Cleaning));
        remove(&plan.file);
    }
    ran
}

/// The files SQLite keeps beside a database file, by the suffix of their names.
const SIDE_FILES: [&str; 3] = ["-journal", "-wal", "-shm"];

/// `file`'s name with `suffix` added.
fn side_file(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Removes the new database file and what SQLite kept beside it (none was there before the
/// import started).
fn remove(file: &Path) {
    for name in std::iter::once(file.to_path_buf()).chain(SIDE_FILES.iter().map(|suffix| side_file(file, suffix))) {
        match std::fs::remove_file(&name) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("the new file of a failed SQLite import could not be removed: {}", e.kind()),
        }
    }
}

/// The trailer the file must end with and the tool that made it, or why it cannot be imported
/// into SQLite.
pub(super) fn check_file(facts: &Inspected) -> Result<(Maker, MadeBy), EngineError> {
    let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
    if facts.data_only && matches!(facts.kind, Kind::SqliteSql | Kind::Sql) {
        return Err(super::import::rows_only(facts));
    }
    match facts.kind {
        Kind::SqliteSql => {}
        Kind::Sql => {
            let why = Words::new("unknownMaker", "No known tool made this file, so dbee cannot tell whether it is complete.");
            let what = Words::new("useDumpTool", "Export the database again with dbee or the sqlite3 shell's .dump.");
            return Err(DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
                .into_error("No known tool made this file; nothing was imported."));
        }
        other => {
            let (why, _) = mismatch(other, DbKind::Sqlite);
            let file_kind = super::inspect::dump_kind(other);
            return Err(DatabaseError::DumpMismatch { file_kind, connection_kind: "sqlite".into() }.into_error(why.message));
        }
    }
    let Some(maker) = facts.maker().filter(|_| facts.complete == Some(true)) else {
        return Err(
            DatabaseError::DumpIncomplete { made_by }.into_error("The file ends early: it has no end mark, so it was cut; nothing was imported.")
        );
    };
    Ok((maker, made_by))
}

async fn into_file(
    plan: &NewFile,
    maker: Maker,
    made_by: MadeBy,
    driver: Arc<dyn Driver>,
    allowed: Option<Vec<PathBuf>>,
    stop: &Stop,
    progress: &Progress,
) -> Result<Json, EngineError> {
    let config = ConnectionConfig { name: "import".into(), kind: DbKind::Sqlite, file: Some(plan.file.clone()), ..ConnectionConfig::default() };
    let target =
        Target { config: &config, password: None, tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: allowed.as_deref() };
    if stop.is_set() {
        return Err(cancelled());
    }
    let conn = driver.connect(target).await.map_err(|e| db_failed(&e))?;
    // A dump turns the foreign-key check off (`PRAGMA foreign_keys=OFF`, which the allowlist
    // takes as framing): its rows go in as the database had them, those that reference nothing
    // among them, as the `sqlite3` shell loads them. Outside a transaction, before the run's.
    if let Err(e) = conn.import_statement(b"PRAGMA foreign_keys = OFF").await {
        conn.close().await;
        return Err(db_failed(&e));
    }
    let mut filter = SqliteFilter;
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
            conn.close().await;
            return Err(exec_failed(e, &plan.path, made_by));
        }
    };
    progress.bytes.store(std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    let warnings: Vec<Warning> = dangling(conn.as_ref()).await.into_iter().collect();
    Ok(json!({
        "into": "new",
        "database": Json::Null,
        "file": plan.file,
        "path": plan.path,
        "statements": done.statements,
        "rows": done.rows,
        "warnings": warnings,
        "tool": Json::Null,
        "replaced": Json::Null,
    }))
}

/// The `foreignKeyDamagedInFile` warning of the new file when rows of it reference nothing
/// through their foreign keys: how many, and the first one's table and parent; or, when SQLite
/// cannot check them, that they could not be checked. `None` when every row references
/// something (the import is done either way).
async fn dangling(conn: &dyn Connection) -> Option<Warning> {
    let limits = Limits { max_rows: 1, max_bytes: 64 * 1024 };
    let sql = "SELECT count(*), (SELECT \"table\" FROM pragma_foreign_key_check LIMIT 1), \
               (SELECT parent FROM pragma_foreign_key_check LIMIT 1) FROM pragma_foreign_key_check";
    let r = match conn.run_untyped(sql, limits).await {
        Ok(r) => r,
        // SQLite cannot check a foreign key whose parent columns are neither its primary key nor
        // unique ("foreign key mismatch"): every write to its table fails until the schema is fixed.
        Err(e) => {
            return Some(Warning {
                code: WarningCode::ForeignKeyDamagedInFile,
                object: None,
                message: format!(
                    "The new file's foreign keys could not be checked ({e}); a foreign key whose parent columns are neither a primary key nor unique stops every write to its table until the schema is fixed."
                ),
            });
        }
    };
    let mut row = r.rows.into_iter().next()?.into_iter();
    let count = row.next().flatten().filter(|n| n != "0")?;
    let (table, parent) = (row.next().flatten().unwrap_or_default(), row.next().flatten().unwrap_or_default());
    Some(Warning {
        code: WarningCode::ForeignKeyDamagedInFile,
        object: Some(format!("main.{table}")),
        message: format!(
            "{count} row(s) of the file's tables reference nothing through their foreign keys (first: {table} \u{2192} {parent}); \
             they were imported as the file has them."
        ),
    })
}
