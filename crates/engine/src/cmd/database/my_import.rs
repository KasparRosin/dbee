//! `database.import` into a new MySQL or MariaDB database: the file's statements run through
//! dbee's own connection to the database it made ([`dbee_dump::exec`]), checked by the MySQL
//! dump allowlist ([`dbee_dump::exec_mysql`]). No client tool runs.
//!
//! MySQL commits each statement as it runs, so the new database itself is the guard: made first
//! from a connection of dbee's own (the control connection), loaded through a second one opened
//! on it (the load connection), and dropped again when the load fails, is refused or is
//! cancelled. A cancel stops the running statement and then ends the load connection by its id
//! (`KILL`) before the drop, so no statement of the file runs after it. When the control
//! connection itself was lost meanwhile, the drop goes through a new one.
//!
//! When dbee itself ends between the `CREATE DATABASE` and the drop (a crash, a killed process,
//! the machine off), the new database stays, part loaded, under the name the user gave. It is
//! not looked for at the next connect: nothing but that name tells it from a database the user
//! made, and dropping a database on a guess could take one in use. The user drops it.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_config::DbKind;
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{ApplyGate, Connection, Purpose, QUERY_LIMITS};
use dbee_dump::exec::{self, Exec, ExecError};
use dbee_dump::exec_mysql::MysqlFilter;
use dbee_dump::inspect::{self, Inspected, Kind};
use dbee_sql::dumpfilter::trailer::Maker;
use serde_json::json;

use super::import::{exec_failed, rows_only};
use super::inspect::{mismatch, read_failed};
use super::{DatabaseError, MadeBy};
use crate::jobs::Stop;
use crate::transfers::side::SideConnect;
use crate::transfers::{Failed, Started, TransferFrom, TransferKind, Warning, WarningCode, Words, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session};

/// The longest database name MySQL and MariaDB take, in characters.
const NAME_CHARS: usize = 64;

/// The `sql_mode` flags the load turns off at its start: each changes how quotes read, and the
/// allowlist reads quotes as a session without them does.
const QUOTE_FLAGS: [&str; 2] = ["ANSI_QUOTES", "NO_BACKSLASH_ESCAPES"];

/// What the command decided, for the job.
pub(super) struct NewDatabase {
    pub connection: ConnectionId,
    pub path: PathBuf,
    pub name: String,
    /// MySQL or MariaDB: which family the connection is.
    pub kind: DbKind,
}

/// A database name as MySQL reads a backquoted identifier.
fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Checks a new database's name: what MySQL and MariaDB take as one, its length counted in
/// characters, not bytes.
pub(super) fn check_name(name: &str) -> Result<(), EngineError> {
    if name.is_empty() {
        return Err(super::bad("`name` must name the new database"));
    }
    if name.contains('\0') {
        return Err(super::bad("`name` holds a NUL character, which MySQL and MariaDB do not take in a database name"));
    }
    let chars = name.chars().count();
    if chars > NAME_CHARS {
        return Err(super::bad(format!("`name` is {chars} characters; MySQL and MariaDB take at most {NAME_CHARS}")));
    }
    if name.ends_with(' ') {
        return Err(super::bad("`name` ends with a space, which MySQL and MariaDB do not take in a database name"));
    }
    if name.contains('/') || name.contains('\\') || name.contains('.') {
        return Err(super::bad("`name` holds `/`, `\\` or `.`, which MySQL and MariaDB do not take in a database name"));
    }
    Ok(())
}

/// Starts the import job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: NewDatabase) -> Result<Outcome, EngineError> {
    s.browse(crate::Which::Id(plan.connection))?;
    let control = SideConnect::of(s, plan.connection)?;
    let target = SideConnect::of(s, plan.connection)?.with_database(&plan.name);
    let reconnect = SideConnect::of(s, plan.connection)?;
    let size = std::fs::metadata(&plan.path).ok().map(|m| m.len());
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
    let work = move |_: crate::JobId| async move { run(plan, [control, target, reconnect], &stop, &progress).await };
    let job = crate::transfers::start(s, "database.import", t, work, |_| {});
    Ok(Outcome::Started(job))
}

/// `sides`: the control connection, the load connection (on the new database) and a second
/// control connection, opened only when the first was lost before the drop.
async fn run(plan: NewDatabase, sides: [SideConnect; 3], stop: &Stop, progress: &Progress) -> Result<Json, Failed> {
    let [control, target, reconnect] = sides;
    let file = plan.path.clone();
    let read = match tokio::task::spawn_blocking(move || inspect::inspect(&file)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let facts = read.map_err(|os| read_failed(plan.path.clone(), os))?;
    check_file(&facts, plan.kind)?;
    let browse = control.open(Purpose::Browse, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let others = databases(browse.as_ref()).await?;
    let made = format!("CREATE DATABASE {}", quoted(&plan.name));
    // Answered with an error when the database exists: then it is not this import's, and nothing
    // drops it.
    browse.run_untyped(&made, QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let mut load_id = None;
    let ran = into_new(&plan, &facts, others, target, browse.as_ref(), &mut load_id, stop, progress).await;
    match ran {
        Ok(done) => Ok(done),
        Err(e) => {
            progress.set_step(Some(Step::Cleaning));
            if drop_new(&plan.name, browse, reconnect, load_id).await { Err(e) } else { Err(left_behind(e, &plan.name)) }
        }
    }
}

/// `failed`, saying that the new database `name` is still on the server (`leftDatabase`): its drop
/// after the failure did not go through, and it holds what loaded before the failure.
fn left_behind(mut failed: Failed, name: &str) -> Failed {
    if let EngineError::Db { message, data, .. } = &mut failed.0.0 {
        let before = message.strip_suffix("; nothing was imported.").unwrap_or(message.trim_end_matches('.')).to_owned();
        *message = format!(
            "{before}. The new database {name} could not be dropped after that and is still on the server, with what loaded before it: look at it, then drop it."
        );
        if !data.is_object() {
            *data = json!({});
        }
        if let Some(o) = data.as_object_mut() {
            o.insert("leftDatabase".into(), json!(name));
        }
    }
    failed
}

/// Drops the new database of a failed load, first ending the load connection (`load_id`) if it
/// is still there. When the control connection fails at it (the server ended it meanwhile, which
/// the client learns only when it next speaks), the two run again on a connection opened for it.
/// Whether the database is gone.
async fn drop_new(name: &str, browse: Arc<dyn Connection>, reconnect: SideConnect, load_id: Option<u64>) -> bool {
    if !browse.is_closed() && end_and_drop(browse.as_ref(), name, load_id).await.is_ok() {
        return true;
    }
    // The job's stop is set on a cancel; the drop must still connect.
    let conn = match reconnect.open(Purpose::Browse, &Stop::default()).await {
        Ok(c) => c,
        Err(e) => {
            log::warn!("the new database of a failed import could not be dropped: no connection ({})", e.into_db_error());
            return false;
        }
    };
    match end_and_drop(conn.as_ref(), name, load_id).await {
        Ok(()) => true,
        Err(d) => {
            log::warn!("the new database of a failed import could not be dropped: {}", d.code());
            false
        }
    }
}

/// `KILL <load_id>` (an unknown thread is one that has ended already: nothing to end), then
/// `DROP DATABASE IF EXISTS`.
async fn end_and_drop(conn: &dyn Connection, name: &str, load_id: Option<u64>) -> Result<(), dbee_driver::DbError> {
    if let Some(id) = load_id
        && let Err(e) = conn.run_untyped(&format!("KILL {id}"), QUERY_LIMITS).await
        && conn.is_closed()
    {
        return Err(e);
    }
    conn.run_untyped(&format!("DROP DATABASE IF EXISTS {}", quoted(name)), QUERY_LIMITS).await.map(|_| ())
}

/// Every database of the server the login can see.
async fn databases(conn: &dyn Connection) -> Result<Vec<String>, EngineError> {
    let r = conn.run_untyped("SELECT schema_name FROM information_schema.schemata", QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    Ok(r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect())
}

/// Whether the file is a whole MySQL-family dump with tables, or why it cannot be imported.
fn check_file(facts: &Inspected, kind: DbKind) -> Result<(), EngineError> {
    if facts.data_only && matches!(facts.kind, Kind::MysqlSql | Kind::MariadbSql | Kind::Sql) {
        return Err(rows_only(facts));
    }
    match facts.kind {
        Kind::MysqlSql | Kind::MariadbSql => {}
        Kind::Sql => {
            let why = Words::new("unknownMaker", "No known tool made this file, so dbee cannot tell whether it is complete.");
            let what = Words::new("useDumpTool", "Export the database again with mysqldump, mariadb-dump or dbee.");
            return Err(DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
                .into_error("No known tool made this file; nothing was imported."));
        }
        other => {
            let (why, _) = mismatch(other, kind);
            let file_kind = super::inspect::dump_kind(other);
            let connection_kind = if kind == DbKind::MariaDb { "mariadb" } else { "mysql" };
            return Err(DatabaseError::DumpMismatch { file_kind, connection_kind: connection_kind.into() }.into_error(why.message));
        }
    }
    if facts.complete != Some(true) {
        return Err(DatabaseError::DumpIncomplete { made_by: made_by(facts) }
            .into_error("The file ends early: it has no end mark, so it was cut; nothing was imported."));
    }
    Ok(())
}

fn made_by(facts: &Inspected) -> MadeBy {
    facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
async fn into_new(
    plan: &NewDatabase,
    facts: &Inspected,
    others: Vec<String>,
    target: SideConnect,
    browse: &dyn Connection,
    load_id: &mut Option<u64>,
    stop: &Stop,
    progress: &Progress,
) -> Result<Json, Failed> {
    let conn = target.open(Purpose::Query, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let id = conn.scalar_u64("SELECT CONNECTION_ID()").await.map_err(|e| db_failed(&e))?;
    *load_id = Some(id);
    plain_quotes(conn.as_ref()).await?;
    reads_as_the_allowlist(conn.as_ref()).await?;
    let mut filter = MysqlFilter::new(&plan.name, others, facts.database.clone());
    let gate = ApplyGate::default();
    let x = Exec { conn: conn.as_ref(), file: &plan.path, maker: Maker::MysqlDump, filter: &mut filter, progress, gate: &gate };
    let mut running = Box::pin(exec::run(x));
    let ran = tokio::select! {
        biased;
        ran = &mut running => ran,
        () = stop.stopped() => {
            gate.cancel();
            if conn.canceller().cancel().await.is_err() {
                log::info!("a cancel request was not delivered");
            }
            // Ends the load connection on the server, so that nothing of the file runs after the
            // cancel, whatever the statement in flight does.
            let _ = browse.run_untyped(&format!("KILL {id}"), QUERY_LIMITS).await;
            let _ = (&mut running).await;
            Err(ExecError::Cancelled)
        }
    };
    drop(running);
    let done = match ran {
        Ok(done) => done,
        Err(e) => {
            conn.close().await;
            return Err(failed(e, plan, facts, browse).into());
        }
    };
    conn.close().await;
    progress.bytes.store(std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    Ok(json!({
        "into": "new",
        "database": plan.name,
        "path": plan.path,
        "statements": done.statements,
        "rows": done.rows,
        "warnings": repointed_warning(filter.repointed(), &plan.name, facts.database.as_deref()),
        "tool": Json::Null,
        "replaced": Json::Null,
    }))
}

/// The warning that `n` column defaults now read the new database's sequences, when any do.
fn repointed_warning((n, table): (u64, Option<&str>), new: &str, own: Option<&str>) -> Vec<Warning> {
    if n == 0 {
        return Vec::new();
    }
    let own = own.unwrap_or("the file's own database");
    let what = if n == 1 { "1 column default".to_owned() } else { format!("{n} column defaults") };
    let message = format!("{what} read a sequence of {own}; in {new} they read its sequence of the same name.");
    vec![Warning { code: WarningCode::DefaultsRepointed, object: table.map(str::to_owned), message }]
}

/// Turns off the `sql_mode` flags of [`QUOTE_FLAGS`] in the load's session, when the server's
/// default has them: the file's own `sql_mode` lines may not turn them on again.
async fn plain_quotes(conn: &dyn Connection) -> Result<(), EngineError> {
    let r = conn.run_untyped("SELECT @@SESSION.sql_mode", QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let mode = r.rows.first().and_then(|row| row.first()).cloned().flatten().unwrap_or_default();
    let flags: Vec<&str> = mode.split(',').map(str::trim).filter(|f| !f.is_empty()).collect();
    if !flags.iter().any(|f| QUOTE_FLAGS.iter().any(|q| f.eq_ignore_ascii_case(q))) {
        return Ok(());
    }
    // The server's own flag names: letters and `_` only, so they stand in a string as they are.
    let kept: Vec<&str> = flags
        .into_iter()
        .filter(|f| !QUOTE_FLAGS.iter().any(|q| f.eq_ignore_ascii_case(q)) && f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .collect();
    let set = format!("SET SESSION sql_mode = '{}'", kept.join(","));
    conn.run_untyped(&set, QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    Ok(())
}

/// The load session as the server reads text before the file's first statement: a mode or a
/// character set the allowlist does not read as the server does is refused before anything runs.
async fn reads_as_the_allowlist(conn: &dyn Connection) -> Result<(), EngineError> {
    let sql = "SELECT @@SESSION.sql_mode, @@SESSION.character_set_client, @@SESSION.character_set_connection, @@SESSION.collation_connection";
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let row = r.rows.into_iter().next().unwrap_or_default();
    let cell = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
    let (mode, client, connection, collation) = (cell(0), cell(1), cell(2), cell(3));
    match dbee_sql::dumpfilter::mysql::session_refused(&mode, &[&client, &connection, &collation]) {
        Some(why) => {
            let words = Words::new("notAllowed", format!("{why}."));
            let what =
                Words::new("serverSettings", "Set the account's or the server's sql_mode and character set to the defaults, and import again.");
            Err(DatabaseError::DumpRefused { why: words, object: None, statement: None, line: None, what_to_do: what }
                .into_error(format!("The new database's session would read the file otherwise than dbee checks it: {why}; nothing was imported.")))
        }
        None => Ok(()),
    }
}

/// The executor's error as the command answers it; a server's refusal of a statement names the
/// server the file was made from and this one, when they differ, as the likely reason.
fn failed(e: ExecError, plan: &NewDatabase, facts: &Inspected, browse: &dyn Connection) -> EngineError {
    let tool = match facts.kind {
        Kind::MariadbSql => "mariadb-dump",
        _ => "mysqldump",
    };
    let made = MadeBy { tool: tool.into(), version: facts.tool.as_ref().and_then(|(_, v)| v.clone()) };
    let versions = versions(facts, browse);
    let mut err = exec_failed(e, &plan.path, made);
    if let (EngineError::Db { code: "server", message, .. }, Some((file, server))) = (&mut err, versions) {
        *message = format!("{message} The file was made from {file}; this server is {server}.");
    }
    err
}

/// The file's server and this one, `("MySQL 8.0.46", "MySQL 5.7.44")`, when they differ.
fn versions(facts: &Inspected, browse: &dyn Connection) -> Option<(String, String)> {
    let info = browse.info();
    let file = format!("{} {}", facts.engine?, plain_version(facts.server_version.as_deref()?));
    let server = format!("{} {}", info.product, plain_version(&info.version));
    (file != server).then_some((file, server))
}

/// A server's version number without what MySQL's tools and MariaDB put around it:
/// `5.5.5-10.11.19-MariaDB-ubu2204` (MariaDB as `mysqldump` reads it) is `10.11.19`.
fn plain_version(v: &str) -> &str {
    let v = v.strip_prefix("5.5.5-").unwrap_or(v);
    v.split('-').next().unwrap_or(v)
}

/// A database the import made is dropped here, never one that was there before: `CREATE
/// DATABASE` fails on an existing name, and nothing is dropped then.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_mysql_does_not_take_is_refused() {
        assert!(check_name("shop_copy").is_ok());
        assert!(check_name("ünïcode `quoted` name").is_ok());
        assert!(check_name(&"x".repeat(64)).is_ok());
        assert!(check_name(&"x".repeat(65)).is_err());
        assert!(check_name("trailing ").is_err());
        assert!(check_name("a/b").is_err());
        assert!(check_name("a.b").is_err());
        assert_eq!(quoted("a`b"), "`a``b`");
    }

    #[test]
    fn a_version_as_the_tools_write_it_is_the_servers_number() {
        assert_eq!(plain_version("5.5.5-10.11.19-MariaDB-ubu2204"), "10.11.19");
        assert_eq!(plain_version("13.0.2-MariaDB-ubu2604"), "13.0.2");
        assert_eq!(plain_version("8.0.46"), "8.0.46");
    }
}
