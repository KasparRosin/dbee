//! `database.import` into a new PostgreSQL database by PostgreSQL's own clients: `psql` runs
//! the dump, with input dbee writes behind a `\restrict` of its own ([`dbee_dump::restrict`]):
//! psql runs none of the dump's backslash commands, stops at its first error and runs the whole
//! dump in one transaction. A plain file is that input; an archive is turned into it by
//! `pg_restore --file=-`, which connects nowhere, with only the picked tables' entries when
//! tables are picked (`--use-list`). psql connects as the export's `pg_dump` does: the
//! connection's TLS, the password in a file of the run's private folder, and through SSH a
//! loopback forward that serves psql's process only.
//!
//! The new database is made first (from `template0`), from a connection of dbee's own to the
//! server, and dropped again, with any session still in it, when the import fails or is
//! cancelled: a failed import leaves nothing behind.

use std::io::Read;
use std::path::PathBuf;
use std::process::ChildStdin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use dbee_config::{ConnectionConfig, DbKind};
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{DbError, Purpose, QUERY_LIMITS};
use dbee_dump::command::ToolCommand;
use dbee_dump::command::pg::{PgTarget, connect, forward_accepts, psql_args, restore_args, restore_progress};
use dbee_dump::exec::ExecError;
use dbee_dump::inspect::{self, Inspected, Kind};
use dbee_dump::pick::Picked;
use dbee_dump::restrict::{self, InputError};
use dbee_dump::run::{self as tool_run, Canceller, Cause, Ended, RunError};
use dbee_dump::secrets::RunDir;
use dbee_dump::tls::{TlsInput, ToolTls, Via, tls_plan};
use dbee_dump::tools::{Found, Need, ToolFamily, Version, search};
use dbee_sql::splitter::SplitError;
use dbee_ssh::Tunnel;
use serde_json::json;

use super::inspect::{dump_incomplete, import_ask, not_for, read_failed, read_file};
use super::{DatabaseError, MadeBy, ToolChosen, tools};
use crate::jobs::Stop;
use crate::transfers::side::SideConnect;
use crate::transfers::{Failed, ServerError, Words, cancelled, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

/// What the command decided, for the job.
pub(super) struct NewDatabase {
    pub config: ConnectionConfig,
    pub password: String,
    pub tunnel: Option<Arc<Tunnel>>,
    /// The browse connection got TLS.
    pub browse_tls: bool,
    pub server: Version,
    /// The connection's tool search, which the job turns into the search for the file's client.
    pub ask: tools::Ask,
    /// The folder the run's own folder is made in.
    pub run_base: PathBuf,
    pub path: PathBuf,
    pub name: String,
    /// An archive's owners and grants are restored; without, `--no-owner --no-acl`. A plain file's
    /// are applied as it writes them.
    pub keep_owners: bool,
    /// The tables picked from an archive; `None`: all of it.
    pub tables: Option<Vec<dbee_core::TableRef>>,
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

/// Checks what the command can (the target of an isolated run, the password), then starts the
/// import job; the command answers `Started` at once.
pub(super) fn start(
    s: &mut Session,
    connection: ConnectionId,
    path: PathBuf,
    name: String,
    keep_owners: bool,
    tables: Option<Vec<dbee_core::TableRef>>,
) -> Result<Outcome, EngineError> {
    s.browse(Which::Id(connection))?;
    let c = s.state.connection(Which::Id(connection)).ok_or_else(|| crate::cmd::disabled(crate::cmd::NOT_CONNECTED))?;
    // An isolated run: the client's target is checked like `connection.open`'s, before anything
    // starts (through SSH the SSH server counts).
    crate::allowed::check(s.allowed_targets.as_deref(), &c.config)?;
    let password = c.credentials.password.clone().unwrap_or_default();
    if dbee_dump::secrets::pgpass_line(&password).is_err() {
        return Err(super::export::password_unfit());
    }
    let (config, tunnel, browse_tls, server) =
        (c.config.clone(), c.tunnel.clone(), super::export::has_tls(c.info.tls), super::export::server_version(c));
    let ask = tools::export_ask(s, connection, false).ok_or_else(|| crate::cmd::disabled(crate::cmd::NOT_CONNECTED))?;
    let run_base = s.allowed_dirs.as_ref().and_then(|d| d.first().cloned()).unwrap_or_else(std::env::temp_dir);
    let control = SideConnect::of(s, connection)?;
    // psql's progress is the file's bytes read; pg_restore's, its entries.
    let size = std::fs::metadata(&path).ok().filter(|_| !is_archive(&path)).map(|m| m.len());
    let (t, stop, progress) = super::import_started(connection, Some(name.clone()), path.clone(), size);
    let plan = NewDatabase { config, password, tunnel, browse_tls, server, ask, run_base, path, name, keep_owners, tables };
    let work = move |job: crate::JobId| async move { run(plan, control, job.0, &stop, &progress).await };
    let job = crate::transfers::start(s, "database.import", t, work, |_| {});
    Ok(Outcome::Started(job))
}

/// Whether the file at `path` starts as a PostgreSQL custom-format archive does.
fn is_archive(path: &std::path::Path) -> bool {
    let mut head = [0u8; 5];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"PGDMP"
}

async fn run(plan: NewDatabase, control: SideConnect, job: u64, stop: &Stop, progress: &Arc<Progress>) -> Result<Json, Failed> {
    let facts = inspected(&plan.path, stop).await?;
    check_file(&facts)?;
    let picked = match &plan.tables {
        Some(tables) => Some(or_stopped(pick(&plan.path, facts.kind, tables), stop).await?),
        None => None,
    };
    let archive = facts.kind == Kind::PgArchive;
    let ask = import_ask(plan.ask.clone(), &facts).ok_or_else(|| Failed::from(not_for(facts.kind, DbKind::Postgres)))?;
    let (run, tool) = client(&ask, &plan.run_base, stop).await?;
    let version = ask.need.version_of(&tool).unwrap_or(plan.server);
    let via = if plan.tunnel.is_some() { Via::Ssh } else { Via::Direct };
    let input = TlsInput {
        family: ToolFamily::Postgres,
        tool: version,
        mode: plan.config.ssl_mode,
        ca: plan.config.ca_file.clone(),
        browse_tls: plan.browse_tls,
        via,
        allow_public_key: false,
        fingerprint: None,
        ssl_fp: false,
    };
    let libpq = match tls_plan(&input) {
        Ok(ToolTls::Libpq(libpq)) => libpq,
        Ok(_) => return Err(internal("a PostgreSQL client was planned with another family's TLS").into()),
        // psql is the program that connects, also for an archive: pg_restore only writes its script.
        Err(refusal) => return Err(DatabaseError::ToolRefused(tools::tls_words(refusal, "psql")).into_error(refusal.why("psql")).into()),
    };
    if stop.is_set() {
        return Err(cancelled().into());
    }
    // Through SSH: a loopback forward to the configured host as the SSH server resolves it, for
    // the client's connection only.
    let forward = match &plan.tunnel {
        Some(tunnel) => Some(
            tunnel
                .forward(&plan.config.host, plan.config.port, forward_accepts(&libpq))
                .await
                .map_err(|e| Failed::from(super::export::forward_refused(&plan.config.host, plan.config.port, &e.to_string())))?,
        ),
        None => None,
    };
    // The client's command, whole before anything is made on the server.
    let name = format!("dbee-import-{job}");
    let target = PgTarget {
        host: &plan.config.host,
        port: plan.config.port,
        forward: forward.as_ref().map(|f| f.addr.port()),
        user: &plan.config.user,
        database: &plan.name,
        application_name: &name,
    };
    // psql runs the plain file, or the script pg_restore writes of the archive (which connects
    // nowhere).
    let program = tool.client().map(|c| c.program().to_path_buf()).ok_or_else(|| internal("the PostgreSQL set has no psql"))?;
    let mut psql = ToolCommand::new(program, &run);
    psql_args(&mut psql).and_then(|()| connect(&mut psql, &run, &target, &plan.password, &libpq)).map_err(super::export::command_failed)?;
    let (source, chosen) = if archive {
        if !plan.path.is_absolute() {
            return Err(crate::cmd::bad("the archive must be named by an absolute path").into());
        }
        // The file the search checked, not the name it was found by: a link re-pointed since
        // cannot change what runs.
        let program = tool.restore_program().ok_or_else(|| internal("the PostgreSQL set has no pg_restore"))?;
        let list = match &picked {
            Some(p) => Some(
                run.write_list(&format!("picked-{job}.list"), &p.list)
                    .map_err(|e| crate::cmd::bad(format!("the list of picked tables could not be written: {e}")))?,
            ),
            None => None,
        };
        let mut cmd = ToolCommand::new(program, &run);
        restore_args(&mut cmd, &plan.path, plan.keep_owners, list.as_deref()).map_err(super::export::command_failed)?;
        let chosen = ToolChosen {
            tool: super::inspect::RESTORE_AND_PSQL.into(),
            path: tool.path_of("pg_restore").display().to_string(),
            ..tools::chosen_of(&tool)
        };
        progress.set_items_total(Some(match &picked {
            Some(p) => p.list.lines().filter(|l| !l.trim().is_empty() && !l.starts_with(';')).count() as u64,
            None => facts.counts.map_or(0, |c| c.entries),
        }));
        (Source::Restore(cmd), chosen)
    } else {
        let chosen = tools::chosen_for(&tool, &ask.need).ok_or_else(|| internal("the PostgreSQL set has no psql"))?;
        (Source::File(plan.path.clone()), chosen)
    };
    let shown = psql.shown();
    let restore_shown = match &source {
        Source::Restore(cmd) => cmd.shown(),
        Source::File(_) => String::new(),
    };
    let key = restrict::new_key().map_err(internal)?;

    let control = control.open(Purpose::Browse, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    // The name holds no NUL (`check_name`), the one thing the quoting refuses.
    let quoted = dbee_sql::Dialect::Postgres.ident(&plan.name).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    // From `template0`, as a restore wants: `template1` may hold objects and settings of its own.
    // A name already taken fails here, before anything of the file runs.
    control.run_untyped(&format!("CREATE DATABASE {quoted} TEMPLATE template0"), QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let ran = run_client(psql, source, &key, plan.server.major, stop, progress, |pid| {
        if let Some(forward) = &forward {
            forward.admit_only(pid);
        }
    })
    .await;
    // Why the SSH server did not carry the connection, if it did not: the client says only that
    // its connection closed.
    let refused = forward.as_ref().and_then(dbee_ssh::Forward::error);
    // The clients have ended: the forward and the password file go now, whatever the outcome.
    drop(forward);
    drop(run);
    let outcome = ran.and_then(|Ran { psql, restore, fed }| {
        log::info!("{} ended: {:?} after {} ms", psql.tool, psql.exit, psql.elapsed.as_millis());
        if stop.is_set() {
            return Err(cancelled().into());
        }
        // pg_restore failed by itself, not ended by dbee after psql failed: its own words.
        if let Some(restore) = &restore {
            let restore = restore.as_ref().map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
            if !restore.success() && !restore.cancelled {
                return Err(super::export::tool_failed(restore, restore_shown.clone()));
            }
        }
        if let Err(InputError::Read(os)) = &fed {
            return Err(match restore {
                None => read_failed(plan.path.clone(), os.clone()).into(),
                Some(_) => internal(format!("pg_restore's output could not be read: {os}")).into(),
            });
        }
        if !psql.success() {
            return Err(match refused {
                Some(e) => Failed::from(super::export::forward_refused(&plan.config.host, plan.config.port, &e.to_string())),
                None => super::export::tool_failed(&psql, shown.clone()),
            });
        }
        if let Err(e) = &fed {
            return Err(internal(format!("psql ended before it read the whole file: {e}")).into());
        }
        Ok(())
    });
    if let Err(mut e) = outcome {
        progress.set_step(Some(Step::Cleaning));
        // A session still on the new database (the client's, killed by a cancel) is ended by
        // the drop.
        let drop = format!("DROP DATABASE IF EXISTS {quoted} WITH (FORCE)");
        if let Err(d) = control.run_untyped(&drop, QUERY_LIMITS).await {
            log::warn!("the new database of a failed import could not be dropped: {}", d.code());
            left_behind(&mut e, &plan.name);
        }
        return Err(e);
    }
    if let Some(total) = progress.items_total() {
        progress.items_done.store(total, Ordering::Relaxed);
    }
    Ok(json!({
        "database": plan.name,
        "path": plan.path,
        "warnings": [],
        "tool": chosen,
        "picked": picked.as_ref().map(picked_json),
        "pickLeftOut": picked.as_ref().map(left_out_json),
    }))
}

/// What psql reads, through dbee's writer ([`restrict`]).
enum Source {
    /// The plain file.
    File(PathBuf),
    /// The script `pg_restore`, started from this command, writes of the archive.
    Restore(ToolCommand),
}

/// How the clients ended.
struct Ran {
    psql: Ended,
    /// `pg_restore`'s end, for an archive.
    restore: Option<Result<Ended, RunError>>,
    /// What the writing of psql's input came to.
    fed: Result<(), InputError>,
}

/// The writing of psql's input, on a thread of its own.
struct Fed {
    result: Result<(), InputError>,
    /// psql's input, kept open when psql was ended before it: it closes after psql's end.
    stdin: Option<ChildStdin>,
    restore: Option<Result<Ended, RunError>>,
}

/// Starts `psql` and tells `admit` its process id (the one process the forward then serves); for
/// an archive starts `pg_restore` too. A thread writes psql's input from `source` behind `key`
/// for a server of `server_major` ([`restrict`]). At the end of its input psql commits, so when
/// the input cannot be had whole (the file cannot be read, `pg_restore` fails) psql is ended
/// before its input closes; when psql fails, `pg_restore` is ended; a stop ends both. Progress:
/// the file's bytes read, or `pg_restore`'s entries.
async fn run_client(
    psql: ToolCommand,
    source: Source,
    key: &str,
    server_major: u32,
    stop: &Stop,
    progress: &Arc<Progress>,
    admit: impl FnOnce(u32),
) -> Result<Ran, Failed> {
    let start = |cmd: ToolCommand, on_line: Option<tool_run::OnLine>| {
        tool_run::start(cmd, tool_run::Limits::default(), on_line).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))
    };
    let mut psql = start(psql, None)?;
    admit(psql.pid());
    let feed = match source {
        Source::File(path) => Feed::File(path),
        Source::Restore(cmd) => {
            let counted = Arc::clone(progress);
            let on_line: tool_run::OnLine = Box::new(move |line: &str| {
                if let Some(entry) = restore_progress(line) {
                    let done = counted.items_done.load(Ordering::Relaxed).saturating_add(1);
                    counted.items_done.store(counted.items_total().map_or(done, |total| done.min(total)), Ordering::Relaxed);
                    counted.set_object(Some(entry));
                }
            });
            // A pg_restore that does not start drops psql here, which kills it before its
            // input, still its own, closes.
            Feed::Restore(start(cmd, Some(on_line))?)
        }
    };
    let restore_stop = match &feed {
        Feed::Restore(r) => Some(r.canceller()),
        Feed::File(_) => None,
    };
    let psql_stop = psql.canceller();
    let stdin = psql.take_stdin();
    let quit = Arc::new(AtomicBool::new(false));
    let read = Arc::new(AtomicU64::new(0));
    let writing = {
        let (key, quit, read, psql_stop) = (key.to_owned(), Arc::clone(&quit), Arc::clone(&read), psql_stop.clone());
        tokio::task::spawn_blocking(move || write_feed(feed, stdin, &key, server_major, &read, &quit, &psql_stop))
    };
    let mut wait = std::pin::pin!(tokio::task::spawn_blocking(move || psql.wait()));
    let mut stopping = false;
    let ended = loop {
        tokio::select! {
            ended = &mut wait => break ended,
            () = stop.stopped(), if !stopping => {
                stopping = true;
                progress.set_step(Some(Step::Cleaning));
                quit.store(true, Ordering::Relaxed);
                psql_stop.cancel();
                if let Some(r) = &restore_stop {
                    r.cancel();
                }
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {
                progress.bytes.store(read.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
    };
    let ended = ended.map_err(|e| Failed::from(internal(e.to_string()))).and_then(|e| e.map_err(|e| Failed::from(crate::cmd::bad(e.to_string()))));
    // psql failed (or its end could not be had): a pg_restore still writing for it is ended.
    if !ended.as_ref().is_ok_and(Ended::success)
        && let Some(r) = &restore_stop
    {
        r.cancel();
    }
    let fed = writing.await.map_err(|e| Failed::from(internal(e.to_string())))?;
    drop(fed.stdin);
    progress.bytes.store(read.load(Ordering::Relaxed), Ordering::Relaxed);
    Ok(Ran { psql: ended?, restore: fed.restore, fed: fed.result })
}

/// Where psql's input comes from, on the writing thread.
enum Feed {
    File(PathBuf),
    /// The started `pg_restore`, whose output is the input.
    Restore(tool_run::Running),
}

/// Writes psql's input from `feed` on `stdin` (blocking); see [`run_client`]. `psql` ends psql.
fn write_feed(feed: Feed, stdin: Option<ChildStdin>, key: &str, server_major: u32, read: &AtomicU64, quit: &AtomicBool, psql: &Canceller) -> Fed {
    let Some(mut stdin) = stdin else {
        psql.cancel();
        // Dropping `feed` kills a pg_restore.
        return Fed { result: Err(InputError::Write(std::io::Error::other("psql's input could not be opened"))), stdin: None, restore: None };
    };
    let (result, restore) = match feed {
        Feed::File(path) => (restrict::write_input(&path, key, server_major, &mut stdin, read, quit), None),
        Feed::Restore(mut restore) => {
            let mut script = restore.take_stdout();
            let result = match script.as_mut() {
                Some(script) => restrict::write_input_from(script, key, server_major, &mut stdin, quit),
                None => Err(InputError::Read("its output could not be opened".into())),
            };
            if result.is_err() {
                // Ended before its output closes: its end is dbee's doing, never a broken pipe.
                restore.canceller().cancel();
            }
            drop(script);
            // The end of its output: how pg_restore ended decides whether psql may commit.
            (result, Some(restore.wait()))
        }
    };
    if result.is_ok() && restore.as_ref().is_none_or(|r| r.as_ref().is_ok_and(Ended::success)) {
        // The end of its input: psql runs what is left and commits.
        drop(stdin);
        return Fed { result, stdin: None, restore };
    }
    // At the end of its input psql would commit what it read: it is ended first, and its input
    // stays open until then.
    psql.cancel();
    Fed { result, stdin: Some(stdin), restore }
}

/// The client `ask` searches for, in a run folder of its own.
async fn client(ask: &tools::Ask, run_base: &std::path::Path, stop: &Stop) -> Result<(RunDir, Found), Failed> {
    let (ask, base) = (ask.clone(), run_base.to_owned());
    let looking = tokio::task::spawn_blocking(move || {
        let run = RunDir::create(&base);
        if let Ok(run) = &run {
            run.sweep_others();
        }
        let mut looked = tools::look(&search(&ask.env, ask.family), &ask);
        if matches!(ask.need, Need::PgImport { .. }) {
            super::inspect::restore_named(&mut looked.state);
        }
        (run, looked)
    });
    // A search may take minutes (every candidate is run): a cancel does not wait for it.
    let (run, looked) = tokio::select! {
        done = looking => done.map_err(|e| Failed::from(internal(e.to_string())))?,
        () = stop.stopped() => return Err(cancelled().into()),
    };
    let run = run.map_err(|e| Failed::from(crate::cmd::bad(format!("dbee's run folder could not be made: {e}"))))?;
    let Some(tool) = looked.tool else {
        return Err(tools::no_tool(looked.state, "import this file").into());
    };
    Ok((run, tool))
}

/// Whether the file goes into a new PostgreSQL database: an archive, or plain SQL (pg_dump's
/// whole, or any other); not an empty file, not dbee's rows, not another engine's dump.
fn check_file(facts: &Inspected) -> Result<(), EngineError> {
    if facts.empty {
        return Err(empty_file());
    }
    if facts.data_only {
        return Err(rows_only(facts));
    }
    match facts.kind {
        Kind::PgArchive | Kind::Sql => Ok(()),
        Kind::PgSql if facts.complete != Some(true) => Err(dump_incomplete(facts)),
        Kind::PgSql => Ok(()),
        other => Err(not_for(other, DbKind::Postgres)),
    }
}

/// An internal error of the import's job.
fn internal(msg: impl Into<String>) -> EngineError {
    EngineError::Internal { id: "database.import".into(), msg: msg.into() }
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

/// The refusal of a file of nothing or white space only: it holds no dump.
pub(super) fn empty_file() -> EngineError {
    let (why, what) = empty_words();
    DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
        .into_error("The file is empty: it holds no dump; nothing was imported.")
}

/// [`empty_file`]'s why and what to do.
pub(super) fn empty_words() -> (Words, Words) {
    (Words::new("emptyFile", "The file is empty."), Words::new("chooseOtherFile", "Choose the file that holds the dump."))
}

/// The refusal of a file that holds rows only (INSERT or COPY, no table) for an import into a new
/// database or file: the new one has none of the tables the rows go into.
pub(super) fn rows_only(facts: &Inspected) -> EngineError {
    let (why, what) = rows_only_words(facts);
    DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
        .into_error("This file holds rows only, and a new database has no tables for them; nothing was imported.")
}

/// [`rows_only`]'s why and what to do.
pub(super) fn rows_only_words(facts: &Inspected) -> (Words, Words) {
    let made = if facts.tool.as_ref().is_some_and(|(t, _)| t == "dbee") { "rows dbee exported" } else { "rows only" };
    let why =
        Words::new("rowsOnly", format!("This file holds {made}: it makes no tables, so it loads only into a database that already has its tables."));
    let what = Words::new("runInQueryTab", "Run it in a query tab of the database that has these tables.");
    (why, what)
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
    let Some(toc) = read_file(path, inspect::toc).await? else {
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

/// An executor's error (of the MySQL-family and SQLite imports) as the command answers it;
/// `made_by`, the tool that made the file.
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
        ExecError::CommitUnknown(error) => {
            db_failed(&DbError::Other(format!("the connection failed during COMMIT, so whether the import committed is unknown: {error}")))
        }
    }
}
