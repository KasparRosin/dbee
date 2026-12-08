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
use dbee_driver::{Connection, Limits, PartFile};
use dbee_dump::command::mysql::{FORWARD_ACCEPTS, MyTarget};
use dbee_dump::command::{ToolCommand, mysql};
use dbee_dump::export::{
    MY_GRANT_LINES_MAX, MY_MASKING_POLICIES, MyExport, MyObjects, MyRights, my_dump_args, my_dump_complete, my_progress_table, my_rights,
    plugin_dir,
};
use dbee_dump::secrets::RunDir;
use dbee_dump::tls::{ToolTls, tls_plan};
use dbee_dump::tools::{Found, ToolFamily};
use serde_json::json;

use super::export::{Plan, command_failed, forward_refused, run_tool, tool_failed, wrote_no_export};
use super::tools;
use crate::Json;
use crate::jobs::Stop;
use crate::transfers::side::SideError;
use crate::transfers::{Failed, Warning, WarningCode, Words, blocking, cancelled, file_failed, part_failed};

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
    let ask = plan.ask.as_ref().ok_or_else(|| Failed::from(crate::cmd::bad("no tool search for this connection")))?;
    let family = ask.family;
    let version = tool.reported.as_ref().map(|r| r.version).unwrap_or(plan.server);
    let input = tools::tls_input(ask, &tool, version, plan.config.option_on(ALLOW_PUBLIC_KEY.id));
    let tls = match tls_plan(&input) {
        Ok(ToolTls::My(tls)) => tls,
        Ok(ToolTls::Libpq(_)) => return Err(crate::cmd::bad("a MySQL-family tool was planned with libpq's TLS").into()),
        Err(refusal) => return Err(tools::tls_refused(refusal, ask.need.tool()).into()),
    };
    // What the account may not read is left out, each kind with a warning.
    let mut warnings = Vec::new();
    if let Some(conn) = rights {
        let masking = family == ToolFamily::Mysql && version.major >= MY_MASKING_POLICIES;
        let granted = tokio::select! {
            m = left_out(conn, &plan, family, masking) => m,
            () = stop.stopped() => return Err(cancelled().into()),
        };
        // Picked tables: only their triggers (and the policies on them) are dumped with them.
        let picked = !e.tables.is_empty();
        // The tables whose triggers the account may read without the database's TRIGGER right.
        let triggers_of: Vec<String> = granted.triggers_of.into_iter().filter(|t| !picked || e.tables.contains(t)).collect();
        let asked = granted.missing.into_iter().filter(|(o, _)| !picked || matches!(o, MyObjects::Triggers | MyObjects::MaskingPolicies));
        for (objects, right) in asked {
            // The tool dumps those tables' triggers; a warning when it leaves out any other's.
            if objects == MyObjects::Triggers && !triggers_of.is_empty() {
                let every = picked && e.tables.iter().all(|t| triggers_of.contains(t));
                if !every {
                    warnings.push(triggers_of_warning(&triggers_of, &plan.database));
                }
                continue;
            }
            e.leave_out.push(objects);
            warnings.push(left_out_warning(objects, right, &plan.database));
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

/// What `SHOW GRANTS` on `conn` says the account may not read of the plan's database; nothing
/// when the grants cannot be read or not all of them were (the tool then says what it cannot
/// read).
async fn left_out(conn: impl Future<Output = Result<Arc<dyn Connection>, SideError>>, plan: &Plan, family: ToolFamily, masking: bool) -> MyRights {
    let read = async {
        let conn = conn.await.map_err(|e| e.into_db_error())?;
        conn.run("SHOW GRANTS", Limits { max_rows: MY_GRANT_LINES_MAX, max_bytes: 4 * 1024 * 1024 }).await
    };
    match tokio::time::timeout(GRANTS_LIMIT, read).await {
        // A cut reply cannot tell what the account lacks: the tool tries everything.
        Ok(Ok(rows)) if !rows.complete => {
            log::info!("the account's grants were more than {MY_GRANT_LINES_MAX} lines");
            MyRights::default()
        }
        Ok(Ok(rows)) => {
            let lines: Vec<String> = rows.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect();
            my_rights(&lines, &plan.database, family, plan.server, masking)
        }
        Ok(Err(e)) => {
            log::info!("the account's grants could not be read: {e}");
            MyRights::default()
        }
        Err(_) => {
            log::info!("the account's grants could not be read within {} s", GRANTS_LIMIT.as_secs());
            MyRights::default()
        }
    }
}

/// How long reading the account's grants may take.
const GRANTS_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The warning for the triggers of all tables but `tables`, the ones the account may read them of.
fn triggers_of_warning(tables: &[String], database: &str) -> Warning {
    Warning {
        code: WarningCode::TriggersLeftOut,
        object: Some(database.to_owned()),
        message: format!(
            "The file holds no triggers of {database}'s tables other than {}: the account lacks the TRIGGER right on the others.",
            tables.join(", ")
        ),
    }
}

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
