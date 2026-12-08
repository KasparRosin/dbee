//! `database.import` into a new PostgreSQL database by PostgreSQL's own clients. A plain file is
//! run by `psql`, whose input dbee writes behind a `\restrict` of its own
//! ([`dbee_dump::restrict`]): psql runs none of the file's backslash commands, stops at its first
//! error and runs the whole file in one transaction. An archive is restored by `pg_restore`
//! straight into the new database, in one transaction, stopping at its first error, with only
//! the picked tables' entries when tables are picked (`--use-list`). Both connect as the export's
//! `pg_dump` does: the connection's TLS, the password in a file of the run's private folder, and
//! through SSH a loopback forward that serves the client's process only.
//!
//! The new database is made first (from `template0`), from a connection of dbee's own to the
//! server, and dropped again, with any session still in it, when the import fails or is
//! cancelled: a failed import leaves nothing behind.

use std::path::PathBuf;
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
use dbee_dump::run::{self as tool_run, Cause, Ended};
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
    pub connection: ConnectionId,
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
    let (config, tunnel, browse_tls, server) = (c.config.clone(), c.tunnel.clone(), super::export::has_tls(c.info.tls), super::export::server_version(c));
    let ask = tools::export_ask(s, connection, false).ok_or_else(|| crate::cmd::disabled(crate::cmd::NOT_CONNECTED))?;
    let run_base = s.allowed_dirs.as_ref().and_then(|d| d.first().cloned()).unwrap_or_else(std::env::temp_dir);
    let control = SideConnect::of(s, connection)?;
    // psql's progress is the file's bytes read; pg_restore's, its entries.
    let size = std::fs::metadata(&path).ok().filter(|_| !is_archive(&path)).map(|m| m.len());
    let (t, stop, progress) = super::import_started(connection, Some(name.clone()), path.clone(), size);
    let plan = NewDatabase { connection, config, password, tunnel, browse_tls, server, ask, run_base, path, name, keep_owners, tables };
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
    };
    let libpq = match tls_plan(&input) {
        Ok(ToolTls::Libpq(libpq)) => libpq,
        Ok(_) => return Err(internal("a PostgreSQL client was planned with another family's TLS").into()),
        Err(refusal) => return Err(DatabaseError::ToolRefused(tools::tls_words(refusal)).into_error(refusal.why()).into()),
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
    let (cmd, chosen) = if archive {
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
        connect(&mut cmd, &run, &target, &plan.password, &libpq)
            .and_then(|()| restore_args(&mut cmd, &plan.path, plan.keep_owners, list.as_deref()))
            .map_err(super::export::command_failed)?;
        let chosen = ToolChosen { tool: "pg_restore".into(), path: tool.path_of("pg_restore").display().to_string(), ..tools::chosen_of(&tool) };
        progress.set_items_total(Some(match &picked {
            Some(p) => p.list.lines().filter(|l| !l.trim().is_empty() && !l.starts_with(';')).count() as u64,
            None => facts.counts.map_or(0, |c| c.entries),
        }));
        (cmd, chosen)
    } else {
        let program = tool.client().map(|c| c.program().to_path_buf()).ok_or_else(|| internal("the PostgreSQL set has no psql"))?;
        let mut cmd = ToolCommand::new(program, &run);
        psql_args(&mut cmd).and_then(|()| connect(&mut cmd, &run, &target, &plan.password, &libpq)).map_err(super::export::command_failed)?;
        let chosen = tools::chosen_for(&tool, &ask.need).ok_or_else(|| internal("the PostgreSQL set has no psql"))?;
        (cmd, chosen)
    };
    let shown = cmd.shown();
    let feed = if archive { None } else { Some((plan.path.clone(), restrict::new_key().map_err(internal)?, plan.server.major)) };

    let control = control.open(Purpose::Browse, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    // The name holds no NUL (`check_name`), the one thing the quoting refuses.
    let quoted = dbee_sql::Dialect::Postgres.ident(&plan.name).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    // From `template0`, as a restore wants: `template1` may hold objects and settings of its own.
    // A name already taken fails here, before anything of the file runs.
    control.run_untyped(&format!("CREATE DATABASE {quoted} TEMPLATE template0"), QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let ran = run_client(cmd, feed, stop, progress, |pid| {
        if let Some(forward) = &forward {
            forward.admit_only(pid);
        }
    })
    .await;
    // Why the SSH server did not carry the connection, if it did not: the client says only that
    // its connection closed.
    let refused = forward.as_ref().and_then(dbee_ssh::Forward::error);
    // The client has ended: the forward and the password file go now, whatever the outcome.
    drop(forward);
    drop(run);
    let outcome = ran.and_then(|(ended, fed)| {
        log::info!("{} ended: {:?} after {} ms", ended.tool, ended.exit, ended.elapsed.as_millis());
        if stop.is_set() {
            return Err(cancelled().into());
        }
        if let Some(Err(InputError::Read(os))) = &fed {
            return Err(read_failed(plan.path.clone(), os.clone()).into());
        }
        if !ended.success() {
            return Err(match refused {
                Some(e) => Failed::from(super::export::forward_refused(&plan.config.host, plan.config.port, &e.to_string())),
                None => super::export::tool_failed(&ended, shown.clone()),
            });
        }
        if let Some(Err(e)) = &fed {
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

/// Starts the client `cmd`, tells `admit` its process id (the one process the forward then
/// serves), writes its input from `feed` (the plain file and the key, for psql) on a thread of
/// its own, counts a `pg_restore`'s entries from its lines, and waits for it. A stop ends it.
/// Gives how it ended and, for psql, what the writing of its input came to.
async fn run_client(
    cmd: ToolCommand,
    feed: Option<(PathBuf, String, u32)>,
    stop: &Stop,
    progress: &Arc<Progress>,
    admit: impl FnOnce(u32),
) -> Result<(Ended, Option<Result<(), InputError>>), Failed> {
    let counted = Arc::clone(progress);
    let on_line: tool_run::OnLine = Box::new(move |line: &str| {
        if let Some(entry) = restore_progress(line) {
            let done = counted.items_done.load(Ordering::Relaxed).saturating_add(1);
            counted.items_done.store(counted.items_total().map_or(done, |total| done.min(total)), Ordering::Relaxed);
            counted.set_object(Some(entry));
        }
    });
    let on_line = if feed.is_none() { Some(on_line) } else { None };
    let mut running = tool_run::start(cmd, tool_run::Limits::default(), on_line).map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    admit(running.pid());
    let canceller = running.canceller();
    let quit = Arc::new(AtomicBool::new(false));
    let read = Arc::new(AtomicU64::new(0));
    let writing = feed.map(|(path, key, server_major)| {
        let stdin = running.take_stdin();
        let (quit, read, canceller) = (Arc::clone(&quit), Arc::clone(&read), canceller.clone());
        tokio::task::spawn_blocking(move || {
            let Some(mut stdin) = stdin else {
                canceller.cancel();
                return (Err(InputError::Write(std::io::Error::other("psql's input could not be opened"))), None);
            };
            match restrict::write_input(&path, &key, server_major, &mut stdin, &read, &quit) {
                // The end of its input: psql runs what is left and commits.
                Ok(()) => (Ok(()), None),
                // At the end of its input psql would commit what it read: it is ended first, and
                // its input stays open until then.
                Err(e) => {
                    canceller.cancel();
                    (Err(e), Some(stdin))
                }
            }
        })
    });
    let mut wait = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));
    let mut stopping = false;
    let ended = loop {
        tokio::select! {
            ended = &mut wait => break ended,
            () = stop.stopped(), if !stopping => {
                stopping = true;
                progress.set_step(Some(Step::Cleaning));
                quit.store(true, Ordering::Relaxed);
                canceller.cancel();
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {
                progress.bytes.store(read.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
    };
    let fed = match writing {
        Some(w) => {
            let (fed, stdin) = w.await.map_err(|e| Failed::from(internal(e.to_string())))?;
            drop(stdin);
            Some(fed)
        }
        None => None,
    };
    progress.bytes.store(read.load(Ordering::Relaxed), Ordering::Relaxed);
    let ended = ended.map_err(|e| Failed::from(internal(e.to_string())))?.map_err(|e| Failed::from(crate::cmd::bad(e.to_string())))?;
    Ok((ended, fed))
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
/// whole, or any other); not dbee's rows, not another engine's dump.
fn check_file(facts: &Inspected) -> Result<(), EngineError> {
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
