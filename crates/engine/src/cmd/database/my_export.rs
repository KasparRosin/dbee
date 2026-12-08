//! `database.export` on MySQL and MariaDB: the family's own `mysqldump` or `mariadb-dump`,
//! connected to the server directly or through a loopback forward of the connection's SSH tunnel,
//! with TLS by its own options ([`dbee_dump::tls::tls_plan`]). The tool writes plain SQL to its
//! standard output, which the job copies into a [`PartFile`] (on Windows it writes the part file
//! itself, `--result-file`: its standard output would turn line ends into CR LF).
//!
//! A cancel ends the tool, and with it its server session. A finished dump is one whose tool
//! ended 0 and whose file ends with the tool's trailer: text on the tool's error output alone is
//! no failure (it goes to the output DETAILS shows).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_config::ALLOW_PUBLIC_KEY;
use dbee_driver::transfer::Progress;
use dbee_core::ResultSet;
use dbee_driver::{Connection, DbError, Limits, PartFile};
use dbee_dump::command::mysql::{FORWARD_ACCEPTS, MyTarget};
use dbee_dump::command::{ToolCommand, mysql};
use dbee_dump::export::{MyExport, MyObjects, my_dump_args, my_dump_complete, my_progress_table, plugin_dir};
use dbee_dump::secrets::RunDir;
use dbee_dump::tls::{ToolTls, tls_plan};
use dbee_dump::tools::Found;
use dbee_sql::Dialect;
use serde_json::json;

use super::export::{Plan, command_failed, forward_refused, run_tool, tool_failed, wrote_no_export};
use super::tools;
use crate::Json;
use crate::jobs::Stop;
use crate::transfers::side::SideError;
use crate::transfers::{Failed, Warning, WarningCode, Words, blocking, cancelled, file_failed, part_failed};

/// Runs the export of `plan` with `tool`, the run's secrets in `run`; `probe` opens the connection
/// that asks first what the tool would stop at ([`stops`]).
pub(super) async fn run(
    plan: Plan,
    mut e: MyExport,
    tool: Found,
    run: RunDir,
    stop: &Stop,
    progress: &Progress,
    probe: Option<impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send>,
) -> Result<Json, Failed> {
    let ask = plan.ask.as_ref().ok_or_else(|| Failed::from(crate::cmd::bad("no tool search for this connection")))?;
    let family = ask.family;
    let version = tool.reported.as_ref().map(|r| r.version).unwrap_or(plan.server);
    let input = tools::tls_input(ask, &tool, version, plan.config.option_on(ALLOW_PUBLIC_KEY.id));
    let tls = match tls_plan(&input) {
        Ok(ToolTls::My(tls)) => tls,
        Ok(ToolTls::Libpq(_)) => return Err(crate::cmd::bad("a MySQL-family tool was planned with libpq's TLS").into()),
        Err(refusal) => return Err(tools::tls_refused(refusal, ask.need.tool()).into()),
    };
    // What the tool would stop at is left out, each kind with a warning.
    let mut warnings = Vec::new();
    if let Some(conn) = probe {
        let found = tokio::select! {
            found = stops(conn, &plan.database) => found,
            () = stop.stopped() => return Err(cancelled().into()),
        };
        for (objects, warning) in found {
            e.leave_out.push(objects);
            warnings.push(warning);
        }
    }
    if stop.is_set() {
        return Err(cancelled().into());
    }
    let (host, port) = (plan.config.host.as_str(), plan.config.port);
    // Through SSH: a loopback forward to the configured host as the SSH server resolves it, for
    // the tool's one connection only.
    let forward = match &plan.tunnel {
        Some(tunnel) => {
            Some(tunnel.forward(host, port, FORWARD_ACCEPTS).await.map_err(|e| Failed::from(forward_refused(host, port, &e.to_string())))?)
        }
        None => None,
    };
    let target = MyTarget { host, port, forward: forward.as_ref().map(|f| f.addr.port()), user: &plan.config.user };
    let program = tool.program();
    let plugins = plugin_dir(program);
    let mut cmd = ToolCommand::new(program, &run);
    if let Err(e) = mysql::connect(&mut cmd, &run, &target, &plan.password, &tls) {
        return Err(command_failed(e));
    }
    let (path, force, allowed) = (plan.path.clone(), plan.force, plan.allowed_dirs.clone());
    let part = blocking(move || PartFile::create(&path, force, allowed.as_deref())).await?.map_err(|e| part_failed(&plan.path, e))?;
    // On Windows the tool writes the part file itself.
    let result_file = cfg!(windows).then(|| part.part_path().to_path_buf());
    if let Err(e) = my_dump_args(&mut cmd, family, version, &e, &plan.database, plugins.as_deref(), result_file.as_deref()) {
        return Err(command_failed(e));
    }
    let shown = cmd.shown();
    let no_cancel: Option<(std::future::Ready<Result<Arc<dyn Connection>, SideError>>, &str, &str)> = None;
    let r = run_tool(cmd, part, stop, progress, no_cancel, my_progress_table, |pid| {
        if let Some(forward) = &forward {
            forward.admit_only(pid);
        }
    })
    .await;
    // Why the SSH server did not carry the tool's connection, if it did not: the tool says only
    // that it could not connect.
    let refused = forward.as_ref().and_then(dbee_ssh::Forward::error);
    // The tool has ended: the forward and the password file go now.
    drop(forward);
    drop(run);
    let (ended, part, copied, tables) = r?;
    log::info!("{} ended: {:?} after {} ms", ended.tool, ended.exit, ended.elapsed.as_millis());
    if ended.cancelled || stop.is_set() {
        return Err(cancelled().into());
    }
    let copied = match copied {
        Err(os) => return Err(file_failed(&plan.path, os).into()),
        Ok(_) if !ended.success() => {
            return Err(match refused {
                Some(e) => Failed::from(forward_refused(&plan.config.host, plan.config.port, &e.to_string())),
                None => tool_failed(&ended, shown),
            });
        }
        Ok(c) => c,
    };
    if copied.bytes == 0 {
        return Err(wrote_no_export(&ended, shown, &format!("{} ended without an error but wrote nothing.", ended.tool)));
    }
    if !my_dump_complete(&copied.tail) {
        return Err(wrote_no_export(
            &ended,
            shown,
            &format!("{} ended without an error but its file does not end as a complete dump does.", ended.tool),
        ));
    }
    let tables = plan.items.unwrap_or(tables);
    progress.items_done.store(tables, Ordering::Relaxed);
    let dest = blocking(move || part.finish()).await?.map_err(|e| part_failed(&plan.path, e))?;
    let note = tls.note.map(|n| Words::new(n.code(), n.sentence(ask.need.tool())));
    Ok(json!({ "path": dest, "tables": tables, "bytes": copied.bytes, "tool": tools::chosen_of(&tool), "warnings": warnings, "tlsNote": note }))
}

/// What the dump tool would stop at in `database`, each kind with its warning, asked on `conn` with
/// the tool's own statements:
/// - events: `SHOW EVENTS FROM <database>`; the server's refusal (the account lacks EVENT on the
///   database) stops the tool at its own `show events`;
/// - routines: `SHOW FUNCTION STATUS`, then `SHOW PROCEDURE STATUS`, each followed by `SHOW CREATE`
///   of every routine listed, up to the first whose code the server answers as NULL: the tool
///   stops there ("has insufficient privileges to SHOW CREATE …"). MySQL, and MariaDB before its
///   SHOW CREATE ROUTINE right, show a routine's code only to its definer and to an account with
///   a right on every routine's code. The server's refusal of one of these statements stops the
///   tool too.
///
/// Triggers and routines the account may not see the server leaves out of these lists, and the
/// tool leaves them out with no word. When `conn` does not open, nothing is left out; when a
/// statement fails other than by the server's refusal, its kind is not: the tool tries it, and
/// says itself what it cannot read.
async fn stops(conn: impl Future<Output = Result<Arc<dyn Connection>, SideError>>, database: &str) -> Vec<(MyObjects, Warning)> {
    let conn = match conn.await {
        Ok(conn) => conn,
        Err(e) => {
            log::info!("the account could not be asked what the dump tool would stop at: {}", e.into_db_error().code());
            return Vec::new();
        }
    };
    let (Ok(db), Ok(listed)) = (Dialect::MySql.ident(database), Dialect::MySql.literal(database)) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    if let Err(words) = asked(&*conn, &format!("SHOW EVENTS FROM {db}")).await {
        let message = format!("The file holds none of {database}'s events: the server refused to list them: {words}.");
        found.push((MyObjects::Events, Warning { code: WarningCode::EventsLeftOut, object: Some(database.to_owned()), message }));
    }
    if let Some((object, why)) = routine_stop(&*conn, database, &db, &listed).await {
        let message = format!("The file holds none of {database}'s procedures and functions: {why}.");
        found.push((MyObjects::Routines, Warning { code: WarningCode::RoutinesLeftOut, object: Some(object), message }));
    }
    found
}

/// Where the tool would stop at the routines of `database` (`db` quoted, `listed` as a literal),
/// as [`stops`] asks: the routine, or the database when the server refuses to list them, and why.
async fn routine_stop(conn: &dyn Connection, database: &str, db: &str, listed: &str) -> Option<(String, String)> {
    for kind in ["FUNCTION", "PROCEDURE"] {
        let routines = match asked(conn, &format!("SHOW {kind} STATUS WHERE Db = {listed}")).await {
            Ok(routines) => routines?,
            Err(words) => return Some((database.to_owned(), format!("the server refused to list them: {words}"))),
        };
        let what = kind.to_lowercase();
        // `Db, Name, …`
        for name in routines.rows.into_iter().filter_map(|row| row.into_iter().nth(1).flatten()) {
            let Ok(quoted) = Dialect::MySql.ident(&name) else { continue };
            let why = match asked(conn, &format!("SHOW CREATE {kind} {db}.{quoted}")).await {
                // `Name, sql_mode, Create Function | Create Procedure, …`
                Ok(Some(shown)) if shown.rows.first().is_some_and(|row| matches!(row.get(2), Some(None))) => {
                    format!("the account may not read the code of {what} {name}")
                }
                Ok(_) => continue,
                Err(words) => format!("the server refused to show {what} {name}: {words}"),
            };
            return Some((name, why));
        }
    }
    None
}

/// `sql`'s answer on `conn`: `Err` with the server's words when it refuses the statement,
/// `Ok(None)` when it fails otherwise (the connection broke, say), so what the tool would do is
/// not known.
async fn asked(conn: &dyn Connection, sql: &str) -> Result<Option<ResultSet>, String> {
    match conn.run(sql, ASKED).await {
        Ok(answer) => Ok(Some(answer)),
        Err(DbError::Server(e)) if e.meaning.is_none() => Err(e.message_with_code()),
        Err(e) => {
            log::info!("a dump tool's statement could not be asked: {}", e.code());
            Ok(None)
        }
    }
}

/// What one of the tool's statements keeps: the first 10,000 routines of each kind are asked
/// about (the tool tries those past them), and a row too large to keep holds a routine's code,
/// never a NULL.
const ASKED: Limits = Limits { max_rows: 10_000, max_bytes: 16 * 1024 * 1024 };
