//! `database.import` into a new MySQL or MariaDB database: the family's own client (`mysql` beside
//! `mysqldump`, `mariadb` beside `mariadb-dump`, found as `database.findTools` finds tools) runs
//! the file. dbee makes the database from a connection of its own (the control connection), starts
//! the client on it with every switch it has that turns off its own commands and its reading of
//! local files ([`mysql::client_args`]), and writes the file to the client's standard input as it
//! is, unpacked when it is gzip ([`mysql::feed`]). dbee does not read the file's statements: they
//! run as SQL with the rights of the connection's user, a `DEFINER=` as written. A file whose head
//! names a database of its own (a `USE`, a `CREATE DATABASE`, the dump tools'
//! `-- Current Database:` of a `--databases` dump) is refused before anything is made: the client
//! would write there, not into the new database. A `USE` past the head runs as written.
//!
//! MySQL commits each statement as it runs, so the new database itself is the guard: it is dropped
//! again when the client fails or the import is cancelled. A cancel ends the client, then every
//! session of the connection's user that the server lists in the new database (`KILL`), so no
//! statement of the file runs after it, then drops the database. When the control connection
//! itself was lost meanwhile, the drop goes through a new one.
//!
//! When dbee itself ends between the `CREATE DATABASE` and the drop (a crash, a killed process,
//! the machine off), the new database stays, part loaded, under the name the user gave. It is
//! not looked for at the next connect: nothing but that name tells it from a database the user
//! made, and dropping a database on a guess could take one in use. The user drops it.

use std::path::PathBuf;
use std::sync::Arc;

use dbee_config::{ALLOW_PUBLIC_KEY, ConnectionConfig, DbKind};
use dbee_driver::transfer::{Progress, Step};
use dbee_driver::{Connection, DbError, Limits, Purpose, QUERY_LIMITS};
use dbee_dump::command::ToolCommand;
use dbee_dump::command::mysql::{self, FORWARD_ACCEPTS, FeedError, MyTarget};
use dbee_dump::inspect::{Inspected, Kind};
use dbee_dump::run::{self, Cause, Ended};
use dbee_dump::secrets::RunDir;
use dbee_dump::tls::{MyTls, ToolTls, tls_plan};
use dbee_dump::tools::{Found, Version, search};
use dbee_ssh::Tunnel;
use serde_json::json;

use super::export::{command_failed, forward_refused, password_unfit};
use super::import::rows_only;
use super::inspect::{dump_incomplete, not_for, read_failed};
use super::{DatabaseError, ToolFailed, Versions, tools};
use crate::jobs::Stop;
use crate::transfers::side::SideConnect;
use crate::transfers::{Failed, Words, blocking, cancelled, db_failed, file_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

/// The longest database name MySQL and MariaDB take, in characters.
const NAME_CHARS: usize = 64;

/// The most sessions `SHOW PROCESSLIST` is read for when the new database's are ended.
const SESSIONS_READ: Limits = Limits { max_rows: 10_000, max_bytes: 4 * 1024 * 1024 };

/// What the command decided, for the job.
pub(super) struct NewDatabase {
    pub connection: ConnectionId,
    pub path: PathBuf,
    pub name: String,
    /// MySQL or MariaDB: which family the connection is.
    pub kind: DbKind,
}

/// What the client is started with, taken from the connection on the command's turn.
struct Client {
    config: ConnectionConfig,
    password: String,
    tunnel: Option<Arc<Tunnel>>,
    /// The search for the client: the export's, for an import ([`dbee_dump::tools::Need::Import`]).
    ask: tools::Ask,
    /// Where the run's folder (the option file with the password) is made.
    run_base: PathBuf,
}

/// A database name as MySQL reads a backquoted identifier.
fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Checks a new database's name: what MySQL and MariaDB take as one, its length counted in
/// characters, not bytes.
pub(super) fn check_name(name: &str) -> Result<(), EngineError> {
    if name.is_empty() {
        return Err(super::bad_name("`name` must name the new database"));
    }
    if name.contains('\0') {
        return Err(super::bad_name("`name` holds a NUL character, which MySQL and MariaDB do not take in a database name"));
    }
    let chars = name.chars().count();
    if chars > NAME_CHARS {
        return Err(super::bad_name(format!("`name` is {chars} characters; MySQL and MariaDB take at most {NAME_CHARS}")));
    }
    if name.ends_with(' ') {
        return Err(super::bad_name("`name` ends with a space, which MySQL and MariaDB do not take in a database name"));
    }
    if name.contains('/') || name.contains('\\') || name.contains('.') {
        return Err(super::bad_name("`name` holds `/`, `\\` or `.`, which MySQL and MariaDB do not take in a database name"));
    }
    Ok(())
}

/// Starts the import job; the command answers `Started` at once. What can be refused without the
/// file or a tool is refused here: an isolated run's target (the client connects itself, as the
/// export's tool does), a password the client's option file cannot hold.
pub(super) fn start(s: &mut Session, plan: NewDatabase) -> Result<Outcome, EngineError> {
    s.browse(Which::Id(plan.connection))?;
    let c = s.state.connection(Which::Id(plan.connection)).ok_or_else(|| crate::cmd::disabled(crate::cmd::NOT_CONNECTED))?;
    crate::allowed::check(s.allowed_targets.as_deref(), &c.config)?;
    let password = c.credentials.password.clone().unwrap_or_default();
    if dbee_dump::secrets::my_cnf_text(&password).is_err() {
        return Err(password_unfit());
    }
    let (config, tunnel) = (c.config.clone(), c.tunnel.clone());
    let ask = tools::export_ask(s, plan.connection, false).ok_or_else(|| crate::cmd::disabled(crate::cmd::NOT_CONNECTED))?;
    let ask = tools::Ask { need: ask.need.plain_import(), ..ask };
    let run_base = s.allowed_dirs.as_ref().and_then(|d| d.first().cloned()).unwrap_or_else(dbee_dump::secrets::run_base);
    let client = Client { config, password, tunnel, ask, run_base };
    let control = SideConnect::of(s, plan.connection)?;
    let reconnect = SideConnect::of(s, plan.connection)?;
    let size = std::fs::metadata(&plan.path).ok().map(|m| m.len());
    let (t, stop, progress) = super::import_started(plan.connection, Some(plan.name.clone()), plan.path.clone(), size);
    let work = move |_: crate::JobId| async move { run(plan, client, [control, reconnect], &stop, &progress).await };
    let job = crate::transfers::start(s, "database.import", t, work, |_| {});
    Ok(Outcome::Started(job))
}

/// `sides`: the control connection, and a second one, opened only when the first was lost before
/// the drop.
async fn run(plan: NewDatabase, client: Client, sides: [SideConnect; 2], stop: &Stop, progress: &Arc<Progress>) -> Result<Json, Failed> {
    let [control, reconnect] = sides;
    let facts = super::import::inspected(&plan.path, stop).await?;
    check_file(&facts, plan.kind)?;
    let (run, found) = find_client(&client, stop).await?;
    let tls = client_tls(&client, &found)?;
    let browse = control.open(Purpose::Browse, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    let made = format!("CREATE DATABASE {}", quoted(&plan.name));
    // Answered with an error when the database exists: then it is not this import's, and nothing
    // drops it.
    browse.run_untyped(&made, QUERY_LIMITS).await.map_err(|e| db_failed(&e))?;
    let ran = load(&plan, &client, &facts, run, &found, &tls, browse.as_ref(), stop, progress).await;
    match ran {
        Ok(done) => Ok(done),
        Err(e) => {
            progress.set_step(Some(Step::Cleaning));
            if drop_new(&plan.name, &client.config.user, browse, reconnect).await { Err(e) } else { Err(super::left_behind(e, &plan.name)) }
        }
    }
}

/// The client to run, found as `database.findTools` finds tools (each candidate's client beside
/// it, the one with the switches), and the run's folder; the tool state's refusal or
/// `toolMissing` when no client may run.
async fn find_client(client: &Client, stop: &Stop) -> Result<(RunDir, Found), Failed> {
    let (ask, base) = (client.ask.clone(), client.run_base.clone());
    let looking = blocking(move || {
        let run = RunDir::create(&base);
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
    let run = run.map_err(|e| Failed::from(file_failed(&client.run_base, e.to_string())))?;
    let Some(found) = looked.tool else {
        return Err(tools::no_tool(looked.state, "import this file").into());
    };
    Ok((run, found))
}

/// The client's TLS arguments, or why it may not run with the connection's TLS settings.
fn client_tls(client: &Client, found: &Found) -> Result<MyTls, Failed> {
    let version = client.ask.need.version_of(found).unwrap_or(Version { major: 0, minor: 0, patch: 0 });
    let input = tools::tls_input(&client.ask, found, version, client.config.option_on(ALLOW_PUBLIC_KEY.id));
    match tls_plan(&input) {
        Ok(ToolTls::My(tls)) => Ok(tls),
        Ok(ToolTls::Libpq(_)) => Err(super::bad("a MySQL-family client was planned with libpq's TLS").into()),
        Err(refusal) => Err(tools::tls_refused(refusal, client.ask.need.tool()).into()),
    }
}

/// Drops the new database of a failed load, first ending the sessions of `user` still in it. When
/// the control connection fails at it (the server ended it meanwhile, which the client learns only
/// when it next speaks), the two run again on a connection opened for it. Whether the database is
/// gone. Only a database the import made comes here: `CREATE DATABASE` fails on an existing name,
/// and nothing is dropped then.
async fn drop_new(name: &str, user: &str, browse: Arc<dyn Connection>, reconnect: SideConnect) -> bool {
    if !browse.is_closed() && end_and_drop(browse.as_ref(), name, user).await.is_ok() {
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
    match end_and_drop(conn.as_ref(), name, user).await {
        Ok(()) => true,
        Err(d) => {
            log::warn!("the new database of a failed import could not be dropped: {}", d.code());
            false
        }
    }
}

/// `KILL` for every session of `user` the server lists in database `name` (`SHOW PROCESSLIST`:
/// the client's, which may still run a statement after the client ended; an unknown thread is one
/// that has ended already), then `DROP DATABASE IF EXISTS`.
async fn end_and_drop(conn: &dyn Connection, name: &str, user: &str) -> Result<(), DbError> {
    let listed = conn.run_untyped("SHOW PROCESSLIST", SESSIONS_READ).await?;
    // Its columns: Id, User, Host, db, Command, …
    let ids = listed.rows.iter().filter_map(|row| {
        let cell = |i: usize| row.get(i).and_then(Option::as_deref);
        (cell(1) == Some(user) && cell(3) == Some(name)).then(|| cell(0)?.parse::<u64>().ok()).flatten()
    });
    for id in ids {
        if let Err(e) = conn.run_untyped(&format!("KILL {id}"), QUERY_LIMITS).await
            && conn.is_closed()
        {
            return Err(e);
        }
    }
    conn.run_untyped(&format!("DROP DATABASE IF EXISTS {}", quoted(name)), QUERY_LIMITS).await.map(|_| ())
}

/// Whether the file can be imported into a new `kind` database, or why not: a MySQL-family dump
/// that ends as its tool ends one, or SQL no known tool made; not an empty file, not rows alone,
/// not one whose head names a database of its own, not another engine's dump.
fn check_file(facts: &Inspected, kind: DbKind) -> Result<(), EngineError> {
    if facts.empty {
        return Err(super::import::empty_file());
    }
    let runs_here = matches!(facts.kind, Kind::MysqlSql | Kind::MariadbSql | Kind::Sql);
    if facts.data_only && runs_here {
        return Err(rows_only(facts));
    }
    if let Some(named) = facts.names_database.as_ref().filter(|_| runs_here) {
        return Err(super::import::names_database(named));
    }
    match facts.kind {
        Kind::MysqlSql | Kind::MariadbSql if facts.complete != Some(true) => Err(dump_incomplete(facts)),
        Kind::MysqlSql | Kind::MariadbSql | Kind::Sql => Ok(()),
        other => Err(not_for(other, kind)),
    }
}

/// Runs the client into the new database: starts it (through SSH on a loopback forward that, on
/// Linux, admits only it), writes the file to it from a thread, and waits for it; on a stop ends
/// it.
#[allow(clippy::too_many_arguments)]
async fn load(
    plan: &NewDatabase,
    client: &Client,
    facts: &Inspected,
    run: RunDir,
    found: &Found,
    tls: &MyTls,
    browse: &dyn Connection,
    stop: &Stop,
    progress: &Arc<Progress>,
) -> Result<Json, Failed> {
    if stop.is_set() {
        return Err(cancelled().into());
    }
    // The switches are the client's own family's (a chosen client is of the connection's).
    let Some((program, Some(family))) = found.client().map(|c| (c.program().to_path_buf(), c.reported.as_ref().map(|r| r.family))) else {
        return Err(super::bad("the client found has no version").into());
    };
    let (host, port) = (client.config.host.as_str(), client.config.port);
    // Through SSH: a port on loopback forwarded to the configured host as the SSH server resolves
    // it. On Linux it admits the client's process only; elsewhere any local connection.
    let forward = match &client.tunnel {
        Some(tunnel) => {
            Some(tunnel.forward(host, port, FORWARD_ACCEPTS).await.map_err(|e| Failed::from(forward_refused(host, port, &e.to_string())))?)
        }
        None => None,
    };
    let target = MyTarget { host, port, forward: forward.as_ref().map(|f| f.addr.port()), user: &client.config.user };
    let mut cmd = ToolCommand::new(program, &run);
    let built = mysql::connect(&mut cmd, &run, &target, &client.password, tls).and_then(|()| mysql::client_args(&mut cmd, family, &plan.name));
    if let Err(e) = built {
        return Err(command_failed(e));
    }
    let shown = cmd.shown();
    let mut running = run::start(cmd, run::Limits::default(), None).map_err(|e| Failed::from(super::bad(e.to_string())))?;
    if let Some(forward) = &forward {
        forward.admit_only(running.pid());
    }
    let canceller = running.canceller();
    let input = running.take_stdin();
    let (path, gzip, counted, on_bad_file) = (plan.path.clone(), facts.compressed, Arc::clone(progress), running.canceller());
    let feeding = tokio::task::spawn_blocking(move || {
        let mut input = input.ok_or_else(|| FeedError::Write(std::io::Error::other("the client's input could not be written")))?;
        let fed = mysql::feed(&path, gzip, &mut input, &counted.bytes);
        // The client must not take what it got for the whole file: it is ended before its input is.
        if matches!(fed, Err(FeedError::Read(_))) {
            on_bad_file.cancel();
        }
        drop(input);
        fed
    });
    let mut waiting = std::pin::pin!(tokio::task::spawn_blocking(move || running.wait()));
    let ended = tokio::select! {
        biased;
        ended = &mut waiting => ended,
        () = stop.stopped() => {
            progress.set_step(Some(Step::Cleaning));
            canceller.cancel();
            (&mut waiting).await
        }
    };
    let fed = feeding.await;
    // Why the SSH server did not carry the client's connection, if it did not: the client says
    // only that it could not connect.
    let refused = forward.as_ref().and_then(dbee_ssh::Forward::error);
    // The client has ended: the forward and the password file go now.
    drop(forward);
    drop(run);
    let ended = ended.map_err(|e| Failed::from(super::bad(e.to_string())))?.map_err(|e| Failed::from(super::bad(e.to_string())))?;
    log::info!("{} ended: {:?} after {} ms", ended.tool, ended.exit, ended.elapsed.as_millis());
    if let Ok(Err(FeedError::Read(e))) = &fed {
        return Err(read_failed(plan.path.clone(), e.to_string()).into());
    }
    if ended.cancelled || stop.is_set() {
        return Err(cancelled().into());
    }
    if !ended.success() {
        return Err(match refused {
            Some(e) => Failed::from(forward_refused(host, port, &e.to_string())),
            None => client_failed(&ended, shown, versions(facts, browse)),
        });
    }
    // A client that ended well but stopped reading its input did not run the whole file.
    let unread = match &fed {
        Ok(Ok(())) => None,
        Ok(Err(FeedError::Write(e) | FeedError::Read(e))) => Some(e.to_string()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(e) = unread {
        let failed = super::import::internal(format!("{} ended before it read the whole file: {e}", ended.tool));
        return Err(Failed(Box::new((failed, Some((shown, ended.lines.join("\n"), ended.dropped))))));
    }
    let note = tls.note.map(|n| Words::new(n.code(), n.sentence(client.ask.need.tool())));
    Ok(json!({
        "database": plan.name,
        "path": plan.path,
        "tool": tools::chosen_for(found, &client.ask.need),
        "warnings": [],
        "tlsNote": note,
    }))
}

/// What an error 1227 (a statement that needs rights the account lacks) says of a `DEFINER=`, by
/// the rights the server names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// The right to name another account as a definer: `SET_USER_ID` (MySQL 8.0),
    /// `SET_ANY_DEFINER` (newer MySQL), `SET USER` (MariaDB).
    Definer,
    /// `SUPER` alone, which MySQL 5.7 names for a definer and for a setting alike (MariaDB for
    /// some settings): either.
    DefinerOrSetting,
}

impl Refused {
    /// What a failed import adds to the server's line.
    fn words(self) -> &'static str {
        match self {
            Refused::Definer => {
                " The file names another account than yours as a DEFINER=, which only an account with that privilege may do: import the file as such an account, or remove its DEFINER= clauses."
            }
            Refused::DefinerOrSetting => {
                " The file names another account than yours as a DEFINER=, or changes a server setting, which only an account with that privilege may do: import the file as such an account, or remove that clause or statement."
            }
        }
    }
}

/// `toolFailed` for a client that ended with an error: its error line (`ERROR 1146 (42S02) at line
/// 55: …`) as the message, the cause the matcher knows, and when the file was made on another
/// server than this one, both (`versions`); its command line and output for `lastTransfer`.
fn client_failed(ended: &Ended, shown: String, versions: Option<Versions>) -> Failed {
    // MariaDB's client prints the failing statement before its error line: only the client's
    // error lines (`ERROR <code> …`) say what failed, never words of the statement.
    let errors: Vec<String> = ended.lines.iter().filter(|l| l.starts_with("ERROR ")).cloned().collect();
    let (first_line, classified) = match errors.first() {
        Some(first) => (first.clone(), run::classify(&errors)),
        None => (ended.first_line(), ended.known()),
    };
    let refused = if classified.is_none() { definer_refused(&first_line) } else { None };
    let known = if refused == Some(Refused::Definer) { Some(Cause::DefinerNotAllowed) } else { classified.as_ref().map(|c| c.cause) };
    let mut message = if first_line.is_empty() { format!("{} failed", ended.tool) } else { first_line.clone() };
    // What follows the line is sentences of their own; the client's line ends without a full stop.
    if (refused.is_some() || versions.is_some()) && !message.ends_with('.') {
        message.push('.');
    }
    if let Some(refused) = refused {
        message.push_str(refused.words());
    }
    if let Some(v) = &versions {
        message.push_str(&format!(" The file was made from {}; this server is {}.", v.file, v.server));
    }
    let data =
        ToolFailed { tool: ended.tool.clone(), exit: ended.exit.code(), first_line, known, object: classified.and_then(|c| c.object), versions };
    Failed(Box::new((DatabaseError::ToolFailed(data).into_error(message), Some((shown, ended.lines.join("\n"), ended.dropped)))))
}

/// What the client's error `line` says of a `DEFINER=`: an error 1227 that names the right to set
/// another account as a definer, or `SUPER` alone; nothing for any other line, a 1227 naming the
/// rights of a setting among them.
fn definer_refused(line: &str) -> Option<Refused> {
    if !line.starts_with("ERROR 1227 ") {
        None
    } else if ["SET_USER_ID", "SET_ANY_DEFINER", "SET USER"].iter().any(|r| line.contains(r)) {
        Some(Refused::Definer)
    } else if line.contains(" the SUPER privilege(s) ") {
        Some(Refused::DefinerOrSetting)
    } else {
        None
    }
}

/// The file's server and this one, `("MySQL 8.0.46", "MySQL 5.7.44")`, when they differ.
fn versions(facts: &Inspected, browse: &dyn Connection) -> Option<Versions> {
    let info = browse.info();
    let file = format!("{} {}", facts.engine?, plain_version(facts.server_version.as_deref()?));
    let server = format!("{} {}", info.product, plain_version(&info.version));
    (file != server).then_some(Versions { file, server })
}

/// A server's version number without what MySQL's tools and MariaDB put around it:
/// `5.5.5-10.11.19-MariaDB-ubu2204` (MariaDB as `mysqldump` reads it) is `10.11.19`.
fn plain_version(v: &str) -> &str {
    let v = v.strip_prefix("5.5.5-").unwrap_or(v);
    v.split('-').next().unwrap_or(v)
}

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
        // Each refusal names the param it is about, PostgreSQL's too.
        for refused in [check_name("a.b"), super::super::import::check_name(&"x".repeat(64))] {
            assert_eq!(refused.map_err(|e| e.data()["param"].clone()), Err(json!("name")));
        }
    }

    #[test]
    fn a_version_as_the_tools_write_it_is_the_servers_number() {
        assert_eq!(plain_version("5.5.5-10.11.19-MariaDB-ubu2204"), "10.11.19");
        assert_eq!(plain_version("13.0.2-MariaDB-ubu2604"), "13.0.2");
        assert_eq!(plain_version("8.0.46"), "8.0.46");
    }

    /// Error 1227 in the words of MySQL 5.7, 8.0 and 26.10 and MariaDB 10.11 and 13.0: the rights
    /// to set a definer are a definer; `SUPER` alone (everything on MySQL 5.7, `general_log` on
    /// MariaDB) is either; the rights of a setting (`SET GLOBAL`, `SQL_LOG_BIN`) are neither.
    #[test]
    fn a_definer_refusal_is_known_by_the_rights_it_names() {
        let line = |rights: &str| {
            format!("ERROR 1227 (42000) at line 3: Access denied; you need (at least one of) the {rights} privilege(s) for this operation")
        };
        for rights in ["SUPER or SET_USER_ID", "SUPER or SET_ANY_DEFINER", "SUPER, SET USER", "SET USER"] {
            assert_eq!(definer_refused(&line(rights)), Some(Refused::Definer), "{rights}");
        }
        assert_eq!(definer_refused(&line("SUPER")), Some(Refused::DefinerOrSetting));
        for rights in [
            "SUPER or SYSTEM_VARIABLES_ADMIN",
            "SUPER, SYSTEM_VARIABLES_ADMIN or SESSION_VARIABLES_ADMIN",
            "SUPER, CONNECTION ADMIN",
            "CONNECTION ADMIN",
            "SUPER, BINLOG ADMIN",
            "BINLOG ADMIN",
            "SHUTDOWN",
        ] {
            assert_eq!(definer_refused(&line(rights)), None, "{rights}");
        }
        assert_eq!(definer_refused("ERROR 1146 (42S02) at line 3: Table 'x.SET_USER_ID' doesn't exist"), None);
    }

    /// What the message adds to the client's line, which ends without a full stop, are sentences
    /// of their own.
    #[test]
    fn what_a_failure_adds_to_the_clients_line_is_its_own_sentence() {
        let line = "ERROR 1227 (42000) at line 3: Access denied; you need (at least one of) the SUPER or SET_USER_ID privilege(s) for this operation";
        let ended = Ended {
            tool: "mysql".into(),
            exit: run::Exit::Code(1),
            lines: vec![line.into()],
            dropped: 0,
            cancelled: false,
            elapsed: std::time::Duration::ZERO,
        };
        let versions = Versions { file: "MySQL 8.0.46".into(), server: "MySQL 5.7.44".into() };
        let said = client_failed(&ended, String::new(), Some(versions)).0.0.to_string();
        let added = Refused::Definer.words();
        assert_eq!(said, format!("{line}.{added} The file was made from MySQL 8.0.46; this server is MySQL 5.7.44."));
    }
}
