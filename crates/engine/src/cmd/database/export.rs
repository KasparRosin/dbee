//! `database.export` on Postgres: the server's own `pg_dump`, through the
//! connection's SSH tunnel by a loopback forward, writing to its standard output, which the job
//! copies into a [`PartFile`].
//!
//! The command checks what it can at once (the target of an isolated run, the destination); the
//! job finds the tool, decides its TLS, writes the password file, opens the forward, starts the
//! tool and copies its output. A cancel ends the tool's backend from a control connection of dbee's
//! own (by `application_name` and login), then the tool. Whatever ends the job, the forward
//! closes, the password file goes and no part file stays.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dbee_config::ConnectionConfig;
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{Connection, DbError, Limits, PartError, PartFile, Purpose, TlsState};
use dbee_dump::command::ToolCommand;
use dbee_dump::command::pg::{PgTarget, connect, forward_accepts};
use dbee_dump::export::{Format, PgExport, What, application_name, pg_cancel_sql, pg_dump_args, pg_progress_table};
use dbee_dump::run::{self, Ended};
use dbee_dump::secrets::{RunDir, SecretError};
use dbee_dump::tls::{TlsInput, ToolTls, Via, tls_plan};
use dbee_dump::tools::{ToolFamily, Version, search};
use dbee_ssh::Tunnel;
use serde_json::json;

use super::{DatabaseError, Refusal, ToolFailed, tools};
use crate::cmd::connection::db_error;
use crate::jobs::Stop;
use crate::transfers::side::{SideError, open_side_connection};
use crate::transfers::{Transfer, TransferFrom, TransferKind, Words, cancelled, file_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session};

/// How long a cancel waits for its control connection and its two statements.
const CANCEL_LIMIT: Duration = Duration::from_secs(10);

/// What the command decided, for the job.
pub(super) struct Plan {
    pub connection: ConnectionId,
    pub config: ConnectionConfig,
    /// The database to dump: the param's, else the connection's.
    pub database: String,
    pub password: String,
    pub tunnel: Option<Arc<Tunnel>>,
    pub server: Version,
    pub browse_tls: bool,
    /// The tool search, as `database.findTools` makes it.
    pub ask: super::tools::Ask,
    pub export: PgExport,
    pub path: PathBuf,
    pub force: bool,
    pub allowed_dirs: Option<Vec<PathBuf>>,
    /// The tables whose rows will be read, when known (progress's `itemsTotal`).
    pub items: Option<u64>,
}

/// The server's version from Postgres's `server_version_num` (`180001` is 18.1, `90624` 9.6.24).
pub(super) fn pg_version(num: u32) -> Version {
    if num >= 100_000 {
        Version { major: num / 10_000, minor: num % 10_000, patch: 0 }
    } else {
        Version { major: num / 10_000, minor: num / 100 % 100, patch: num % 100 }
    }
}

/// Whether the browse connection got TLS.
pub(super) fn has_tls(tls: Option<TlsState>) -> bool {
    tls.is_some_and(|t| t != TlsState::Off)
}

/// A finished job's outcome, with what `lastTransfer` adds for a tool's failure: its command line
/// (paths only), its output, and how many of its first output lines were left out of that.
struct Failed(Box<(EngineError, Option<(String, String, u64)>)>);

impl From<EngineError> for Failed {
    fn from(error: EngineError) -> Self {
        Failed(Box::new((error, None)))
    }
}

/// Starts the export job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: Plan) -> Result<Outcome, EngineError> {
    let stop = Arc::new(Stop::default());
    // The control connection a cancel ends the backend from: opened only then, so with a stop of
    // its own.
    let control = open_side_connection(s, plan.connection, Purpose::Browse, Arc::new(Stop::default()))?;
    let progress = Arc::new(Progress::new(None, None, plan.items));
    let (job_tx, job_rx) = tokio::sync::oneshot::channel::<u64>();
    let connection = plan.connection;
    let file = Some(plan.path.clone());
    let from = TransferFrom::Database(Some(plan.database.clone()));
    let (work_stop, work_progress) = (Arc::clone(&stop), Arc::clone(&progress));
    let started = Instant::now();
    let job = s.spawn_stoppable_job("database.export", Arc::clone(&stop), async move {
        let r = match job_rx.await {
            Ok(job) => export(plan, job, &work_stop, &work_progress, control).await,
            Err(_) => Err(crate::cmd::comes_later().into()),
        };
        let apply: crate::Apply = Box::new(move |s: &mut Session| finish(s, r, started));
        apply
    });
    let _ = job_tx.send(job.0);
    s.state.transfers.push(Transfer { job, kind: TransferKind::DatabaseExport, connection, from, file, started: Instant::now(), stop, progress });
    Ok(Outcome::Started(job))
}

/// The job's result as the session takes it: off the transfers, kept as `lastTransfer`.
fn finish(s: &mut Session, r: Result<Json, Failed>, started: Instant) -> Result<Json, EngineError> {
    let job = s.applying_job();
    let Some(at) = s.state.transfers.iter().position(|t| Some(t.job) == job) else {
        // Its connection was closed meanwhile.
        return Ok(crate::cmd::ignored());
    };
    s.state.transfers.remove(at);
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let r = r.map(|mut v| {
        if let Some(m) = v.as_object_mut() {
            m.insert("job".into(), json!(job));
            m.insert("ms".into(), json!(ms));
            m.insert("warnings".into(), json!([]));
        }
        v
    });
    s.state.last_transfer = Some(match &r {
        Ok(v) => v.clone(),
        Err(f) => {
            let (error, tool) = &*f.0;
            let mut last = json!({ "job": job, "code": error.code(), "message": error.to_string(), "data": error.data() });
            if let (Some((command, output, dropped)), Some(m)) = (tool, last.as_object_mut()) {
                m.insert("command".into(), json!(command));
                m.insert("output".into(), json!(output));
                m.insert("dropped".into(), json!(dropped));
            }
            last
        }
    });
    r.map_err(|f| f.0.0)
}

/// Runs `f` on a blocking thread.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, EngineError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| EngineError::Internal { id: "database.export".into(), msg: e.to_string() })
}

async fn export(
    plan: Plan,
    job: u64,
    stop: &Stop,
    progress: &Progress,
    control: impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send,
) -> Result<Json, Failed> {
    let ask = plan.ask.clone();
    // An isolated run reads and writes only inside its own folders: the first allowed one (its
    // home) holds the run folder; any other run uses the system's temp folder.
    let run_base = plan.allowed_dirs.as_ref().and_then(|d| d.first().cloned()).unwrap_or_else(std::env::temp_dir);
    let looking = blocking(move || {
        let run = RunDir::create(&run_base);
        if let Ok(run) = &run {
            run.sweep_others();
        }
        (run, tools::look(&search(&ask.env, ask.family), &ask))
    });
    // A search may take minutes (every candidate is run): a cancel does not wait for it.
    let (run, looked) = tokio::select! {
        r = looking => r?,
        () = stop.stopped() => return Err(cancelled().into()),
    };
    let run = run.map_err(|e| Failed::from(file_failed(&plan.path, e.to_string())))?;
    let Some(tool) = looked.tool else {
        let state = looked.state;
        return Err(match state.refusal.clone() {
            Some(r) => {
                let message = r.why.message.clone();
                DatabaseError::ToolRefused(r).into_error(message)
            }
            None => {
                let message = tools::missing_message(&state.needs);
                DatabaseError::ToolMissing(Box::new(state)).into_error(message)
            }
        }
        .into());
    };
    let tool_version = tool.reported.as_ref().map(|r| r.version).unwrap_or(plan.server);
    let via = if plan.tunnel.is_some() { Via::Ssh } else { Via::Direct };
    let input = TlsInput {
        family: ToolFamily::Postgres,
        tool: tool_version,
        mode: plan.config.ssl_mode,
        ca: plan.config.ca_file.clone(),
        browse_tls: plan.browse_tls,
        via,
        allow_public_key: false,
    };
    let libpq = match tls_plan(&input) {
        Ok(ToolTls::Libpq(libpq)) => libpq,
        Ok(ToolTls::Bridge(_)) => return Err(crate::cmd::comes_later().into()),
        Err(refusal) => return Err(DatabaseError::ToolRefused(tools::tls_words(refusal)).into_error(refusal.why()).into()),
    };
    if stop.is_set() {
        return Err(cancelled().into());
    }
    // Through SSH: a loopback forward to the configured host as the SSH server resolves it, for
    // the tool's connections only.
    let forward = match &plan.tunnel {
        Some(tunnel) => Some(tunnel.forward(&plan.config.host, plan.config.port, forward_accepts(&libpq)).await.map_err(|e| {
            let e = DbError::Other(format!("The SSH tunnel could not forward to {}:{}: {e}", plan.config.host, plan.config.port));
            Failed::from(db_error(&e))
        })?),
        None => None,
    };
    let name = application_name(job);
    let target = PgTarget {
        host: &plan.config.host,
        port: plan.config.port,
        forward: forward.as_ref().map(|f| f.addr.port()),
        user: &plan.config.user,
        database: &plan.database,
        application_name: &name,
    };
    let mut cmd = ToolCommand::new(tool.path_of("pg_dump"), &run);
    let built = pg_dump_args(&mut cmd, &plan.export).and_then(|()| connect(&mut cmd, &run, &target, &plan.password, &libpq));
    if let Err(e) = built {
        return Err(match e {
            dbee_dump::command::CommandError::Secret(SecretError::Unfit | SecretError::TooLong) => password_unfit().into(),
            e => crate::cmd::bad(e.to_string()).into(),
        });
    }
    let shown = cmd.shown();
    let (path, force, allowed) = (plan.path.clone(), plan.force, plan.allowed_dirs.clone());
    let part = blocking(move || PartFile::create(&path, force, allowed.as_deref())).await?.map_err(|e| part_failed(&plan.path, e))?;
    let r = run_tool(cmd, part, stop, progress, control, &name, &plan.database, forward.as_ref()).await;
    // Why the SSH server did not carry a connection, if it did not: the tool says only that its
    // connection closed.
    let refused = forward.as_ref().and_then(dbee_ssh::Forward::error);
    // The tool has ended: the forward and the password file go now, whatever the outcome.
    drop(forward);
    drop(run);
    let (ended, part, copied, tables) = r?;
    log::info!("pg_dump ended: {:?} after {} ms", ended.exit, ended.elapsed.as_millis());
    if ended.cancelled || stop.is_set() {
        // Dropping the part file removes it.
        return Err(cancelled().into());
    }
    // A file that could not be written ends the tool's output too (EPIPE): the file is the cause.
    let bytes = match copied {
        Err(os) => return Err(file_failed(&plan.path, os).into()),
        Ok(_) if !ended.success() => {
            return Err(match refused {
                Some(e) => {
                    let e = DbError::Other(format!("The SSH server did not carry the connection to {}:{}: {e}", plan.config.host, plan.config.port));
                    Failed::from(db_error(&e))
                }
                None => tool_failed(&ended, shown),
            });
        }
        Ok((bytes, head)) => match not_an_export(bytes, &head, plan.export.format) {
            Some(why) => return Err(wrote_no_export(&ended, shown, why)),
            None => bytes,
        },
    };
    // A finished export read every table counted: the dialog's, the progress's and the result's
    // count are one number. Partitions, dumped one by one, are counted with their parent.
    let tables = plan.items.unwrap_or(tables);
    progress.items_done.store(tables, Ordering::Relaxed);
    let dest = blocking(move || part.finish()).await?.map_err(|e| part_failed(&plan.path, e))?;
    let chosen = tools::chosen_of(&tool);
    Ok(json!({ "path": dest, "tables": tables, "bytes": bytes, "tool": chosen }))
}

/// Starts the tool (the only process `forward` then serves), copies its output into `part`, and
/// waits for it; on a stop, ends its backend and then the tool. Gives how it ended, the part file,
/// and the bytes copied or why the copy failed.
#[allow(clippy::too_many_arguments, reason = "the job's parts, each used once; a struct would only name them again")]
async fn run_tool(
    cmd: ToolCommand,
    mut part: PartFile,
    stop: &Stop,
    progress: &Progress,
    control: impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send,
    name: &str,
    database: &str,
    forward: Option<&dbee_ssh::Forward>,
) -> Result<(Ended, PartFile, Result<(u64, Vec<u8>), String>, u64), Failed> {
    // The progress lines come on the runner's reading thread; the job counts them.
    let (lines_tx, mut lines_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let on_line: run::OnLine = Box::new(move |line: &str| {
        if let Some(table) = pg_progress_table(line) {
            let _ = lines_tx.send(table.to_owned());
        }
    });
    let mut running = run::start(cmd, run::Limits::default(), Some(on_line)).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    if let Some(forward) = forward {
        forward.admit_only(running.pid());
    }
    let stdout = running.take_stdout();
    let canceller = running.canceller();
    let bytes_seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = Arc::clone(&bytes_seen);
    let copy = tokio::task::spawn_blocking(move || {
        let r = match stdout {
            Some(mut out) => copy_into(&mut out, &mut part, &seen),
            None => Err("the tool's output could not be read".to_owned()),
        };
        (part, r)
    });
    let wait = tokio::task::spawn_blocking(move || running.wait());
    let mut wait = std::pin::pin!(wait);
    let mut control = Some(control);
    let mut tables = 0u64;
    let ended = loop {
        tokio::select! {
            ended = &mut wait => break ended,
            Some(table) = lines_rx.recv() => {
                count_table(progress, table, &mut tables);
            }
            () = stop.stopped(), if control.is_some() => {
                progress.set_step(Some(Step::Cleaning));
                if let Some(control) = control.take() {
                    cancel_backend(control, name, database).await;
                }
                canceller.cancel();
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {
                progress.bytes.store(bytes_seen.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
    };
    while let Ok(table) = lines_rx.try_recv() {
        count_table(progress, table, &mut tables);
    }
    let ended = ended.map_err(|e| Failed::from(EngineError::Internal { id: "database.export".into(), msg: e.to_string() }))?;
    let ended = ended.map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    let (part, copied) = copy.await.map_err(|e| Failed::from(EngineError::Internal { id: "database.export".into(), msg: e.to_string() }))?;
    progress.bytes.store(bytes_seen.load(Ordering::Relaxed), Ordering::Relaxed);
    Ok((ended, part, copied, tables))
}

/// One more table read: the count, and the progress's object and items, which never pass the
/// total (the catalog does not list partitions, whose rows `pg_dump` reads one by one).
fn count_table(progress: &Progress, table: String, tables: &mut u64) {
    *tables = tables.saturating_add(1);
    let shown = progress.items_total().map_or(*tables, |total| (*tables).min(total));
    progress.items_done.store(shown, Ordering::Relaxed);
    progress.set_object(Some(table));
}

/// Copies the tool's output into the part file, counting bytes; gives them and the output's first
/// [`HEAD`] bytes.
fn copy_into(out: &mut impl Read, part: &mut PartFile, seen: &std::sync::atomic::AtomicU64) -> Result<(u64, Vec<u8>), String> {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let mut head = Vec::with_capacity(HEAD);
    loop {
        let n = match out.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        };
        let read = chunk.get(..n).unwrap_or_default();
        let want = HEAD.saturating_sub(head.len());
        head.extend_from_slice(read.get(..want.min(read.len())).unwrap_or_default());
        part.write_all(read).map_err(|e| e.to_string())?;
        total = total.saturating_add(n as u64);
        seen.store(total, Ordering::Relaxed);
    }
    Ok((total, head))
}

/// The bytes a custom-format archive starts with.
const ARCHIVE_MAGIC: &[u8] = b"PGDMP";
/// How much of the output's start is kept to check it.
const HEAD: usize = ARCHIVE_MAGIC.len();

/// Why output of a tool that ended without an error is no export: nothing written, or an archive
/// that does not start as one. `None`: it may be one.
fn not_an_export(bytes: u64, head: &[u8], format: Format) -> Option<&'static str> {
    if bytes == 0 {
        return Some("pg_dump ended without an error but wrote nothing.");
    }
    (format == Format::Archive && !head.starts_with(ARCHIVE_MAGIC))
        .then_some("pg_dump ended without an error but wrote no archive: its output does not start as a PostgreSQL archive does.")
}

/// `toolFailed` for a tool that ended without an error but made no export (`why`).
fn wrote_no_export(ended: &Ended, command: String, why: &str) -> Failed {
    let data =
        ToolFailed { tool: ended.tool.clone(), exit: ended.exit.code(), first_line: why.to_owned(), known: None, object: None, versions: None };
    Failed(Box::new((DatabaseError::ToolFailed(data).into_error(why.to_owned()), Some((command, ended.lines.join("\n"), ended.dropped)))))
}

/// Ends the tool's backend from a control connection: its query, then the backend,
/// found by its whole `application_name`, the login and the database, nothing else.
/// Errors are logged only: the tool is ended next anyway.
async fn cancel_backend(control: impl Future<Output = Result<Arc<dyn Connection>, SideError>>, name: &str, database: &str) {
    let ended = tokio::time::timeout(CANCEL_LIMIT, async {
        let conn = control.await.map_err(|e| e.into_db_error())?;
        for sql in pg_cancel_sql(name, database) {
            conn.run(&sql, Limits { max_rows: 1, max_bytes: 1024 }).await?;
        }
        Ok::<(), DbError>(())
    })
    .await;
    match ended {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::info!("the export's backend could not be ended from dbee's control connection: {e}"),
        Err(_) => log::info!("the export's backend could not be ended within {} s", CANCEL_LIMIT.as_secs()),
    }
}

/// `toolFailed` from how the tool ended, with its command line and output for `lastTransfer`.
fn tool_failed(ended: &Ended, command: String) -> Failed {
    let classified = ended.known();
    let known = classified.as_ref().map(|c| c.cause);
    let first_line = ended.first_line();
    let message = if first_line.is_empty() { format!("{} failed", ended.tool) } else { first_line.clone() };
    let data = ToolFailed {
        tool: ended.tool.clone(),
        exit: ended.exit.code(),
        first_line,
        known,
        object: classified.and_then(|c| c.object),
        versions: None,
    };
    Failed(Box::new((DatabaseError::ToolFailed(data).into_error(message), Some((command, ended.lines.join("\n"), ended.dropped)))))
}

/// `toolRefused` `passwordUnfit`: the password cannot go into the tool's password file.
pub(super) fn password_unfit() -> EngineError {
    let why = Words::new(
        "passwordUnfit",
        format!(
            "The connection's password holds a line break or a NUL character, or is longer than {} bytes, so it cannot be handed to the tool in its password file.",
            dbee_dump::secrets::PASSWORD_MAX
        ),
    );
    let message = why.message.clone();
    let r = Refusal { why, what_to_do: Words::new("changePassword", "Use a password without line breaks, of at most 1024 bytes.") };
    DatabaseError::ToolRefused(r).into_error(message)
}

/// A part file's error as the command answers it.
pub(super) fn part_failed(path: &std::path::Path, e: PartError) -> EngineError {
    match e {
        PartError::Exists(p) => EngineError::Needs {
            need: crate::Need::Confirm { what: "overwriteFile".into() },
            message: format!("{} is there already. Replace it?", p.display()),
        },
        PartError::NotAllowed(m) => EngineError::Db { code: "config", message: m, data: json!({ "path": path }) },
        PartError::NotAFile(p) => file_failed(&p, "not a file"),
        PartError::Io { path, os } => file_failed(&path, os),
    }
}

/// `{what, format, tables, keepOwners}` as the export's choices.
pub(super) fn pg_export(what: Option<&str>, format: Option<&str>, tables: Option<Vec<dbee_core::TableRef>>, keep_owners: bool) -> PgExport {
    PgExport {
        format: if format == Some("sql") { Format::Sql } else { Format::Archive },
        what: match what {
            Some("structure") => What::Structure,
            Some("data") => What::Data,
            _ => What::Both,
        },
        tables: tables.unwrap_or_default().into_iter().map(|t| (t.schema, t.name)).collect(),
        keep_owners,
    }
}
