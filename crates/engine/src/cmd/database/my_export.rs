//! `database.export` on MySQL and MariaDB: the family's own `mysqldump` or `mariadb-dump`,
//! connected to dbee's TLS bridge on `127.0.0.1` ([`dbee_dump::tls::bridge`]), which carries its
//! one connection to the server directly or through the connection's SSH tunnel, with dbee's own
//! TLS check. The tool writes plain SQL to its standard output, which the job copies into a
//! [`PartFile`] (on Windows it writes the part file itself, `--result-file`: its standard output
//! would turn line ends into CR LF).
//!
//! A cancel ends the tool; the bridge then closes, and with it the tool's server session. A
//! finished dump is one whose tool ended 0 and whose file ends with the tool's trailer: text on
//! the tool's error output alone is no failure (it goes to the output DETAILS shows).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_config::ALLOW_PUBLIC_KEY;
use dbee_driver::transfer::Progress;
use dbee_driver::{Connection, DbError, Limits, PartFile};
use dbee_dump::command::{CommandError, ToolCommand, mysql};
use dbee_dump::export::{
    MY_GRANT_LINES_MAX, MY_MASKING_POLICIES, MyExport, MyObjects, my_dump_args, my_dump_complete, my_progress_table, my_rights, plugin_dir,
};
use dbee_dump::secrets::{RunDir, SecretError};
use dbee_dump::tls::bridge::{Bridge, BridgeError, Upstream};
use dbee_dump::tls::{TlsInput, ToolTls, Via, tls_plan};
use dbee_dump::tools::{Found, ToolFamily};
use serde_json::json;

use super::export::{Plan, password_unfit, run_tool, tool_failed, wrote_no_export};
use super::{DatabaseError, tools};
use crate::Json;
use crate::cmd::connection::db_error;
use crate::jobs::Stop;
use crate::transfers::side::SideError;
use crate::transfers::{Failed, Warning, WarningCode, blocking, cancelled, file_failed, part_failed};

/// Runs the export of `plan` with `tool`, the run's secrets in `run`.
pub(super) async fn run(
    plan: Plan,
    mut e: MyExport,
    tool: Found,
    run: RunDir,
    stop: &Stop,
    progress: &Progress,
    rights: Option<impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send>,
) -> Result<Json, Failed> {
    let family = plan.ask.as_ref().map(|a| a.family).ok_or_else(|| Failed::from(crate::cmd::bad("no tool search for this connection")))?;
    let version = tool.reported.as_ref().map(|r| r.version).unwrap_or(plan.server);
    let input = TlsInput {
        family,
        tool: version,
        mode: plan.config.ssl_mode,
        ca: plan.config.ca_file.clone(),
        browse_tls: plan.browse_tls,
        via: if plan.tunnel.is_some() { Via::Ssh } else { Via::Direct },
        allow_public_key: plan.config.option_on(ALLOW_PUBLIC_KEY.id),
    };
    let tls = match tls_plan(&input) {
        Ok(ToolTls::Bridge(tls)) => tls,
        Ok(ToolTls::Libpq(_)) => return Err(crate::cmd::bad("a MySQL-family tool was planned with libpq's TLS").into()),
        Err(refusal) => return Err(DatabaseError::ToolRefused(tools::tls_words(refusal)).into_error(refusal.why()).into()),
    };
    // What the account may not read is left out, each kind with a warning.
    let mut warnings = Vec::new();
    if let Some(conn) = rights {
        let masking = family == ToolFamily::Mysql && version.major >= MY_MASKING_POLICIES;
        let missing = tokio::select! {
            m = left_out(conn, &plan, family, masking) => m,
            () = stop.stopped() => return Err(cancelled().into()),
        };
        // Picked tables: only their triggers (and the policies on them) are dumped with them.
        let picked = !e.tables.is_empty();
        for (objects, right) in missing.into_iter().filter(|(o, _)| !picked || matches!(o, MyObjects::Triggers | MyObjects::MaskingPolicies)) {
            e.leave_out.push(objects);
            warnings.push(left_out_warning(objects, right, &plan.database));
        }
    }
    if stop.is_set() {
        return Err(cancelled().into());
    }
    let (host, port) = (plan.config.host.clone(), plan.config.port);
    let upstream = match &plan.tunnel {
        Some(tunnel) => Upstream::Ssh { tunnel: Arc::clone(tunnel), host: host.clone(), port },
        None => Upstream::Direct { host: host.clone(), port },
    };
    let bridge = Bridge::start(upstream, &tls, &run).await.map_err(|e| bridge_failed(&plan, &e))?;
    let program = tool.program();
    let plugins = plugin_dir(program);
    let mut cmd = ToolCommand::new(program, &run);
    if let Err(e) = mysql::connect(&mut cmd, &run, family, &plan.config.user, &plan.password, bridge.port(), &tls) {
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
    let r = run_tool(cmd, part, stop, progress, no_cancel, my_progress_table, |pid| bridge.admit_only(pid)).await;
    // Why the bridge closed the tool's connection, if it did: the tool says only that it lost it.
    let closed = bridge.error();
    // The tool has ended: the bridge, its connection and the password file go now.
    drop(bridge);
    drop(run);
    let (ended, part, copied, tables) = r?;
    log::info!("{} ended: {:?} after {} ms", ended.tool, ended.exit, ended.elapsed.as_millis());
    if ended.cancelled || stop.is_set() {
        return Err(cancelled().into());
    }
    let copied = match copied {
        Err(os) => return Err(file_failed(&plan.path, os).into()),
        Ok(_) if !ended.success() => {
            return Err(match closed {
                Some(e) => bridge_failed(&plan, &e),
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
    Ok(json!({ "path": dest, "tables": tables, "bytes": copied.bytes, "tool": tools::chosen_of(&tool), "warnings": warnings }))
}

/// What `SHOW GRANTS` on `conn` says the account may not read of the plan's database; nothing
/// when the grants cannot be read or not all of them were (the tool then says what it cannot
/// read).
async fn left_out(
    conn: impl Future<Output = Result<Arc<dyn Connection>, SideError>>,
    plan: &Plan,
    family: ToolFamily,
    masking: bool,
) -> Vec<(MyObjects, &'static str)> {
    let read = async {
        let conn = conn.await.map_err(|e| e.into_db_error())?;
        conn.run("SHOW GRANTS", Limits { max_rows: MY_GRANT_LINES_MAX, max_bytes: 4 * 1024 * 1024 }).await
    };
    match tokio::time::timeout(GRANTS_LIMIT, read).await {
        // A cut reply cannot tell what the account lacks: the tool tries everything.
        Ok(Ok(rows)) if !rows.complete => {
            log::info!("the account's grants were more than {MY_GRANT_LINES_MAX} lines");
            Vec::new()
        }
        Ok(Ok(rows)) => {
            let lines: Vec<String> = rows.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect();
            my_rights(&lines, &plan.database, family, plan.server, masking).missing
        }
        Ok(Err(e)) => {
            log::info!("the account's grants could not be read: {e}");
            Vec::new()
        }
        Err(_) => {
            log::info!("the account's grants could not be read within {} s", GRANTS_LIMIT.as_secs());
            Vec::new()
        }
    }
}

/// How long reading the account's grants may take.
const GRANTS_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The warning for a kind of object left out for want of `right`.
fn left_out_warning(objects: MyObjects, right: &str, database: &str) -> Warning {
    let (code, what) = match objects {
        MyObjects::Events => (WarningCode::EventsLeftOut, "events"),
        MyObjects::Routines => (WarningCode::RoutinesLeftOut, "procedures and functions"),
        MyObjects::Triggers => (WarningCode::TriggersLeftOut, "triggers"),
        MyObjects::MaskingPolicies => (WarningCode::MaskingPoliciesLeftOut, "masking policies"),
    };
    Warning {
        code,
        object: Some(database.to_owned()),
        message: format!("The file holds none of {database}'s {what}: the account lacks the {right} right to read them."),
    }
}

/// A command that could not be built: the password (which goes into the option file) or a name.
fn command_failed(e: CommandError) -> Failed {
    match e {
        CommandError::Secret(SecretError::Unfit | SecretError::TooLong) => password_unfit().into(),
        e => crate::cmd::bad(e.to_string()).into(),
    }
}

/// The bridge's reason as the export's error: the SSH server's refusal as `forwardRefused`, the
/// rest as dbee's own connection would report it (TLS in the driver's words).
fn bridge_failed(plan: &Plan, e: &BridgeError) -> Failed {
    match e {
        BridgeError::Ssh(ssh) => super::export::forward_refused(&plan.config.host, plan.config.port, &ssh.to_string()).into(),
        e => Failed::from(db_error(&match e.to_db_error() {
            DbError::Other(m) => DbError::Other(format!("The export could not connect to {}:{}: {m}", plan.config.host, plan.config.port)),
            other => other,
        })),
    }
}
