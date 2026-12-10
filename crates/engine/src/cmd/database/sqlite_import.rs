//! `database.import` on SQLite into a new database file, by SQLite itself through its driver: a
//! SQLite database file is copied with `VACUUM INTO` ([`Driver::copy_file`]); the text of a `.sql`
//! file is run statement by statement, and what it made checked ([`Driver::run_file`]). The new
//! file is written as a [`PartFile`] beside its name and moved there only when the import
//! succeeded, so a failed or cancelled import leaves no file behind.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_config::DbKind;
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{Dangling, Driver, PartError, PartFile, Stopped};
use dbee_dump::inspect;
use serde_json::json;

use super::DatabaseError;
use super::import::rows_only;
use super::inspect::{fits, made_by, not_for, read_failed};
use crate::jobs::Stop;
use crate::transfers::{TransferError, Warning, WarningCode, Words, blocking, cancelled, db_failed, part_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

/// What the command decided, for the job.
pub(super) struct NewFile {
    pub connection: ConnectionId,
    /// The file imported: a SQLite database, or a `.sql` file.
    pub path: PathBuf,
    /// The database file the import makes.
    pub file: PathBuf,
}

/// The largest `.sql` file imported here: SQLite reads the text of one from memory.
const MAX_SQL: u64 = 1 << 30;

/// Starts the import job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: NewFile) -> Result<Outcome, EngineError> {
    s.browse(Which::Id(plan.connection))?;
    if plan.file == plan.path {
        return Err(super::bad("`file` is the dump itself; name a new database file"));
    }
    let driver = crate::cmd::connection::driver_for(&s.drivers, DbKind::Sqlite)?;
    let allowed = s.allowed_dirs.clone();
    let size = std::fs::metadata(&plan.path).map(|m| m.len()).ok();
    let (t, stop, progress) = super::import_started(plan.connection, None, plan.path.clone(), size);
    let work = move |_: crate::JobId| async move { run(plan, driver, allowed, &stop, &progress).await };
    let job = crate::transfers::start(s, "database.import", t, work, |_| {});
    Ok(Outcome::Started(job))
}

async fn run(
    plan: NewFile,
    driver: Arc<dyn Driver>,
    allowed: Option<Vec<PathBuf>>,
    stop: &Arc<Stop>,
    progress: &Arc<Progress>,
) -> Result<Json, EngineError> {
    // What SQLite keeps beside a database file: one already there is someone else's, which SQLite
    // might read as the new file's journal once the file has its name.
    if let Some(beside) = SIDE_FILES.iter().map(|suffix| side_file(&plan.file, suffix)).find(|f| std::fs::symlink_metadata(f).is_ok()) {
        let message = format!("dbee can't make {}: {} is already beside it.", plan.file.display(), beside.display());
        return Err(TransferError::File { path: beside, os: "the file exists".into() }.into_error(message));
    }
    let (file, dirs) = (plan.file.clone(), allowed.clone());
    let part = blocking(move || PartFile::create(&file, false, dirs.as_deref())).await?.map_err(|e| not_made(&plan.file, e))?;
    let dangling = match into_part(&plan, part.part_path(), driver.as_ref(), allowed.as_deref(), stop, progress).await {
        Ok(dangling) => dangling,
        Err(e) => {
            progress.set_step(Some(Step::Cleaning));
            let beside: Vec<PathBuf> = SIDE_FILES.iter().map(|suffix| side_file(part.part_path(), suffix)).collect();
            // Dropped, the part file is removed; what SQLite kept beside it is the import's too.
            drop(part);
            for name in beside {
                if let Err(e) = std::fs::remove_file(&name)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    log::warn!("a file beside a failed SQLite import's new file could not be removed: {}", e.kind());
                }
            }
            return Err(e);
        }
    };
    let file = blocking(move || part.finish()).await?.map_err(|e| not_made(&plan.file, e))?;
    progress.bytes.store(std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    let warnings: Vec<Warning> = dangling.iter().map(dangling_warning).collect();
    Ok(json!({ "database": Json::Null, "file": file, "path": plan.path, "warnings": warnings, "tool": Json::Null }))
}

/// Makes the new database in `part` from the file of `plan`: a copy of a SQLite database file, or
/// what the text of a `.sql` file makes, checked; the rows that reference nothing, if any.
async fn into_part(
    plan: &NewFile,
    part: &Path,
    driver: &dyn Driver,
    allowed: Option<&[PathBuf]>,
    stop: &Arc<Stop>,
    progress: &Arc<Progress>,
) -> Result<Option<Dangling>, EngineError> {
    let asked = Arc::clone(stop);
    let stopped: Stopped = Arc::new(move || asked.is_set());
    let path = plan.path.clone();
    let (database, compressed, size) = blocking(move || head_of(&path)).await?.map_err(|e| read_failed(plan.path.clone(), e.to_string()))?;
    if let Some(words) = refused(compressed, database, size) {
        return Err(refusal(words));
    }
    if database {
        let copied = driver.copy_file(&plan.path, part, allowed, stopped).await;
        return if stop.is_set() { Err(cancelled()) } else { copied.map(|()| None).map_err(|e| db_failed(&e)) };
    }
    let path = plan.path.clone();
    let (text, facts) = blocking(move || {
        let text = read_sql(&path)?;
        let facts = inspect::inspect_reader(text.as_bytes()).map_err(|os| read_failed(path, os))?;
        Ok::<_, EngineError>((text, facts))
    })
    .await??;
    if facts.empty {
        return Err(super::import::empty_file());
    }
    // Rows for tables the new file does not have: refused before SQLite runs any of it.
    if facts.data_only && matches!(facts.kind, inspect::Kind::SqliteSql | inspect::Kind::Sql) {
        return Err(rows_only(&facts));
    }
    if !fits(facts.kind, DbKind::Sqlite) {
        return Err(not_for(facts.kind, DbKind::Sqlite));
    }
    let ran = driver.run_file(part, text, allowed, Arc::clone(progress), stopped).await;
    if stop.is_set() {
        return Err(cancelled());
    }
    let ran = ran.map_err(|e| db_failed(&e))?;
    if ran.unfinished {
        return Err(DatabaseError::DumpIncomplete { made_by: made_by(&facts) }
            .into_error("The file ends inside a transaction it began (its COMMIT is missing), so it was cut short; nothing was imported."));
    }
    if let Some(why) = ran.damaged {
        return Err(bad_file(&plan.path, format!("the database it made does not pass SQLite's check ({why}), so nothing was imported")));
    }
    Ok(ran.dangling)
}

/// Whether the file at `path` starts as a SQLite database does, whether it is gzipped, and its
/// size.
fn head_of(path: &Path) -> std::io::Result<(bool, bool, u64)> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut head = Vec::new();
    file.take(inspect::SQLITE_HEADER.len() as u64).read_to_end(&mut head)?;
    Ok((head == inspect::SQLITE_HEADER[..], inspect::is_gzip(&head), size))
}

/// Why SQLite's import refuses a file before it reads what the file holds, as its why and what to
/// do: gzipped (`compressed`: SQLite runs a `.sql` file and copies a database file as they are,
/// and unpacks neither), or SQL text over [`MAX_SQL`] (`tooLarge`: it is read whole into memory).
/// The inspection for a SQLite connection says the same.
pub(super) fn refused(compressed: bool, database: bool, size: u64) -> Option<(Words, Words)> {
    if compressed {
        return Some((
            Words::new("compressed", "The file is compressed (gzip), and SQLite's import does not unpack it."),
            Words::new("unpackFirst", "Unpack it first, then import the unpacked file."),
        ));
    }
    (!database && size > MAX_SQL).then(|| {
        (
            Words::new("tooLarge", "The file is larger than 1 GiB, too large for dbee to import."),
            Words::new("useSqliteShell", "Run it with the sqlite3 shell."),
        )
    })
}

/// `dumpRefused` with [`refused`]'s words.
fn refusal((why, what): (Words, Words)) -> EngineError {
    let message = format!("{} {} Nothing was imported.", why.message, what.message);
    DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }.into_error(message)
}

/// The text of the `.sql` file at `path`, read whole into memory that is asked for without
/// aborting when there is too little, with room for one byte more; or why it cannot be imported
/// here: [`refused`] (a file changed since its head was read), a NUL in it, or not UTF-8.
fn read_sql(path: &Path) -> Result<String, EngineError> {
    let failed = |e: std::io::Error| read_failed(path.to_owned(), e.to_string());
    let file = std::fs::File::open(path).map_err(failed)?;
    let size = usize::try_from(file.metadata().map_err(failed)?.len().min(MAX_SQL)).unwrap_or(usize::MAX);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size.saturating_add(1)).map_err(|_| bad_file(path, "there is not enough memory to read it"))?;
    // A file that grew since is read no further than the limit allows.
    file.take(MAX_SQL.saturating_add(1)).read_to_end(&mut bytes).map_err(failed)?;
    if let Some(words) = refused(inspect::is_gzip(&bytes), false, u64::try_from(bytes.len()).unwrap_or(u64::MAX)) {
        return Err(refusal(words));
    }
    if let Some(at) = bytes.iter().position(|b| *b == 0) {
        return Err(bad_file(path, format!("it holds a NUL byte (byte {at}), which SQL text does not")));
    }
    String::from_utf8(bytes).map_err(|e| {
        bad_file(path, format!("it is not UTF-8 text (byte {} is not), and SQLite reads a .sql file as UTF-8", e.utf8_error().valid_up_to()))
    })
}

/// `badFile`: the file at `path` cannot be imported here, because `why`.
fn bad_file(path: &Path, why: impl Into<String>) -> EngineError {
    let why = why.into();
    let message = format!("dbee can't import {}: {why}.", path.display());
    TransferError::BadFile { path: path.to_owned(), row: None, line: None, message: why, cut: None }.into_error(message)
}

/// The error of making the new file `file`: one there already is a `file` error, as a taken name
/// is never replaced; the rest as an export's part file says them.
fn not_made(file: &Path, e: PartError) -> EngineError {
    match e {
        PartError::Exists(at) => {
            let message = format!("dbee can't make {}: a file is there already.", at.display());
            TransferError::File { path: at, os: "the file exists".into() }.into_error(message)
        }
        other => part_failed(file, other),
    }
}

/// The files SQLite keeps beside a database file, by the suffix of their names.
const SIDE_FILES: [&str; 3] = ["-journal", "-wal", "-shm"];

/// `file`'s name with `suffix` added.
fn side_file(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The `foreignKeyDamagedInFile` warning of rows of the new file that reference nothing through
/// their foreign keys: how many, and the first one's table and parent.
fn dangling_warning(d: &Dangling) -> Warning {
    Warning {
        code: WarningCode::ForeignKeyDamagedInFile,
        object: Some(format!("main.{}", d.table)),
        message: format!(
            "{} row(s) of the file's tables reference nothing through their foreign keys (first: {} \u{2192} {}); they were imported as \
             the file has them.",
            d.rows, d.table, d.parent
        ),
    }
}
