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
use dbee_driver::{DbError, PartFile};
use dbee_dump::command::{CommandError, ToolCommand, mysql};
use dbee_dump::export::{MyExport, my_dump_args, my_dump_complete, my_progress_table, plugin_dir};
use dbee_dump::secrets::{RunDir, SecretError};
use dbee_dump::tls::bridge::{Bridge, BridgeError, Upstream};
use dbee_dump::tls::{TlsInput, ToolTls, Via, tls_plan};
use dbee_dump::tools::Found;
use serde_json::json;

use super::export::{Failed, Plan, blocking, part_failed, password_unfit, run_tool, tool_failed, wrote_no_export};
use super::{DatabaseError, tools};
use crate::Json;
use crate::cmd::connection::db_error;
use crate::jobs::Stop;
use crate::transfers::side::SideError;
use crate::transfers::{cancelled, file_failed};

/// Runs the export of `plan` with `tool`, the run's secrets in `run`.
pub(super) async fn run(plan: Plan, e: MyExport, tool: Found, run: RunDir, stop: &Stop, progress: &Progress) -> Result<Json, Failed> {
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
    let no_cancel: Option<(std::future::Ready<Result<Arc<dyn dbee_driver::Connection>, SideError>>, &str, &str)> = None;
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
    Ok(json!({ "path": dest, "tables": tables, "bytes": copied.bytes, "tool": tools::chosen_of(&tool) }))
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
