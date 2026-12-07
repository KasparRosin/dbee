//! `database.import` into a new PostgreSQL database: the file's statements run through dbee's own
//! connection to the database it made ([`dbee_dump::exec`]), inside one transaction, checked by
//! the PostgreSQL dump allowlist. No client tool runs for a plain file. An archive is written as
//! SQL by `pg_restore -f -`, which reads the file and never connects; its output goes through the
//! same executor and allowlist as a plain file, and a `pg_restore` that fails has what it wrote
//! rolled back. The new database is made first, from a connection of dbee's own to the server's
//! current database, and dropped again when the import fails or is cancelled, so a failed import
//! leaves nothing behind.

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use dbee_config::DbKind;
use dbee_config::SslMode;
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{ApplyGate, Connection, DbError, Purpose, QUERY_LIMITS};
use dbee_dump::command::ToolCommand;
use dbee_dump::exec::{self, Exec, ExecError, PostgresFilter};
use dbee_dump::inspect::{self, Inspected, Kind};
use dbee_dump::pick::Picked;
use dbee_dump::run::{self as tool_run, Canceller, Cause, Ended, Running};
use dbee_dump::secrets::RunDir;
use dbee_dump::tls::Via;
use dbee_dump::tools::{ArchiveFormat, Found, Need, search};
use dbee_sql::dumpfilter::postgres::Target as PgTarget;
use dbee_sql::dumpfilter::trailer::Maker;
use dbee_sql::splitter::SplitError;
use serde_json::json;

use super::inspect::{mismatch, read_failed};
use super::{DatabaseError, MadeBy, tools};
use crate::jobs::Stop;
use crate::transfers::Failed;
use crate::transfers::side::SideConnect;
use crate::transfers::{ServerError, Started, TransferFrom, TransferKind, Warning, WarningCode, Words, cancelled, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session};

/// What the command decided, for the job.
pub(super) struct NewDatabase {
    pub connection: ConnectionId,
    pub path: PathBuf,
    pub name: String,
    pub keep_owners: bool,
    /// Where `pg_restore` is looked for, for an archive; `None` when the connection is gone.
    pub restore: Option<Restore>,
    /// The tables picked from an archive; `None`: all of it.
    pub tables: Option<Vec<dbee_core::TableRef>>,
}

/// The search for the `pg_restore` an archive needs, taken on the command's turn.
pub(super) struct Restore {
    pub ask: tools::Ask,
    /// The folder the run's own folder is made in.
    pub run_base: PathBuf,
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
    // An archive's bytes are not what the run reads (`pg_restore`'s output is): no total.
    let size = std::fs::metadata(&plan.path).ok().filter(|_| !is_archive(&plan.path)).map(|m| m.len());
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

/// Whether the file at `path` starts as a PostgreSQL custom-format archive does.
fn is_archive(path: &std::path::Path) -> bool {
    let mut head = [0u8; 5];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"PGDMP"
}

async fn run(plan: NewDatabase, control: SideConnect, target: SideConnect, stop: &Stop, progress: &Progress) -> Result<Json, Failed> {
    let facts = inspected(&plan.path, stop).await?;
    let maker = check_file(&facts)?;
    let picked = match &plan.tables {
        Some(tables) => Some(or_stopped(pick(&plan.path, facts.kind, tables), stop).await?),
        None => None,
    };
    let restore = match (facts.kind, &plan.restore) {
        (Kind::PgArchive, Some(r)) => Some(restore_tool(r, &facts, stop).await?),
        (Kind::PgArchive, None) => return Err(super::bad("no open connection to search pg_restore for").into()),
        _ => None,
    };
    if restore.is_none() {
        // The verdicts that refuse do not depend on the target's schemas or settings: none is
        // read, and nothing is made before the file has been checked.
        let keep_owners = plan.keep_owners;
        let has_drops = facts.has_drops;
        let check = move |path: &std::path::Path, quit: &AtomicBool| {
            let target = PgTarget { keep_owners, file_has_drops: has_drops, schemas: &[], settings: None, rows: None };
            exec::first_refused(path, dbee_sql::Dialect::Postgres, &mut PostgresFilter(target), quit)
        };
        refused_before(&plan.path, check, stop).await.map_err(|e| exec_failed(e, &plan.path, MadeBy { tool: "pg_dump".into(), version: None }))?;
    }
    let control = control.open(Purpose::Browse, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    // From `template0`, as a restore wants: `template1` may hold objects and settings of its own.
    let made = format!("CREATE DATABASE {} TEMPLATE template0", quoted(&plan.name));
    control.run_untyped(&made, QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let ran = into_new(&plan, &facts, maker, restore, picked.as_ref(), target, stop, progress).await;
    match ran {
        Ok(done) => Ok(done),
        Err(e) if !drops_new(&e) => Err(e),
        Err(mut e) => {
            progress.set_step(Some(Step::Cleaning));
            // The import's own connection is ended by now; a session still on the database
            // (none of dbee's) is ended by the drop.
            let drop = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", quoted(&plan.name));
            if let Err(d) = control.run_untyped(&drop, QUERY_LIMITS).await {
                log::warn!("the new database of a failed import could not be dropped: {}", d.code());
                left_behind(&mut e, &plan.name);
            }
            Err(e)
        }
    }
}

/// Names in `e` the new database `name` that a failed import could not drop: `leftDatabase` in
/// its data, and a sentence saying so after its message.
fn left_behind(e: &mut Failed, name: &str) {
    if let EngineError::Db { message, data, .. } = &mut e.0.0 {
        message.push_str(&format!(" The new database {name} could not be dropped afterwards: drop it yourself."));
        if let Some(m) = data.as_object_mut() {
            m.insert("leftDatabase".into(), json!(name));
        } else {
            *data = json!({ "leftDatabase": name });
        }
    }
}

/// The refusal of a file that holds rows only (INSERT or COPY, no table) for an import into a new
/// database or file: the new one has none of the tables the rows go into.
pub(super) fn rows_only(facts: &Inspected) -> EngineError {
    let made = if facts.tool.as_ref().is_some_and(|(t, _)| t == "dbee") { "rows dbee exported" } else { "rows only" };
    let why =
        Words::new("rowsOnly", format!("This file holds {made}: it makes no tables, so it loads only into a database that already has its tables."));
    let what = Words::new(
        "importIntoItsTables",
        "Import it into the database that has these tables, or export the whole database with Export Database… to make a new one.",
    );
    DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
        .into_error("This file holds rows only, and a new database has no tables for them; nothing was imported.")
}

/// The trailer a file must end with, or why it cannot be imported into PostgreSQL.
fn check_file(facts: &Inspected) -> Result<Maker, EngineError> {
    if facts.data_only && matches!(facts.kind, Kind::PgSql | Kind::Sql) {
        return Err(rows_only(facts));
    }
    match facts.kind {
        Kind::PgSql => {}
        // `pg_restore` writes it as pg_dump writes a plain file, with its trailer: the run
        // checks that at the end of what it read.
        Kind::PgArchive => return Ok(Maker::PgDump),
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

/// `ask` as the search for the `pg_restore` that reads an archive of `format`: it never connects,
/// so no TLS rule applies to it.
pub(super) fn restore_ask(ask: &tools::Ask, format: Option<ArchiveFormat>) -> tools::Ask {
    let mut ask = ask.clone();
    ask.need = Need::PgImport { archive: format.unwrap_or(ArchiveFormat { major: 1, minor: 16 }) };
    ask.mode = SslMode::Disable;
    ask.ca = None;
    ask.browse_tls = false;
    ask.via = Via::Direct;
    ask
}

/// The `pg_restore` that reads `facts`' archive format, in a run folder of its own.
pub(super) async fn restore_tool(r: &Restore, facts: &Inspected, stop: &Stop) -> Result<(RunDir, Found), EngineError> {
    let ask = restore_ask(&r.ask, facts.archive_format);
    let base = r.run_base.clone();
    let looking = tokio::task::spawn_blocking(move || {
        let run = RunDir::create(&base);
        if let Ok(run) = &run {
            run.sweep_others();
        }
        (run, tools::look(&search(&ask.env, ask.family), &ask))
    });
    // A search may take minutes (every candidate is run): a cancel does not wait for it.
    let (run, looked) = tokio::select! {
        done = looking => done.map_err(|e| super::bad(e.to_string()))?,
        () = stop.stopped() => return Err(cancelled()),
    };
    let run = run.map_err(|e| super::bad(format!("dbee's run folder could not be made: {e}")))?;
    let Some(tool) = looked.tool else {
        let state = looked.state;
        return Err(match state.refusal.clone() {
            Some(refusal) => {
                let message = refusal.why.message.clone();
                DatabaseError::ToolRefused(refusal).into_error(message)
            }
            None => {
                let message = tools::missing_message(&state.needs, "import this file");
                DatabaseError::ToolMissing(Box::new(state)).into_error(message)
            }
        });
    };
    Ok((run, tool))
}

/// `pg_restore`'s output: its end is reported only once the tool has ended, and as an error when
/// it failed, so the executor never commits the output of a failed run. The tool's end is kept
/// for the error the import answers.
pub(super) struct RestoreOut {
    out: std::process::ChildStdout,
    running: Option<Running>,
    ended: Arc<Mutex<Option<Ended>>>,
}

impl Read for RestoreOut {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.out.read(buf)?;
        if n > 0 || buf.is_empty() {
            return Ok(n);
        }
        let Some(running) = self.running.take() else { return Ok(0) };
        let ended = running.wait().map_err(|e| std::io::Error::other(e.to_string()))?;
        let failed = !ended.success();
        let first = ended.first_line();
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) = Some(ended);
        if failed {
            return Err(std::io::Error::other(if first.is_empty() { "pg_restore failed".to_owned() } else { first }));
        }
        Ok(0)
    }
}

/// A `pg_restore` writing an archive as SQL on its output.
pub(super) struct Restoring {
    pub out: RestoreOut,
    pub canceller: Canceller,
    /// The tool's end, once its output has been read to it.
    pub ended: Arc<Mutex<Option<Ended>>>,
    /// The command as the error of a failed run shows it.
    pub shown: String,
}

/// The file at `path` as [`inspect::inspect`] reads it, on a blocking thread: a cancel ends the
/// wait at once and the reading at its next piece.
pub(super) async fn inspected(path: &std::path::Path, stop: &Stop) -> Result<Inspected, Failed> {
    let quit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (file, reader_quit) = (path.to_owned(), Arc::clone(&quit));
    let read = tokio::task::spawn_blocking(move || inspect::inspect_until(&file, &reader_quit));
    let read = tokio::select! {
        read = read => match read {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        },
        () = stop.stopped() => {
            quit.store(true, Ordering::Relaxed);
            return Err(cancelled().into());
        }
    };
    read.map_err(|os| Failed::from(read_failed(path.to_owned(), os)))
}

/// `work`'s outcome, or `cancelled` as soon as `stop` is set (what `work` runs on a blocking
/// thread then ends on its own).
pub(super) async fn or_stopped<T>(work: impl std::future::Future<Output = Result<T, EngineError>>, stop: &Stop) -> Result<T, Failed> {
    tokio::select! {
        r = work => r.map_err(Failed::from),
        () = stop.stopped() => Err(cancelled().into()),
    }
}

/// `check` of the plain file at `path` ([`exec::first_refused`]) on a blocking thread, before
/// anything of the file runs: the first statement the allowlist refuses, so that a refusal near
/// the file's end comes before its rows load. A cancel ends it at once.
pub(super) async fn refused_before<F>(path: &std::path::Path, check: F, stop: &Stop) -> Result<(), ExecError>
where
    F: FnOnce(&std::path::Path, &AtomicBool) -> Result<(), ExecError> + Send + 'static,
{
    let quit = Arc::new(AtomicBool::new(false));
    let (file, reader_quit) = (path.to_owned(), Arc::clone(&quit));
    let checked = tokio::task::spawn_blocking(move || check(&file, &reader_quit));
    tokio::select! {
        // A check that ended without its answer leaves the file to the run.
        r = checked => r.unwrap_or(Ok(())),
        () = stop.stopped() => {
            quit.store(true, Ordering::Relaxed);
            Err(ExecError::Cancelled)
        }
    }
}

/// The `--use-list` for `tables` of the archive at `path`, or why they cannot be picked from it:
/// the file is not an archive, its table of contents cannot be read, or a table cannot be placed
/// (each named).
pub(super) async fn pick(path: &std::path::Path, kind: Kind, tables: &[dbee_core::TableRef]) -> Result<Picked, EngineError> {
    if kind != Kind::PgArchive {
        return Err(super::bad("tables are picked only from a PostgreSQL archive: import the whole file, or export an archive"));
    }
    if tables.is_empty() || tables.len() > dbee_dump::pick::PICKED_MAX {
        return Err(super::bad(format!("`tables` must name 1 to {} tables", dbee_dump::pick::PICKED_MAX)));
    }
    let file = path.to_owned();
    let toc = match tokio::task::spawn_blocking(move || inspect::toc(&file)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let Some(toc) = toc.map_err(|os| read_failed(path.to_owned(), os))? else {
        let why = Words::new("listingUnread", "dbee cannot read this archive's table of contents, so tables cannot be picked from it.");
        let what = Words::new("importWhole", "Import the whole archive, or export the tables again with Export Database….");
        return Err(DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
            .into_error("dbee cannot read this archive's table of contents, so tables cannot be picked from it; nothing was imported."));
    };
    let wanted: Vec<(String, String)> = tables.iter().map(|t| (t.schema.clone(), t.name.clone())).collect();
    // Off the async workers: a table of contents may hold hundreds of thousands of entries.
    let picked = tokio::task::spawn_blocking(move || dbee_dump::pick::use_list(&toc, &wanted))
        .await
        .map_err(|e| EngineError::Internal { id: "database.import".into(), msg: e.to_string() })?;
    picked.map_err(|unplaced| {
        let first = unplaced.first().map(|u| format!("{}.{}", u.schema, u.name));
        let whys: Vec<&str> = unplaced.iter().take(10).map(|u| u.why.as_str()).collect();
        let more = unplaced.len().saturating_sub(10);
        let tail = if more > 0 { format!(" (and {more} more)") } else { String::new() };
        let said = format!("{}{tail}", whys.join("; "));
        let why = Words::new("cannotPlace", format!("{said}."));
        let what = Words::new("pickWhatTheyNeed", "Pick the tables they need too, or import the whole archive.");
        DatabaseError::DumpRefused { why, object: first, statement: None, line: None, what_to_do: what }
            .into_error(format!("{said}; nothing was imported."))
    })
}

/// Starts `found`'s `pg_restore` in `run` on the archive at `path` with `args` before `-f -`,
/// and `--use-list` of `picked` (written into `run`) when tables are picked. The archive is named
/// by its absolute path, which no option starts like.
pub(super) fn restore_start(
    run: &RunDir,
    found: &Found,
    path: &std::path::Path,
    args: &[&str],
    picked: Option<&Picked>,
) -> Result<Restoring, EngineError> {
    if !path.is_absolute() {
        return Err(super::bad("the archive must be named by an absolute path"));
    }
    // The file the search checked, not the name it was found by: a link re-pointed since cannot
    // change what runs.
    let program = found.restore_program().ok_or_else(|| super::bad("the PostgreSQL set has no pg_restore"))?;
    let mut cmd = ToolCommand::new(program, run);
    for a in args {
        cmd.flag(a);
    }
    if let Some(p) = picked {
        let name = format!("picked-{}.list", RESTORE_LISTS.fetch_add(1, Ordering::Relaxed));
        let list = run.write_list(&name, &p.list).map_err(|e| super::bad(format!("the list of picked tables could not be written: {e}")))?;
        cmd.option("--use-list", list).map_err(|e| super::bad(e.to_string()))?;
    }
    cmd.option("--file", "-").map_err(|e| super::bad(e.to_string()))?;
    cmd.args.push(path.as_os_str().to_owned());
    let shown = cmd.shown();
    let mut running = tool_run::start(cmd, tool_run::Limits::default(), None).map_err(|e| super::bad(e.to_string()))?;
    let out = running.take_stdout().ok_or_else(|| super::bad("pg_restore's output could not be read"))?;
    let canceller = running.canceller();
    let ended = Arc::new(Mutex::new(None));
    Ok(Restoring { out: RestoreOut { out, running: Some(running), ended: Arc::clone(&ended) }, canceller, ended, shown })
}

/// Numbers the `--use-list` files of one process, so that a run folder never holds two of a name.
static RESTORE_LISTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `toolFailed` when the `pg_restore` whose end `ended` keeps failed.
pub(super) fn restore_failed(ended: &Mutex<Option<Ended>>, shown: &str) -> Option<Failed> {
    let ended = ended.lock().unwrap_or_else(PoisonError::into_inner).take().filter(|e| !e.success())?;
    Some(super::export::tool_failed(&ended, shown.to_owned()))
}

/// The failure of a run whose SQL `pg_restore` wrote (`ended`, the tool's end; `None` for a file
/// read directly). The tool's failure answers only when the run stopped on the tool's output
/// itself (its error, its early end): a refusal, the server's error or the connection's is the
/// answer even when the tool, ended at once after it, has died since; `otherwise` answers it.
pub(super) fn piped_failed(e: ExecError, ended: Option<&Mutex<Option<Ended>>>, shown: &str, otherwise: impl FnOnce(ExecError) -> Failed) -> Failed {
    if matches!(e, ExecError::Read(_) | ExecError::Incomplete)
        && let Some(failed) = ended.and_then(|ended| restore_failed(ended, shown))
    {
        return failed;
    }
    otherwise(e)
}

#[allow(clippy::too_many_arguments)]
async fn into_new(
    plan: &NewDatabase,
    facts: &Inspected,
    maker: Maker,
    restore: Option<(RunDir, Found)>,
    picked: Option<&Picked>,
    target: SideConnect,
    stop: &Stop,
    progress: &Progress,
) -> Result<Json, Failed> {
    // `pg_restore -f - <archive>`: the archive's SQL on its output; the file is named by its
    // absolute path, which no option starts like.
    let mut tool = None;
    if let Some((run, found)) = &restore {
        let r = restore_start(run, found, &plan.path, &[], picked)?;
        tool = Some((r.out, r.canceller, r.ended, r.shown));
    }
    let conn = target.open(Purpose::Transfer, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let schemas = column(conn.as_ref(), "SELECT nspname FROM pg_catalog.pg_namespace").await?;
    let settings = column(conn.as_ref(), "SELECT name FROM pg_catalog.pg_settings").await?;
    let mut filter = PostgresFilter(PgTarget {
        keep_owners: plan.keep_owners,
        file_has_drops: facts.has_drops,
        schemas: &schemas,
        settings: Some(&settings),
        rows: None,
    });
    let gate = ApplyGate::default();
    let x = Exec { conn: conn.as_ref(), file: &plan.path, maker, filter: &mut filter, progress, gate: &gate };
    let (piped, canceller, ended, shown) = match tool {
        Some((out, canceller, ended, shown)) => (Some(Box::new(out) as Box<dyn Read + Send>), Some(canceller), Some(ended), shown),
        None => (None, None, None, String::new()),
    };
    let mut running = std::pin::pin!(async move {
        match piped {
            Some(out) => exec::run_piped(x, out).await,
            None => exec::run(x).await,
        }
    });
    let ran = tokio::select! {
        biased;
        ran = &mut running => ran,
        () = stop.stopped() => {
            if let Some(c) = &canceller {
                c.cancel();
            }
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
            if let Some(c) = &canceller {
                c.cancel();
            }
            // A cancel kills the tool, which then ends the output early or fails: that is the
            // cancel, not the file or the tool failing. A cancel that came once COMMIT was on its
            // way did not stop it: the failure is the COMMIT's own. A COMMIT whose answer was lost
            // is not a cancel either.
            if stop.is_set() && !gate.committing() && !matches!(e, ExecError::CommitUnknown(_)) {
                return Err(cancelled().into());
            }
            return Err(piped_failed(e, ended.as_deref(), &shown, |e| run_failed(e, &plan.path, &plan.name)));
        }
    };
    if restore.is_none() {
        progress.bytes.store(std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    }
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
        "tool": restore.as_ref().map(|(_, f)| super::ToolChosen { tool: "pg_restore".into(), path: f.path_of("pg_restore").display().to_string(), ..tools::chosen_of(f) }),
        "replaced": Json::Null,
        "picked": picked.map(picked_json),
        "pickLeftOut": picked.map(left_out_json),
    }))
}

/// What a pick leaves out of a new database because it also needs a table or view that is not
/// picked: `{count, listed: [{kind, schema, name, why}]}`, `name` as the archive names it (one
/// on a table as `<table> <name>`).
pub(super) fn left_out_json(p: &Picked) -> Json {
    let kind = |desc: &str| match desc {
        "FK CONSTRAINT" => "foreign key".to_owned(),
        other => other.to_lowercase(),
    };
    let listed: Vec<Json> = p.left_out.iter().map(|u| json!({ "kind": kind(&u.desc), "schema": u.schema, "name": u.name, "why": u.why })).collect();
    json!({ "count": p.left_out_count, "listed": listed })
}

/// The tables a pick restores, as the answer names them.
pub(super) fn picked_json(p: &Picked) -> Json {
    Json::Array(p.tables.iter().map(|(schema, table)| json!({ "schema": schema, "table": table })).collect())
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
                | SplitError::TooManyNames { line }
                | SplitError::TooManyTokens { line, .. } => Some(*line),
                SplitError::Finished => None,
            };
            let why = Words::new("cannotSplit", format!("{e}."));
            let what = match e {
                SplitError::TooManyTokens { .. } => Words::new(
                    "shorterStatements",
                    "Write the dump again with shorter statements (mysqldump: a smaller --net-buffer-length; pg_dump: a smaller --rows-per-insert) and import it again.",
                ),
                _ => Words::new("checkFile", "Check that the file is the whole dump, as its tool wrote it."),
            };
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
            let what = match r.known {
                Some(Cause::DefinerNotAllowed) => {
                    " The file names another account than yours as a DEFINER=, which only an account allowed to set it (SET_USER_ID or SUPER) may do: import the file as such an account, or remove its DEFINER= clauses."
                }
                _ => "",
            };
            DatabaseError::Server(r).into_error(format!("{message}; nothing was imported.{what}"))
        }
        ExecError::Charset { .. } => {
            let why = Words::new("notAllowed", format!("{message}."));
            let what = Words::new("removeStatement", "Remove that statement from the file and import it again.");
            DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }.into_error(message)
        }
        ExecError::Db { error, .. } => db_failed(&error),
        ExecError::Cancelled => cancelled(),
        ExecError::Changed => {
            let why = "The file changed on disk while it was imported, so the replace would not commit what was confirmed: inspect the file again and confirm what it shows";
            (*super::replace::refused(Vec::new(), "changedSinceInspected", why.to_owned()).0).0
        }
        ExecError::CommitUnknown(error) => {
            db_failed(&DbError::Other(format!("the connection failed during COMMIT, so whether the import committed is unknown: {error}")))
        }
    }
}

/// The failure `e` of the run into the new database `name`, as the import answers it. When the
/// answer to its COMMIT was lost, the import may have committed whole: the database is kept and
/// named in `data.leftDatabase`, and the message says so.
fn run_failed(e: ExecError, path: &std::path::Path, name: &str) -> Failed {
    let unknown = matches!(e, ExecError::CommitUnknown(_));
    let mut failed: Failed = exec_failed(e, path, MadeBy { tool: "pg_dump".into(), version: None }).into();
    if unknown && let EngineError::Db { message, data, .. } = &mut failed.0.0 {
        let before = message.trim_end_matches('.').to_owned();
        *message = format!("{before}. The new database {name} was kept, as it may hold the whole import: look at it, then use it or drop it.");
        if !data.is_object() {
            *data = json!({});
        }
        if let Some(o) = data.as_object_mut() {
            o.insert("leftDatabase".into(), json!(name));
        }
    }
    failed
}

/// Whether the new database of the failed import is dropped: not when the failure names it as
/// left on the server.
fn drops_new(failed: &Failed) -> bool {
    failed.0.0.data().get("leftDatabase").is_none()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dbee_dump::run::Exit;

    use super::*;

    /// A `pg_restore` that a signal ended.
    fn killed() -> Mutex<Option<Ended>> {
        Mutex::new(Some(Ended {
            tool: "pg_restore".into(),
            exit: Exit::Signal(9),
            lines: Vec::new(),
            dropped: 0,
            cancelled: true,
            elapsed: Duration::from_millis(5),
        }))
    }

    fn code(e: ExecError, ended: Option<&Mutex<Option<Ended>>>) -> &'static str {
        piped_failed(e, ended, "pg_restore -f - a.dump", |e| exec_failed(e, std::path::Path::new("/a.dump"), MadeBy::default()).into()).0.0.code()
    }

    /// dbee's refusal of a statement answers though the tool, ended after it, has died by then;
    /// the tool's death answers when the run stopped on reading its output.
    #[test]
    fn dbees_verdict_wins_over_the_death_of_the_tool_it_ended() {
        let refused = || ExecError::Refused { why: "names an object the first run did not".into(), line: 7, statement: "DROP TABLE keep.k".into() };
        assert_eq!(code(refused(), Some(&killed())), "dumpRefused");
        assert_eq!(code(refused(), None), "dumpRefused");
        assert_eq!(code(ExecError::Read("pg_restore failed".into()), Some(&killed())), "toolFailed");
        assert_eq!(code(ExecError::Incomplete, Some(&killed())), "toolFailed");
        assert_eq!(code(ExecError::Read("pg_restore failed".into()), Some(&Mutex::new(None))), "file");
    }

    /// A COMMIT whose answer was lost may have committed the whole import: the new database is
    /// kept and named, not dropped. Any other failure drops it.
    #[test]
    fn an_unanswered_commit_keeps_the_new_database_and_names_it() {
        let path = std::path::Path::new("/dumps/d.sql");
        let f = run_failed(ExecError::CommitUnknown(DbError::Other("connection reset".into())), path, "m4_new");
        assert!(!drops_new(&f));
        let e = &f.0.0;
        assert!(e.to_string().contains("The new database m4_new was kept"), "{e}");
        assert!(!e.to_string().contains("nothing was imported"), "{e}");
        assert_eq!(e.data()["leftDatabase"], "m4_new");
        assert!(drops_new(&run_failed(ExecError::Cancelled, path, "m4_new")));
        // The tool, killed once the COMMIT went out, does not answer for the lost COMMIT.
        let lost =
            piped_failed(ExecError::CommitUnknown(DbError::Other("connection reset".into())), Some(&killed()), "pg_restore -f - a.dump", |e| {
                run_failed(e, path, "m4_new")
            });
        assert_ne!(lost.0.0.code(), "toolFailed");
        assert_eq!(lost.0.0.data()["leftDatabase"], "m4_new");
        assert!(!drops_new(&lost));
    }
}
