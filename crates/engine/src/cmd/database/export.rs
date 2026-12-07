//! `database.export`: on Postgres the server's own `pg_dump`, through the
//! connection's SSH tunnel by a loopback forward, writing to its standard output, which the job
//! copies into a [`PartFile`]; on MySQL and MariaDB the family's dump tool through dbee's TLS
//! bridge ([`super::my_export`]); on SQLite dbee's own dump ([`super::sqlite_export`]).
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
use std::time::Duration;

use dbee_config::ConnectionConfig;
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{Connection, DbError, Limits, PartFile, Purpose, TlsState};
use dbee_dump::command::{CommandError, ToolCommand};
use dbee_dump::command::pg::{PgTarget, connect, forward_accepts};
use dbee_dump::export::{
    Format, MyExport, PG_CHILDREN_MAX, PG_TABLE_AND_CHILDREN, PgExport, What, application_name, pg_cancel_sql, pg_children_sql, pg_dump_args,
    pg_progress_table,
};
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
use crate::transfers::{Failed, Started, TransferFrom, TransferKind, Words, blocking, cancelled, file_failed, part_failed};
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
    /// The tool search, as `database.findTools` makes it; `None` for SQLite, which needs no tool.
    pub ask: Option<super::tools::Ask>,
    pub export: Export,
    pub path: PathBuf,
    pub force: bool,
    pub allowed_dirs: Option<Vec<PathBuf>>,
    /// The tables whose rows will be read, when known (progress's `itemsTotal`).
    pub items: Option<u64>,
}

/// What an export writes, per engine.
pub(super) enum Export {
    Pg(PgExport),
    My(MyExport),
    /// The picked tables' names, or `None` for every table.
    Sqlite(Option<Vec<String>>),
}

/// The server's version from Postgres's `server_version_num` (`180001` is 18.1, `90624` 9.6.24).
pub(super) fn pg_version(num: u32) -> Version {
    if num >= 100_000 {
        Version { major: num / 10_000, minor: num % 10_000, patch: 0 }
    } else {
        Version { major: num / 10_000, minor: num / 100 % 100, patch: num % 100 }
    }
}

/// The server's version of `c`: Postgres's from [`pg_version`], the others' read from the numbers
/// the driver gives (MySQL's and MariaDB's alone, `8.0.46`, `13.0.2`), `0.0.0` when they do not read.
pub(super) fn server_version(c: &crate::state::Connected) -> Version {
    match c.config.kind {
        dbee_config::DbKind::Postgres => pg_version(c.info.version_num),
        _ => Version::parse(&c.info.version).unwrap_or(Version { major: 0, minor: 0, patch: 0 }),
    }
}

/// Whether the browse connection got TLS.
pub(super) fn has_tls(tls: Option<TlsState>) -> bool {
    tls.is_some_and(|t| t != TlsState::Off)
}

/// Starts the export job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: Plan) -> Result<Outcome, EngineError> {
    let stop = Arc::new(Stop::default());
    let control = match plan.export {
        // The control connection a cancel ends the backend from: opened only then, so with a stop
        // of its own.
        Export::Pg(_) => Some(open_side_connection(s, plan.connection, Purpose::Browse, Arc::new(Stop::default()))?),
        // The connection that reads what the account may read, unless only rows are dumped.
        Export::My(ref e) if e.what != What::Data => Some(open_side_connection(s, plan.connection, Purpose::Browse, Arc::new(Stop::default()))?),
        // The connection the dump reads through.
        Export::Sqlite(_) => Some(open_side_connection(s, plan.connection, Purpose::Transfer, Arc::clone(&stop))?),
        Export::My(_) => None,
    };
    let progress = Arc::new(Progress::new(None, None, plan.items));
    let started = Started {
        kind: TransferKind::DatabaseExport,
        connection: plan.connection,
        from: TransferFrom::Database(Some(plan.database.clone())),
        file: Some(plan.path.clone()),
        stop: Arc::clone(&stop),
        progress: Arc::clone(&progress),
    };
    let work = move |job: crate::JobId| async move { export(plan, job.0, &stop, &progress, control).await };
    Ok(Outcome::Started(crate::transfers::start(s, "database.export", started, work, |_| {})))
}

async fn export(
    plan: Plan,
    job: u64,
    stop: &Arc<Stop>,
    progress: &Arc<Progress>,
    control: Option<impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send + 'static>,
) -> Result<Json, Failed> {
    if let Export::Sqlite(_) = plan.export {
        let control = control.ok_or_else(|| Failed::from(internal("no connection to read the database through")))?;
        return super::sqlite_export::run(plan, stop, progress, control).await;
    }
    let ask = plan.ask.clone().ok_or_else(|| Failed::from(internal("no tool search for this connection")))?;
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
                let message = tools::missing_message(&state.needs, "export this database");
                DatabaseError::ToolMissing(Box::new(state)).into_error(message)
            }
        }
        .into());
    };
    let mut export = match &plan.export {
        Export::Pg(e) => e.clone(),
        Export::My(e) => {
            let e = e.clone();
            return super::my_export::run(plan, e, tool, run, stop, progress, control).await;
        }
        Export::Sqlite(_) => return Err(internal("SQLite needs no tool").into()),
    };
    let control = control.ok_or_else(|| Failed::from(internal("no control connection for the cancel")))?;
    let tool_version = tool.reported.as_ref().map(|r| r.version).unwrap_or(plan.server);
    // A picked table comes with its partitions and inheritance children: `--table` alone takes
    // none of them, so an older tool is given each by name.
    export.and_children = takes_and_children(tool.reported.as_ref().map(|r| r.version));
    let control: Control = if !export.tables.is_empty() && !export.and_children {
        let conn = tokio::select! {
            c = control => c.map_err(|e| Failed::from(db_error(&e.into_db_error())))?,
            () = stop.stopped() => return Err(cancelled().into()),
        };
        let children = pg_children(conn.as_ref(), &export.tables).await?;
        export.tables.extend(children);
        Box::pin(std::future::ready(Ok(conn)))
    } else {
        Box::pin(control)
    };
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
        Some(tunnel) => Some(
            tunnel
                .forward(&plan.config.host, plan.config.port, forward_accepts(&libpq))
                .await
                .map_err(|e| Failed::from(forward_refused(&plan.config.host, plan.config.port, &e.to_string())))?,
        ),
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
    let mut cmd = ToolCommand::new(tool.program(), &run);
    let built = pg_dump_args(&mut cmd, &export).and_then(|()| connect(&mut cmd, &run, &target, &plan.password, &libpq));
    if let Err(e) = built {
        return Err(command_failed(e));
    }
    let shown = cmd.shown();
    let (path, force, allowed) = (plan.path.clone(), plan.force, plan.allowed_dirs.clone());
    let part = blocking(move || PartFile::create(&path, force, allowed.as_deref())).await?.map_err(|e| part_failed(&plan.path, e))?;
    let r = run_tool(cmd, part, stop, progress, Some((control, name.as_str(), plan.database.as_str())), pg_progress_table, |pid| {
        if let Some(forward) = &forward {
            forward.admit_only(pid);
        }
    })
    .await;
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
                Some(e) => Failed::from(forward_refused(&plan.config.host, plan.config.port, &e.to_string())),
                None => tool_failed(&ended, shown),
            });
        }
        Ok(c) => match not_an_export(c.bytes, &c.head, export.format) {
            Some(why) => return Err(wrote_no_export(&ended, shown, why)),
            None => c.bytes,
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

/// The control connection, opened or still to open.
type Control = std::pin::Pin<Box<dyn Future<Output = Result<Arc<dyn Connection>, SideError>> + Send>>;

/// Whether a `pg_dump` of `version` takes `--table-and-children`. A tool whose version is not
/// known is given each child by name, which every version reads.
fn takes_and_children(version: Option<dbee_dump::tools::Version>) -> bool {
    version.is_some_and(|v| v.major >= PG_TABLE_AND_CHILDREN)
}

/// The partitions and inheritance children of `tables` that are not among them, read from the
/// catalog of `conn`'s database; refused beyond [`PG_CHILDREN_MAX`].
async fn pg_children(conn: &dyn Connection, tables: &[(String, String)]) -> Result<Vec<(String, String)>, Failed> {
    let max_rows = PG_CHILDREN_MAX.saturating_add(1);
    let rows = conn.run(&pg_children_sql(tables), Limits { max_rows, max_bytes: 16 * 1024 * 1024 }).await.map_err(|e| Failed::from(db_error(&e)))?;
    if rows.rows.len() > PG_CHILDREN_MAX || !rows.complete {
        return Err(crate::cmd::bad(format!(
            "the picked tables have more than {PG_CHILDREN_MAX} partitions; export the whole database, or use pg_dump 16 or newer"
        ))
        .into());
    }
    Ok(rows
        .rows
        .into_iter()
        .filter_map(|row| {
            let mut cells = row.into_iter();
            Some((cells.next()??, cells.next()??))
        })
        .collect())
}

/// What the copy of a tool's output gave: its bytes, and its first and last bytes to check it.
pub(super) struct Copied {
    pub bytes: u64,
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
}

/// A tool's run as the job gets it: how it ended, the part file, the copy or why it failed, and
/// the tables its progress lines named.
type ToolRun = (Ended, PartFile, Result<Copied, String>, u64);

/// Starts the tool, tells `admit` its process id (the one process the forward or bridge then
/// serves), copies its output into `part` (or, for a tool that writes the part file itself, reads
/// its size and end), counts the tables `progress_table` finds in its lines, and waits for it. On
/// a stop, ends its backend from `cancel`'s control connection (Postgres: the connection, the
/// tool's `application_name` and its database), then the tool.
pub(super) async fn run_tool<'a>(
    cmd: ToolCommand,
    mut part: PartFile,
    stop: &Stop,
    progress: &Progress,
    mut cancel: Option<(impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send, &'a str, &'a str)>,
    progress_table: fn(&str) -> Option<&str>,
    admit: impl FnOnce(u32),
) -> Result<ToolRun, Failed> {
    // The progress lines come on the runner's reading thread; the job counts them.
    let (lines_tx, mut lines_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let on_line: run::OnLine = Box::new(move |line: &str| {
        if let Some(table) = progress_table(line) {
            let _ = lines_tx.send(table.to_owned());
        }
    });
    let writes_itself = !cmd.stdout;
    let mut running = run::start(cmd, run::Limits::default(), Some(on_line)).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    admit(running.pid());
    let stdout = running.take_stdout();
    let canceller = running.canceller();
    let bytes_seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = Arc::clone(&bytes_seen);
    let copy = tokio::task::spawn_blocking(move || {
        let r = match stdout {
            Some(mut out) => copy_into(&mut out, &mut part, &seen),
            None if writes_itself => Ok(Copied { bytes: 0, head: Vec::new(), tail: Vec::new() }),
            None => Err("the tool's output could not be read".to_owned()),
        };
        (part, r)
    });
    let wait = tokio::task::spawn_blocking(move || running.wait());
    let mut wait = std::pin::pin!(wait);
    let mut stopping = false;
    let mut tables = 0u64;
    let ended = loop {
        tokio::select! {
            ended = &mut wait => break ended,
            Some(table) = lines_rx.recv() => {
                count_table(progress, table, &mut tables);
            }
            () = stop.stopped(), if !stopping => {
                stopping = true;
                progress.set_step(Some(Step::Cleaning));
                if let Some((control, name, database)) = cancel.take() {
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
    let ended = ended.map_err(|e| Failed::from(internal(e.to_string())))?;
    let ended = ended.map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    let (part, copied) = copy.await.map_err(|e| Failed::from(internal(e.to_string())))?;
    let copied = match copied {
        Ok(_) if writes_itself => {
            let path = part.part_path().to_path_buf();
            blocking(move || written_file(&path)).await?
        }
        other => other,
    };
    if let Ok(c) = &copied {
        progress.bytes.store(c.bytes, Ordering::Relaxed);
    }
    Ok((ended, part, copied, tables))
}

/// The size, start and end of a file a tool wrote itself.
fn written_file(path: &std::path::Path) -> Result<Copied, String> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let bytes = f.metadata().map_err(|e| e.to_string())?.len();
    let mut head = Vec::new();
    (&mut f).take(HEAD as u64).read_to_end(&mut head).map_err(|e| e.to_string())?;
    let from = bytes.saturating_sub(TAIL as u64);
    f.seek(SeekFrom::Start(from)).map_err(|e| e.to_string())?;
    let mut tail = Vec::new();
    f.take(TAIL as u64).read_to_end(&mut tail).map_err(|e| e.to_string())?;
    Ok(Copied { bytes, head, tail })
}

/// An internal error of the export's job.
fn internal(msg: impl Into<String>) -> EngineError {
    EngineError::Internal { id: "database.export".into(), msg: msg.into() }
}

/// `forwardRefused`: the SSH server did not carry the tool's connection to `host:port`.
pub(super) fn forward_refused(host: &str, port: u16, why: &str) -> EngineError {
    let message = format!("The SSH server did not carry the connection to {host}:{port}: {why}");
    DatabaseError::ForwardRefused { host: host.to_owned(), port, message: why.to_owned() }.into_error(message)
}

/// One more table read: the count, and the progress's object and items, which never pass the
/// total (the catalog does not list partitions, whose rows `pg_dump` reads one by one).
fn count_table(progress: &Progress, table: String, tables: &mut u64) {
    *tables = tables.saturating_add(1);
    let shown = progress.items_total().map_or(*tables, |total| (*tables).min(total));
    progress.items_done.store(shown, Ordering::Relaxed);
    progress.set_object(Some(table));
}

/// Copies the tool's output into the part file, counting bytes; gives them with the output's
/// first [`HEAD`] and last [`TAIL`] bytes.
fn copy_into(out: &mut impl Read, part: &mut PartFile, seen: &std::sync::atomic::AtomicU64) -> Result<Copied, String> {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let mut head = Vec::with_capacity(HEAD);
    let mut tail: Vec<u8> = Vec::with_capacity(TAIL.saturating_mul(2));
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
        tail.extend_from_slice(read.get(read.len().saturating_sub(TAIL)..).unwrap_or_default());
        if tail.len() > TAIL {
            tail.drain(..tail.len().saturating_sub(TAIL));
        }
        part.write_all(read).map_err(|e| e.to_string())?;
        total = total.saturating_add(n as u64);
        seen.store(total, Ordering::Relaxed);
    }
    Ok(Copied { bytes: total, head, tail })
}

/// The bytes a custom-format archive starts with.
const ARCHIVE_MAGIC: &[u8] = b"PGDMP";
/// How much of the output's start is kept to check it.
const HEAD: usize = ARCHIVE_MAGIC.len();
/// How much of the output's end is kept to check it: a MySQL-family dump's trailer line.
const TAIL: usize = 256;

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
pub(super) fn wrote_no_export(ended: &Ended, command: String, why: &str) -> Failed {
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
pub(super) fn tool_failed(ended: &Ended, command: String) -> Failed {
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

/// A command that could not be built: the password (which goes into the tool's password or
/// option file) or a name.
pub(super) fn command_failed(e: CommandError) -> Failed {
    match e {
        CommandError::Secret(SecretError::Unfit | SecretError::TooLong) => password_unfit().into(),
        e => crate::cmd::bad(e.to_string()).into(),
    }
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

/// `{what, tables}` as a MySQL or MariaDB export's choices: the tables of the database exported
/// (their schema is that database).
pub(super) fn my_export(what: Option<&str>, tables: Option<Vec<dbee_core::TableRef>>) -> MyExport {
    MyExport {
        what: match what {
            Some("structure") => What::Structure,
            Some("data") => What::Data,
            _ => What::Both,
        },
        tables: tables.unwrap_or_default().into_iter().map(|t| t.name).collect(),
        leave_out: Vec::new(),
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
        and_children: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbee_dump::tools::Version;

    /// `--table-and-children` from `pg_dump` 16 on; a tool whose version is not known is given
    /// each child by name.
    #[test]
    fn an_unknown_tool_version_names_each_child() {
        let v = |major| Some(Version { major, minor: 0, patch: 0 });
        assert!(takes_and_children(v(16)));
        assert!(takes_and_children(v(18)));
        assert!(!takes_and_children(v(15)));
        assert!(!takes_and_children(None));
    }
}
