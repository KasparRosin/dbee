//! `database.import` with `into: "replace"` on an open SQLite database: a dump of the `sqlite3`
//! shell's `.dump` or of dbee's own export replaces the objects it makes, and everything else of
//! the database stays.
//!
//! **One transaction, not a copy swapped in.** The run is one `BEGIN IMMEDIATE` on dbee's own
//! connection to the database file, with `foreign_keys` off on that connection: SQLite's own
//! journal (rollback journal or WAL, whichever the file uses) makes the change all or nothing,
//! through a failure, a cancel, a killed dbee or a lost machine alike: the next open of the file
//! rolls an unfinished transaction back. A copy built beside the file and renamed over it would
//! be atomic only for the file itself, not for its `-journal`, `-wal` and `-shm` files, would cut
//! off every other connection's open handle to the old file (they would go on reading and
//! writing a file no longer under that name), and would need room for a second database on the
//! same filesystem.
//!
//! Inside the transaction, in order:
//! 1. what the database holds is read: its objects, the rows its foreign keys already find
//!    nothing for (`PRAGMA foreign_key_check`, the baseline), which views read without an error,
//!    and the counters of `AUTOINCREMENT` tables;
//! 2. each object the file makes that the database has, of the same kind and name, is dropped.
//!    An object of the file's name but another kind, and an index or a trigger a dropped table or
//!    view would take along that the file does not make again, are refused before anything is
//!    dropped, each named;
//! 3. the file runs through the executor and the SQLite allowlist, which here also refuses rows
//!    for a table the file does not make, and an index or trigger on one;
//! 4. the counters of the tables the file does not make are put back as they were (a dump
//!    clears every counter);
//! 5. a row the foreign key check finds that is not in the baseline fails the import
//!    (`foreignKeyFails`), unless both its table and its parent are the file's (the file's own
//!    damage: `foreignKeyDamagedInFile`); rows of the baseline are said (`foreignKeyDamagedBefore`).
//!    A view that read before and fails now fails the import (`viewBroken`); one that failed
//!    before is said (`viewBrokenBefore`). The triggers of a table the file does not make that
//!    compiled before and fail to now fail it (`triggerBroken`): their bodies may read a table
//!    the file replaces;
//! 6. `COMMIT`.
//!
//! **Other connections of dbee to the file** (the browse and the query connection) read the
//! database as it was until the `COMMIT`; a write of theirs waits for the replace (up to the
//! driver's busy timeout, then fails), and the catalog is read again when the replace ends. A
//! transaction of theirs that already writes makes the replace's `BEGIN IMMEDIATE` wait and then
//! fail, before anything changed. In WAL mode a reader keeps the snapshot it started with; with
//! a rollback journal the `COMMIT` waits for readers to finish (the busy timeout), and fails
//! without a change when they do not.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dbee_config::{ConnectionConfig, DbKind};
use dbee_core::{Catalog, ResultSet};
use dbee_driver::transfer::{Progress, StatementDone};
use dbee_driver::{
    ApplyError, ApplyGate, BoxFuture, Cancel, Connection, DbFuture, Driver, Limits, Purpose, QUERY_LIMITS, ServerInfo, Target, TransactionState,
};
use dbee_dump::exec::{self, Exec, Filter};
use dbee_dump::inspect::{self};
use dbee_dump::sqlite_plan::{self, Made, Stamp, sqlite_file};
use dbee_sql::Dialect;
use dbee_sql::dumpfilter::Verdict;
use dbee_sql::dumpfilter::sqlite::{self as allowlist, Touch};
use dbee_sql::splitter::{Line, Statement};
use serde::Serialize;
use serde_json::json;

use super::import::exec_failed;
use super::inspect::read_failed;
use super::{DatabaseError, Dependent, ForeignKeyFails, OnTable, REPLACES_LISTED};
use crate::jobs::Stop;
use crate::transfers::{Started, TransferFrom, TransferKind, Warning, WarningCode, Words, cancelled, db_failed};
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Which};

/// What the command decided, for the job.
pub(super) struct Replace {
    pub connection: ConnectionId,
    /// The dump.
    pub path: PathBuf,
    /// The token of the inspection the user confirmed ([`Said::token`]); `None`: no check.
    pub confirmed: Option<String>,
}

/// The most rows of the foreign key check compared before and after; past it, the replace is
/// refused.
const BASELINE_ROWS: usize = 10_000;
/// The most objects and counters of the database a replace reads.
const OBJECTS_READ: usize = 1_000_000;
/// The most views checked before and after.
const VIEWS_MAX: usize = 10_000;

/// Starts the replace job; the command answers `Started` at once.
pub(super) fn start(s: &mut Session, plan: Replace) -> Result<Outcome, EngineError> {
    s.browse(Which::Id(plan.connection))?;
    let c = s.state.connection(Which::Id(plan.connection)).ok_or_else(|| crate::cmd::disabled(crate::cmd::NOT_CONNECTED))?;
    let file = c.config.file.clone().ok_or_else(|| crate::cmd::bad("the connection names no database file"))?;
    if file == plan.path {
        return Err(crate::cmd::bad("`path` is the open database itself; name a dump file"));
    }
    let shown = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let driver = crate::cmd::connection::driver_for(&s.drivers, DbKind::Sqlite)?;
    let allowed = s.allowed_dirs.clone();
    let size = std::fs::metadata(&plan.path).map(|m| m.len()).ok();
    let progress = Arc::new(Progress::new(None, size, None));
    let stop = Arc::new(Stop::default());
    let connection = plan.connection;
    let t = Started {
        kind: TransferKind::DatabaseImport,
        connection,
        from: TransferFrom::Database(Some(shown.clone())),
        file: Some(plan.path.clone()),
        stop: Arc::clone(&stop),
        progress: Arc::clone(&progress),
    };
    // Cleared when the job ends, however it ends.
    let job = s.jobs.next_id();
    if let Some(c) = s.state.connection_mut(Which::Id(connection)) {
        c.replacing = Some((job, shown));
    }
    let work = move |_: crate::JobId| async move { run(plan, file, driver, allowed, &stop, &progress).await };
    let then = move |s: &mut Session| {
        // What the database holds changed: its catalog is read again.
        let _ = s.execute("schema.refresh", json!({ "connection": connection }));
    };
    Ok(Outcome::Started(crate::transfers::start(s, "database.import", t, work, then)))
}

async fn run(
    plan: Replace,
    db: PathBuf,
    driver: Arc<dyn Driver>,
    allowed: Option<Vec<PathBuf>>,
    stop: &Stop,
    progress: &Progress,
) -> Result<Json, EngineError> {
    let file = plan.path.clone();
    let read = match tokio::task::spawn_blocking(move || inspect::inspect(&file)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let facts = read.map_err(|os| read_failed(plan.path.clone(), os))?;
    let (maker, made_by) = super::sqlite_import::check_file(&facts)?;
    let (path, compressed) = (plan.path.clone(), facts.compressed);
    let brings = match tokio::task::spawn_blocking(move || sqlite_file(&path, compressed)).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    let brings = brings.map_err(|os| read_failed(plan.path.clone(), os))?;
    let tables: HashSet<String> = brings.made.iter().filter(|m| m.kind == "table").map(|m| m.name.clone()).collect();
    if let Some((table, what)) = outside_of(&brings) {
        return Err(outside(&table, &what));
    }
    // Refused here, as the run would refuse it, before the database is read or changed.
    if let Some(r) = brings.refused {
        return Err(exec_failed(exec::ExecError::Refused { why: r.why, line: r.line, statement: r.statement }, &plan.path, made_by));
    }
    if stop.is_set() {
        return Err(cancelled());
    }
    let conn = connect(driver.as_ref(), &db, allowed.as_deref()).await.map_err(|e| db_failed(&e))?;
    // Off outside any transaction (inside one SQLite ignores it): a dropped parent table takes no
    // rows of its children along, and the file's rows go in in any order.
    let begun = async {
        conn.import_statement(b"PRAGMA foreign_keys = OFF").await?;
        conn.import_statement(b"BEGIN IMMEDIATE").await
    };
    if let Err(e) = begun.await {
        conn.close().await;
        return Err(db_failed(&e));
    }
    let ran = inside(&conn, &plan, &brings.made, &brings.settings, brings.stamp, &tables, maker, made_by, stop, progress).await;
    let ran = match ran {
        Ok(_) if stop.is_set() => Err(cancelled()),
        other => other,
    };
    if ran.is_ok() {
        progress.set_step(Some(dbee_driver::transfer::Step::Committing));
    }
    let ended = match ran {
        Ok(result) => match conn.import_statement(b"COMMIT").await {
            Ok(_) => Ok(result),
            Err(e) => {
                let _ = conn.import_statement(b"ROLLBACK").await;
                Err(db_failed(&e))
            }
        },
        Err(e) => {
            let _ = conn.import_statement(b"ROLLBACK").await;
            Err(e)
        }
    };
    conn.close().await;
    ended
}

/// A connection of the replace's own to the database file `db`.
async fn connect(driver: &dyn Driver, db: &std::path::Path, allowed: Option<&[PathBuf]>) -> Result<Arc<dyn Connection>, dbee_driver::DbError> {
    let config = ConnectionConfig { name: "replace".into(), kind: DbKind::Sqlite, file: Some(db.to_owned()), ..ConnectionConfig::default() };
    let target = Target { config: &config, password: None, tunnel: None, purpose: Purpose::Transfer, create_file: false, allowed_dirs: allowed };
    driver.connect(target).await
}

/// SQLite's own tables a dump writes rows into.
const OWN_TABLES: [&str; 2] = ["sqlite_sequence", "sqlite_stat1"];

fn views_of(made: &[Made]) -> HashSet<String> {
    made.iter().filter(|m| m.kind == "view").map(|m| m.name.clone()).collect()
}

/// A table the file reaches but does not make, and how it reaches it: one it fills (SQLite's own
/// tables aside), or one an index or a trigger of it is on.
fn outside_of(brings: &sqlite_plan::SqliteFile) -> Option<(String, String)> {
    let tables: HashSet<&str> = brings.made.iter().filter(|m| m.kind == "table").map(|m| m.name.as_str()).collect();
    if let Some(t) = brings.fills.iter().find(|t| !tables.contains(t.as_str()) && !OWN_TABLES.contains(&t.as_str())) {
        return Some((t.clone(), "fills".to_owned()));
    }
    let views = views_of(&brings.made);
    let m = brings.made.iter().find(|m| m.on.as_ref().is_some_and(|on| !tables.contains(on.as_str()) && !views.contains(on)))?;
    Some((m.on.clone().unwrap_or_default(), format!("makes the {} {} on", m.kind, m.name)))
}

/// The refusal of a file that reaches `table`, which it does not make.
fn outside(table: &str, what: &str) -> EngineError {
    let why = Words::new("outsideTheFile", format!("The file {what} {table}, which it does not make: a replace changes only what the file makes."));
    let what_to_do = Words::new("exportTogether", "Export the database again with that table, or import into a new file.");
    let message = format!("{} Nothing was imported.", why.message);
    DatabaseError::DumpRefused { why, object: Some(table.to_owned()), statement: None, line: None, what_to_do }.into_error(message)
}

/// An object of the database: kind, name and the table it is on, as `sqlite_schema` has them,
/// names folded.
struct Object {
    kind: String,
    name: String,
    /// As the database spells it.
    shown: String,
    on: String,
}

/// The replace inside its transaction (the module's steps 1 to 5); the caller commits.
#[allow(clippy::too_many_arguments)]
async fn inside(
    shared: &Arc<dyn Connection>,
    plan: &Replace,
    made: &[Made],
    settings: &[(String, String)],
    stamp: Stamp,
    tables: &HashSet<String>,
    maker: dbee_sql::dumpfilter::trailer::Maker,
    made_by: super::MadeBy,
    stop: &Stop,
    progress: &Progress,
) -> Result<Json, EngineError> {
    let conn = shared.as_ref();
    let objects = objects(conn).await?;
    if let Some(token) = &plan.confirmed {
        let now = said(conn, &objects, made, settings, stamp).await?;
        if &now.token != token {
            return Err(changed());
        }
    }
    // Step 2's refusals, every one named, before anything is dropped.
    let (existed, refused) = plan_of(&objects, made);
    if !refused.is_empty() {
        let names: Vec<String> = refused.iter().map(|d| format!("{} {}", d.kind, d.name)).collect();
        let why = format!(
            "The replace would drop {} of this database, which the file does not make again: {}",
            if refused.len() == 1 { "an object" } else { "objects" },
            names.join(", ")
        );
        let what = Words::new("exportDependents", "Export those objects with the tables (or the whole database), or drop them first.");
        return Err(DatabaseError::ReplaceRefused { objects: refused, what_to_do: what }.into_error(format!("{why}; nothing was imported.")));
    }
    // Step 1: what the database holds before.
    let fk_before = fk_rows(conn, None).await?;
    let views_before = view_states(conn).await?;
    let triggers_before = trigger_states(conn, tables).await?;
    let whole = whole(&objects, made);
    let set = settings_of(conn, settings, whole).await?;
    let counters =
        if has_table(conn, "sqlite_sequence").await? { rows(conn, "SELECT name, quote(seq) FROM main.sqlite_sequence").await? } else { Vec::new() };
    // Step 2: triggers, views and indexes first, then the tables.
    let d = Dialect::Sqlite;
    let ident = |n: &str| d.ident(n).map_err(|e| crate::cmd::bad(e.to_string()));
    for kind in ["trigger", "view", "index", "table"] {
        for o in existed.iter().filter(|o| o.kind == kind) {
            let sql = format!("DROP {} main.{}", kind.to_ascii_uppercase(), ident(&o.shown)?);
            conn.import_statement(sql.as_bytes()).await.map_err(|e| db_failed(&e))?;
        }
    }
    if stop.is_set() {
        return Err(cancelled());
    }
    // Step 3.
    let held = Held(Arc::clone(shared));
    let mut filter = ReplaceFilter { tables, views: views_of(made), triggers: Vec::new(), whole };
    let gate = ApplyGate::default();
    let mut running = std::pin::pin!(exec::run(Exec { conn: &held, file: &plan.path, maker, filter: &mut filter, progress, gate: &gate }));
    let ran = tokio::select! {
        biased;
        ran = &mut running => ran,
        () = stop.stopped() => {
            if gate.cancel() && conn.canceller().cancel().await.is_err() {
                log::info!("a cancel request was not delivered");
            }
            running.await
        }
    };
    let done = match ran {
        Ok(done) => done,
        Err(_) if stop.is_set() => return Err(cancelled()),
        Err(e) => return Err(exec_failed(e, &plan.path, made_by)),
    };
    // The file the executor read is the one that was confirmed.
    if plan.confirmed.is_some() {
        let path = plan.path.clone();
        let now = match tokio::task::spawn_blocking(move || sqlite_plan::stamp(&path)).await {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        };
        if now.as_ref().ok() != Some(&stamp) {
            return Err(changed());
        }
    }
    // Step 4: the counters of tables the file does not make, as they were.
    if has_table(conn, "sqlite_sequence").await? {
        let lit = |v: &str| d.literal(v).map_err(|e| crate::cmd::bad(e.to_string()));
        let mut keep = Vec::new();
        for t in tables {
            keep.push(lit(t)?);
        }
        let list = if keep.is_empty() { "''".to_owned() } else { keep.join(", ") };
        let mut sql = vec![format!("DELETE FROM main.sqlite_sequence WHERE lower(name) NOT IN ({list})")];
        for c in counters.iter().filter(|c| c.first().is_some_and(|n| !tables.contains(&n.to_ascii_lowercase()))) {
            // `seq` as SQLite's quote() wrote it: the value as it was, of its own type.
            let (name, seq) = (c.first().cloned().unwrap_or_default(), c.get(1).cloned().unwrap_or_else(|| "NULL".into()));
            sql.push(format!("INSERT INTO main.sqlite_sequence(name, seq) VALUES ({}, {seq})", lit(&name)?));
        }
        for s in sql {
            conn.import_statement(s.as_bytes()).await.map_err(|e| db_failed(&e))?;
        }
    }
    // Step 5.
    let mut warnings = Vec::new();
    let fk_after = fk_rows(conn, Some(fk_before.rows.len())).await?;
    let mut in_file_damage = 0u64;
    let mut first_in_file = None;
    for row in fk_after.rows.iter().filter(|r| !fk_before.has(r)) {
        let (table, parent) = (row.table.to_ascii_lowercase(), row.parent.to_ascii_lowercase());
        if tables.contains(&table) && tables.contains(&parent) {
            in_file_damage = in_file_damage.saturating_add(1);
            first_in_file.get_or_insert_with(|| row.clone());
            continue;
        }
        let message = format!(
            "Rows of {} would reference nothing in {} (its row {}); nothing was imported.",
            row.table,
            row.parent,
            row.rowid.as_deref().unwrap_or("without a rowid")
        );
        return Err(DatabaseError::ForeignKeyFails(ForeignKeyFails {
            constraint: format!("{}'s foreign key {}", row.table, row.fkid),
            table: format!("main.{}", row.table),
            references: format!("main.{}", row.parent),
            sample: json!({ "rowid": row.rowid }),
        })
        .into_error(message));
    }
    if let Some(row) = first_in_file {
        warnings.push(Warning {
            code: WarningCode::ForeignKeyDamagedInFile,
            object: Some(format!("main.{}", row.table)),
            message: format!(
                "{in_file_damage} row(s) of the file's own tables reference nothing in the file (first: {} → {}).",
                row.table, row.parent
            ),
        });
    }
    let old: Vec<&FkRow> = fk_after.rows.iter().filter(|r| fk_before.has(r)).collect();
    if let Some(row) = old.first() {
        warnings.push(Warning {
            code: WarningCode::ForeignKeyDamagedBefore,
            object: Some(format!("main.{}", row.table)),
            message: format!("{} row(s) referenced nothing before the replace and still do (first: {} → {}).", old.len(), row.table, row.parent),
        });
    }
    for s in set.iter().filter(|s| !s.applied) {
        warnings.push(Warning {
            code: WarningCode::SettingDropped,
            object: None,
            message: format!(
                "The file's PRAGMA {} = {} was not applied: the file does not make every table of the database, so it stays {}.",
                s.name, s.file, s.was
            ),
        });
    }
    let views_after = view_states(conn).await?;
    for (view, error) in views_after.iter().filter_map(|(v, e)| e.as_ref().map(|e| (v, e))) {
        match views_before.iter().find(|(v, _)| v.eq_ignore_ascii_case(view)) {
            Some((_, None)) => {
                let message = format!("The view {view} no longer reads after the replace ({error}); nothing was imported.");
                return Err(DatabaseError::ViewBroken { view: format!("main.{view}"), error: error.clone() }.into_error(message));
            }
            Some((_, Some(_))) => warnings.push(Warning {
                code: WarningCode::ViewBrokenBefore,
                object: Some(format!("main.{view}")),
                message: format!("The view {view} did not read before the replace either: {error}"),
            }),
            None => {}
        }
    }
    let triggers_after = trigger_states(conn, tables).await?;
    for (table, write, error) in triggers_after.iter().filter_map(|(t, w, e)| e.as_ref().map(|e| (t, w, e))) {
        if !triggers_before.iter().any(|(t, w, e)| t == table && w == write && e.is_none()) {
            continue;
        }
        let lit = Dialect::Sqlite.literal(table).map_err(|e| crate::cmd::bad(e.to_string()))?;
        let sql = format!("SELECT name FROM main.sqlite_schema WHERE type = 'trigger' AND tbl_name = {lit} ORDER BY name");
        let names: Vec<String> = rows(conn, &sql).await?.into_iter().filter_map(|r| r.into_iter().next()).collect();
        let message = format!("The triggers of {table} ({}) no longer compile after the replace ({error}); nothing was imported.", names.join(", "));
        return Err(DatabaseError::TriggerBroken { table: format!("main.{table}"), triggers: names, error: error.clone() }.into_error(message));
    }
    progress.bytes.store(std::fs::metadata(&plan.path).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    let mut objects_made: Vec<String> = made.iter().map(|m| format!("main.{}", m.name)).collect();
    objects_made.sort();
    let mut was: Vec<String> = existed.iter().map(|o| format!("main.{}", o.shown)).collect();
    was.sort();
    Ok(json!({
        "into": "replace",
        "database": Json::Null,
        "path": plan.path,
        "statements": done.statements,
        "rows": done.rows,
        "warnings": warnings,
        "tool": Json::Null,
        "replaced": { "objects": objects_made, "existed": was },
        "settings": set,
    }))
}

/// Every object of the database but SQLite's own and a virtual table's shadow tables (which its
/// `CREATE VIRTUAL TABLE` makes and its drop takes along), as `sqlite_schema` lists them.
async fn objects(conn: &dyn Connection) -> Result<Vec<Object>, EngineError> {
    let sql = "SELECT type, name, tbl_name FROM main.sqlite_schema WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
               AND name NOT IN (SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'shadow')";
    Ok(rows_up_to(conn, sql, OBJECTS_READ)
        .await?
        .into_iter()
        .filter_map(|r| {
            let mut c = r.into_iter();
            let (kind, shown, on) = (c.next()?, c.next()?, c.next()?);
            Some(Object { name: shown.to_ascii_lowercase(), kind, shown, on: on.to_ascii_lowercase() })
        })
        .collect())
}

/// Of the database's `objects`, those the file makes again, and those the replace refuses to
/// drop. SQLite has one namespace for tables, views, indexes and triggers, so a name the file
/// makes is the database's object of that name whatever its kind. A table or view of the same
/// kind is replaced; an index or trigger of the same kind only when it is on a table or view the
/// file replaces. Refused, each named: an object of a name the file makes but another kind; an
/// index or trigger of a name the file makes on a table or view the file does not replace; and an
/// index or trigger a dropped table or view would take along that the file does not make again.
fn plan_of<'a>(objects: &'a [Object], made: &[Made]) -> (Vec<&'a Object>, Vec<Dependent>) {
    let refuse = |o: &Object, depends_on: String| Dependent {
        kind: o.kind.clone(),
        schema: Some("main".into()),
        name: o.shown.clone(),
        depends_on,
        change: None,
    };
    let mut refused = Vec::new();
    let mut existed = Vec::new();
    for o in objects.iter().filter(|o| o.kind == "table" || o.kind == "view") {
        match made.iter().find(|m| m.name == o.name) {
            Some(m) if m.kind == o.kind => existed.push(o),
            Some(m) => refused.push(refuse(o, format!("the file's {} {}", m.kind, m.name))),
            None => {}
        }
    }
    let dropped: HashSet<&str> = existed.iter().map(|o| o.name.as_str()).collect();
    for o in objects.iter().filter(|o| o.kind != "table" && o.kind != "view") {
        let on_dropped = dropped.contains(o.on.as_str());
        match made.iter().find(|m| m.name == o.name) {
            // The table it is on is part of what it is: the file makes it again only on the same table.
            Some(m) if m.kind == o.kind && on_dropped && m.on.as_deref() == Some(o.on.as_str()) => existed.push(o),
            Some(m) if m.kind == o.kind && on_dropped => refused
                .push(refuse(o, format!("main.{}, while the file's {} {} is on {}", o.on, m.kind, m.name, m.on.as_deref().unwrap_or("nothing")))),
            Some(m) if m.kind == o.kind => refused.push(refuse(o, format!("main.{}, which the file does not replace", o.on))),
            Some(m) => refused.push(refuse(o, format!("the file's {} {}", m.kind, m.name))),
            None if on_dropped => refused.push(refuse(o, format!("main.{}", o.on))),
            None => {}
        }
    }
    (existed, refused)
}

/// What a replace with a SQLite dump would do on the open SQLite database, said before it runs:
/// `database.inspectFile`'s `replaces`, in the shape PostgreSQL's has. `schema` and `tables` are
/// empty, and `rules`, `policies` and `lost` too: SQLite has none of them.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Said {
    schema: String,
    tables: Vec<String>,
    /// The database's tables the file replaces, rows and all, `main.<name>`.
    rows_of: Vec<String>,
    /// The database's triggers on those tables (at most [`REPLACES_LISTED`]).
    triggers: Vec<OnTable>,
    trigger_count: u64,
    rules: Vec<OnTable>,
    rule_count: u64,
    policies: Vec<OnTable>,
    policy_count: u64,
    /// Every object the file makes, `main.<name>`, names folded.
    objects: Vec<String>,
    /// Those of them the database has now, as it spells them.
    existed: Vec<String>,
    /// What the replace would refuse to drop (at most [`REPLACES_LISTED`]); REPLACE is then
    /// refused naming them.
    refused: Vec<Dependent>,
    lost: Vec<Json>,
    /// The settings of the whole database the file sets, each with the database's value now
    /// and whether the replace applies it.
    settings: Vec<Setting>,
    /// Why the replace would be refused, when it would: more rows of the database reference
    /// nothing than the replace compares (`fixForeignKeys`); or the replace refuses the file
    /// whatever the database holds, said as the replace's error code and message (`dumpRefused`:
    /// it reaches a table it does not make, or a statement is not allowed; `dumpIncomplete`;
    /// `file`): the database is then not read and the lists are empty.
    blocked: Option<Words>,
    /// A hash of everything above, of the file as it was read (its length, modification time
    /// and bytes), of the database's schema version and of the row count of each table in
    /// `rowsOf`: `database.import`'s `confirmed`.
    token: String,
}

/// [`Said`] of the database's `objects` and the file's `made`, read on `conn`.
async fn said(conn: &dyn Connection, objects: &[Object], made: &[Made], settings: &[(String, String)], stamp: Stamp) -> Result<Said, EngineError> {
    let (existed, mut refused) = plan_of(objects, made);
    refused.truncate(REPLACES_LISTED);
    let main = |n: &str| format!("main.{n}");
    let mut rows_of: Vec<&Object> = existed.iter().copied().filter(|o| o.kind == "table").collect();
    rows_of.sort_by(|a, b| a.name.cmp(&b.name));
    let replaced: HashSet<&str> = rows_of.iter().map(|o| o.name.as_str()).collect();
    let mut triggers: Vec<OnTable> = objects
        .iter()
        .filter(|o| o.kind == "trigger" && replaced.contains(o.on.as_str()))
        .map(|o| OnTable { table: main(&o.on), name: o.shown.clone() })
        .collect();
    triggers.sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
    let trigger_count = u64::try_from(triggers.len()).unwrap_or(u64::MAX);
    triggers.truncate(REPLACES_LISTED);
    let mut objects_made: Vec<String> = made.iter().map(|m| main(&m.name)).collect();
    objects_made.sort();
    let mut was: Vec<String> = existed.iter().map(|o| main(&o.shown)).collect();
    was.sort();
    let set = settings_of(conn, settings, whole(objects, made)).await?;
    let mut out = Said {
        settings: set,
        rows_of: rows_of.iter().map(|o| main(&o.shown)).collect(),
        triggers,
        trigger_count,
        objects: objects_made,
        existed: was,
        refused,
        blocked: past_compared(conn).await?.map(|n| Words::new("fixForeignKeys", format!("{}; nothing would be imported.", past_compared_why(n)))),
        ..Said::default()
    };
    // What the token holds besides: the schema version (any change of the schema) and the rows
    // of the tables the file replaces.
    let version = rows(conn, "PRAGMA main.schema_version").await?.first().and_then(|r| r.first().cloned()).unwrap_or_default();
    let mut counts = Vec::with_capacity(rows_of.len());
    for o in &rows_of {
        let sql = format!("SELECT count(*) FROM main.{}", Dialect::Sqlite.ident(&o.shown).map_err(|e| crate::cmd::bad(e.to_string()))?);
        counts.push(rows(conn, &sql).await?.first().and_then(|r| r.first().cloned()).unwrap_or_default());
    }
    let text = serde_json::to_string(&out).unwrap_or_default();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let rest = format!("\n{}:{}:{}\n{version}\n{}", stamp.bytes, stamp.hash, stamp.modified, counts.join(","));
    for b in text.bytes().chain(rest.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    out.token = format!("{h:016x}");
    Ok(out)
}

/// A setting of the whole database a SQLite dump sets (`PRAGMA user_version` or
/// `application_id`): the database's value, the file's, and whether the replace applies it.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct Setting {
    name: String,
    was: String,
    file: String,
    applied: bool,
}

/// Whether the file makes every table of the database: only then are the settings of the whole
/// database the file's to set.
fn whole(objects: &[Object], made: &[Made]) -> bool {
    objects.iter().filter(|o| o.kind == "table").all(|o| made.iter().any(|m| m.kind == "table" && m.name == o.name))
}

/// The file's settings, the last value of each, against the database's values now.
async fn settings_of(conn: &dyn Connection, file: &[(String, String)], whole: bool) -> Result<Vec<Setting>, EngineError> {
    let mut out: Vec<Setting> = Vec::new();
    for (name, value) in file {
        if let Some(s) = out.iter_mut().find(|s| s.name == *name) {
            s.file.clone_from(value);
            continue;
        }
        // `name` is one the allowlist passes: user_version or application_id.
        let was = rows(conn, &format!("PRAGMA main.{name}")).await?.first().and_then(|r| r.first().cloned()).unwrap_or_default();
        out.push(Setting { name: name.clone(), was, file: value.clone(), applied: whole });
    }
    Ok(out)
}

/// `database.inspectFile`'s `replaces` for the SQLite dump at `path` and the SQLite database
/// `db`, read in one read transaction of a connection of its own; `None` when the file or the
/// database cannot be read (the replace itself then says why).
pub(super) async fn inspect(
    driver: Arc<dyn Driver>,
    db: PathBuf,
    allowed: Option<Vec<PathBuf>>,
    path: PathBuf,
    facts: &inspect::Inspected,
) -> Option<Said> {
    // A file the replace refuses whatever the database holds, checked as the replace checks it
    // before it reads the database: said at once in the replace's own words, with a token that
    // lets the replace say them.
    let made_by = match super::sqlite_import::check_file(facts) {
        Ok((_, made_by)) => made_by,
        Err(e) => return Some(refused_said(&e, Stamp::default())),
    };
    let (file, compressed) = (path.clone(), facts.compressed);
    let brings = match tokio::task::spawn_blocking(move || sqlite_file(&file, compressed)).await {
        Ok(Ok(brings)) => brings,
        Ok(Err(os)) => return Some(refused_said(&read_failed(path, os), Stamp::default())),
        Err(e) => return Some(refused_said(&read_failed(path, e.to_string()), Stamp::default())),
    };
    let refusal = match (outside_of(&brings), &brings.refused) {
        (Some((table, what)), _) => Some(outside(&table, &what)),
        (None, Some(r)) => {
            Some(exec_failed(exec::ExecError::Refused { why: r.why.clone(), line: r.line, statement: r.statement.clone() }, &path, made_by))
        }
        (None, None) => None,
    };
    if let Some(e) = refusal {
        return Some(refused_said(&e, brings.stamp));
    }
    let conn = connect(driver.as_ref(), &db, allowed.as_deref()).await.ok()?;
    let read = async {
        conn.import_statement(b"BEGIN").await.map_err(|e| db_failed(&e))?;
        let objects = objects(conn.as_ref()).await?;
        said(conn.as_ref(), &objects, &brings.made, &brings.settings, brings.stamp).await
    }
    .await;
    let _ = conn.import_statement(b"ROLLBACK").await;
    conn.close().await;
    read.ok()
}

/// [`Said`] of a file the replace refuses with `e` whatever the database holds: `blocked` is
/// `e`'s code and message, and the token a hash of them and of the file as it was read.
fn refused_said(e: &EngineError, stamp: Stamp) -> Said {
    let why = Words::new(e.code(), e.to_string());
    let rest = format!("{}\n{}\n{}:{}:{}", why.code, why.message, stamp.bytes, stamp.hash, stamp.modified);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in rest.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Said { blocked: Some(why), token: format!("{h:016x}"), ..Said::default() }
}

/// `replaceRefused` `inspectFirst`: a replace called without `confirmed` (or with an empty one); it
/// runs only what an inspection of the file showed.
pub(super) fn not_inspected() -> EngineError {
    let why = "A replace runs only what an inspection of the file showed, and this one was not given it: inspect the file first, then import it with what the inspection answered; nothing was imported.";
    let what = "Inspect the file with database.inspectFile (the same path), then import it again with its replaces.token as confirmed.";
    DatabaseError::ReplaceRefused { objects: Vec::new(), what_to_do: Words::new("inspectFirst", what) }.into_error(why.to_owned())
}

/// `replaceRefused` `changedSinceInspected`: the database or the file is not what the confirmed
/// inspection read.
fn changed() -> EngineError {
    let why = "The database or the file changed since the file was inspected, so the replace would not do what was confirmed: inspect the file again and confirm what it shows";
    DatabaseError::ReplaceRefused { objects: Vec::new(), what_to_do: Words::new("changedSinceInspected", why) }
        .into_error(format!("{why}; nothing was imported."))
}

/// A row of `PRAGMA foreign_key_check`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FkRow {
    table: String,
    rowid: Option<String>,
    parent: String,
    fkid: String,
}

/// The foreign key check's rows, at most [`BASELINE_ROWS`].
struct FkRows {
    rows: Vec<FkRow>,
}

impl FkRows {
    fn has(&self, r: &FkRow) -> bool {
        self.rows.contains(r)
    }
}

/// How many rows of the database reference nothing through their foreign keys, when they are
/// more than the replace compares ([`BASELINE_ROWS`]).
async fn past_compared(conn: &dyn Connection) -> Result<Option<u64>, EngineError> {
    let n = rows(conn, "SELECT count(*) FROM pragma_foreign_key_check").await?.first().and_then(|r| r.first()).and_then(|n| n.parse::<u64>().ok());
    Ok(n.filter(|n| *n > u64::try_from(BASELINE_ROWS).unwrap_or(u64::MAX)))
}

/// Why a database whose `n` rows reference nothing cannot be replaced into.
fn past_compared_why(n: u64) -> String {
    format!(
        "{n} rows of this database reference nothing through their foreign keys, and dbee compares at most {BASELINE_ROWS} before and after a replace, so it cannot tell whether the file leaves more"
    )
}

/// The foreign key check's rows; past [`BASELINE_ROWS`] the replace is refused. `before` is
/// `None` before the file runs, and after it the number of rows there were before.
async fn fk_rows(conn: &dyn Connection, before: Option<usize>) -> Result<FkRows, EngineError> {
    let limits = Limits { max_rows: BASELINE_ROWS.saturating_add(1), ..QUERY_LIMITS };
    let r = conn.run_untyped("PRAGMA main.foreign_key_check", limits).await.map_err(|e| db_failed(&e))?;
    // Past the rows it compares, dbee cannot tell an old dangling row from a new one: it refuses.
    if !r.complete || r.rows.len() > BASELINE_ROWS {
        let n = past_compared(conn).await?.unwrap_or(r.rows_seen);
        let (why, what) = match before {
            None => (
                past_compared_why(n),
                Words::new("fixForeignKeys", "Delete or correct the rows PRAGMA foreign_key_check lists, or import into a new file."),
            ),
            Some(before) => (
                format!(
                    "After the file's statements, {n} rows reference nothing through their foreign keys ({before} before), more than the {BASELINE_ROWS} dbee compares, so it cannot tell which of them the file added"
                ),
                Words::new("fixForeignKeys", "Correct the file's rows that reference nothing, or import into a new file."),
            ),
        };
        return Err(DatabaseError::ReplaceRefused { objects: Vec::new(), what_to_do: what }.into_error(format!("{why}; nothing was imported.")));
    }
    let rows = r
        .rows
        .into_iter()
        .take(BASELINE_ROWS)
        .map(|row| {
            let mut c = row.into_iter();
            FkRow {
                table: c.next().flatten().unwrap_or_default(),
                rowid: c.next().flatten(),
                parent: c.next().flatten().unwrap_or_default(),
                fkid: c.next().flatten().unwrap_or_default(),
            }
        })
        .collect();
    let rows = keyed(conn, rows).await?;
    Ok(FkRows { rows })
}

/// The rows of `rows` that SQLite gives without a rowid (those of a `WITHOUT ROWID` table), each
/// replaced by the rows its foreign key finds nothing for, named by their primary key's values
/// (`key (…)` in `rowid`), so that one such row is never taken for another. The rows are read by
/// the foreign key's own columns; when they are not as many as SQLite counted, the replace
/// cannot tell them apart and fails.
async fn keyed(conn: &dyn Connection, checked: Vec<FkRow>) -> Result<Vec<FkRow>, EngineError> {
    let d = Dialect::Sqlite;
    let lit = |v: &str| d.literal(v).map_err(|e| crate::cmd::bad(e.to_string()));
    let ident = |v: &str| d.ident(v).map_err(|e| crate::cmd::bad(e.to_string()));
    let (mut out, unnamed): (Vec<FkRow>, Vec<FkRow>) = checked.into_iter().partition(|r| r.rowid.is_some());
    let mut groups: Vec<(&str, &str, &str)> = unnamed.iter().map(|r| (r.table.as_str(), r.parent.as_str(), r.fkid.as_str())).collect();
    groups.sort_unstable();
    groups.dedup();
    for (table, parent, fkid) in groups {
        let counted = unnamed.iter().filter(|r| (r.table.as_str(), r.parent.as_str(), r.fkid.as_str()) == (table, parent, fkid)).count();
        let key = rows(conn, &format!("SELECT name FROM pragma_table_info({}, 'main') WHERE pk > 0 ORDER BY pk", lit(table)?)).await?;
        let pairs = rows(
            conn,
            &format!(
                "SELECT \"from\", \"to\" FROM pragma_foreign_key_list({}, 'main') WHERE id = {} ORDER BY seq",
                lit(table)?,
                fkid.parse::<u64>().unwrap_or(0)
            ),
        )
        .await?;
        let parent_key = rows(conn, &format!("SELECT name FROM pragma_table_info({}, 'main') WHERE pk > 0 ORDER BY pk", lit(parent)?)).await?;
        let mut on = Vec::new();
        let mut set = Vec::new();
        for (i, pair) in pairs.iter().enumerate() {
            let from = ident(pair.first().map_or("", String::as_str))?;
            let to = match pair.get(1).filter(|t| !t.is_empty()) {
                Some(to) => to.clone(),
                None => parent_key.get(i).and_then(|r| r.first()).cloned().unwrap_or_default(),
            };
            on.push(format!("p.{} = c.{from}", ident(&to)?));
            set.push(format!("c.{from} IS NOT NULL"));
        }
        let mut shown = Vec::new();
        for k in key.iter().filter_map(|r| r.first()) {
            // The value's type and every byte of it: quote() of text stops at a NUL.
            let k = ident(k)?;
            shown.push(format!("typeof(c.{k}) || ' ' || quote(CAST(c.{k} AS BLOB))"));
        }
        let found = if on.is_empty() || shown.is_empty() {
            Vec::new()
        } else {
            let sql = format!(
                "SELECT {} FROM main.{} c WHERE {} AND NOT EXISTS (SELECT 1 FROM main.{} p WHERE {})",
                shown.join(" || ',' || "),
                ident(table)?,
                set.join(" AND "),
                ident(parent)?,
                on.join(" AND ")
            );
            rows_up_to(conn, &sql, BASELINE_ROWS).await?
        };
        if found.len() != counted {
            let message = format!(
                "dbee cannot tell apart the rows of {table} that reference nothing in {parent} ({counted} by SQLite's check, {} by their key); nothing was imported.",
                found.len()
            );
            return Err(crate::cmd::bad(message));
        }
        for r in found {
            let k = r.into_iter().next().unwrap_or_default();
            out.push(FkRow { table: table.to_owned(), rowid: Some(format!("key ({k})")), parent: parent.to_owned(), fkid: fkid.to_owned() });
        }
    }
    Ok(out)
}

/// Each view of the database and the error reading it gives, `None` when it reads.
async fn view_states(conn: &dyn Connection) -> Result<Vec<(String, Option<String>)>, EngineError> {
    let names = rows(conn, "SELECT name FROM main.sqlite_schema WHERE type = 'view'").await?;
    let mut out = Vec::new();
    for name in names.into_iter().filter_map(|r| r.into_iter().next()).take(VIEWS_MAX) {
        let sql = format!("SELECT * FROM main.{} LIMIT 0", Dialect::Sqlite.ident(&name).map_err(|e| crate::cmd::bad(e.to_string()))?);
        let error = conn.run_untyped(&sql, QUERY_LIMITS).await.err().map(|e| e.to_string());
        out.push((name, error));
    }
    Ok(out)
}

/// Each table or view of the database the file does not make that has triggers, with each of an
/// `INSERT`, a `DELETE` and an `UPDATE` of every column on it, and the error SQLite gives
/// compiling that statement, `None` when it compiles (a view's write compiles only through its
/// `INSTEAD OF` trigger). `EXPLAIN` compiles a statement with the bodies of the triggers it would fire,
/// without running it: a trigger body reading a column or table the replace took away fails
/// here, where it would otherwise fail only at the next write of the table.
async fn trigger_states(conn: &dyn Connection, tables: &HashSet<String>) -> Result<Vec<(String, &'static str, Option<String>)>, EngineError> {
    let on = rows(conn, "SELECT DISTINCT tbl_name FROM main.sqlite_schema WHERE type = 'trigger' ORDER BY 1").await?;
    let d = Dialect::Sqlite;
    let ident = |n: &str| d.ident(n).map_err(|e| crate::cmd::bad(e.to_string()));
    let mut out = Vec::new();
    for table in on.into_iter().filter_map(|r| r.into_iter().next()).filter(|t| !tables.contains(&t.to_ascii_lowercase())).take(VIEWS_MAX) {
        let t = ident(&table)?;
        let lit = d.literal(&table).map_err(|e| crate::cmd::bad(e.to_string()))?;
        let columns = rows(conn, &format!("SELECT name FROM pragma_table_info({lit}, 'main')")).await?;
        let mut set = Vec::new();
        let mut named = Vec::new();
        for c in columns.iter().filter_map(|r| r.first()) {
            let c = ident(c)?;
            set.push(format!("{c} = {c}"));
            named.push(c);
        }
        let insert = if named.is_empty() {
            format!("EXPLAIN INSERT INTO main.{t} DEFAULT VALUES")
        } else {
            let list = named.join(", ");
            format!("EXPLAIN INSERT INTO main.{t}({list}) SELECT {list} FROM main.{t} WHERE 0")
        };
        let mut sql = vec![("insert", insert), ("delete", format!("EXPLAIN DELETE FROM main.{t}"))];
        if !set.is_empty() {
            sql.push(("update", format!("EXPLAIN UPDATE main.{t} SET {}", set.join(", "))));
        }
        for (write, s) in sql {
            let error = conn.run_untyped(&s, Limits { max_rows: 0, ..QUERY_LIMITS }).await.err().map(|e| e.to_string());
            out.push((table.clone(), write, error));
        }
    }
    Ok(out)
}

async fn has_table(conn: &dyn Connection, name: &str) -> Result<bool, EngineError> {
    let sql = format!(
        "SELECT count(*) FROM main.sqlite_schema WHERE type = 'table' AND name = {}",
        Dialect::Sqlite.literal(name).map_err(|e| crate::cmd::bad(e.to_string()))?
    );
    Ok(rows(conn, &sql).await?.first().and_then(|r| r.first()).is_some_and(|n| n != "0"))
}

async fn rows(conn: &dyn Connection, sql: &str) -> Result<Vec<Vec<String>>, EngineError> {
    rows_up_to(conn, sql, QUERY_LIMITS.max_rows).await
}

/// The rows of `sql`; more than `max` refuses the replace, as what is past them is not known.
async fn rows_up_to(conn: &dyn Connection, sql: &str, max: usize) -> Result<Vec<Vec<String>>, EngineError> {
    let r = conn.run_untyped(sql, Limits { max_rows: max.saturating_add(1), ..QUERY_LIMITS }).await.map_err(|e| db_failed(&e))?;
    if !r.complete || r.rows.len() > max {
        return Err(crate::cmd::bad(format!("the database holds more than {max} objects or counters for one replace")));
    }
    Ok(r.rows.into_iter().map(|row| row.into_iter().map(Option::unwrap_or_default).collect()).collect())
}

/// The SQLite allowlist for a replace: as for a new file, and rows only for the tables the file
/// makes (and SQLite's own two a dump writes), an index or a trigger only on its tables or views.
struct ReplaceFilter<'a> {
    tables: &'a HashSet<String>,
    views: HashSet<String>,
    /// The file's triggers made so far: the table each is on, its name, its line.
    triggers: Vec<(String, String, u64)>,
    /// The file makes every table of the database: its settings of the whole database apply.
    whole: bool,
}

impl Filter for ReplaceFilter<'_> {
    fn statement(&mut self, st: &Statement) -> Verdict {
        let verdict = allowlist::statement(st);
        if matches!(verdict, Verdict::Refuse { .. }) {
            return verdict;
        }
        match allowlist::touch(st) {
            Touch::Fills(t) if !self.tables.contains(&t) && !OWN_TABLES.contains(&t.as_str()) => {
                Verdict::Refuse { why: format!("rows for {t}, which the file does not make: a replace changes only what the file makes") }
            }
            // A trigger the file made would run as the file writes its table, and its body may
            // write any table of the database: the shell and dbee write triggers after the rows.
            Touch::Fills(t) if self.triggers.iter().any(|(on, _, _)| *on == t) => {
                let (_, name, line) = self.triggers.iter().find(|(on, _, _)| *on == t).cloned().unwrap_or_default();
                Verdict::Refuse {
                    why: format!(
                        "rows for {t} after the file's trigger {name} on it (line {line}), which would run as they go in: a replace runs no trigger of the file on its own rows"
                    ),
                }
            }
            Touch::Sets { .. } if !self.whole => {
                Verdict::Drop { why: "a setting of the whole database, which a file of only some of its tables does not set" }
            }
            Touch::Creates { kind: "trigger", name, on: Some(on) } if self.tables.contains(&on) || self.views.contains(&on) => {
                self.triggers.push((on, name, st.line));
                verdict
            }
            Touch::Creates { kind, name, on: Some(on) } if !self.tables.contains(&on) && !self.views.contains(&on) => Verdict::Refuse {
                why: format!("the {kind} {name} on {on}, which the file does not make: a replace changes only what the file makes"),
            },
            _ => verdict,
        }
    }
    fn line(&mut self, l: &Line) -> Verdict {
        allowlist::line(l)
    }
}

/// The replace's connection as the executor sees it: its `BEGIN IMMEDIATE` and `COMMIT` are not
/// sent, as the replace holds the transaction itself and commits only after its checks; every
/// other statement, a `ROLLBACK` among them, is.
struct Held(Arc<dyn Connection>);

impl Connection for Held {
    fn info(&self) -> &ServerInfo {
        self.0.info()
    }
    fn dialect(&self) -> Dialect {
        self.0.dialect()
    }
    fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
    fn canceller(&self) -> Arc<dyn Cancel> {
        self.0.canceller()
    }
    fn run<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet> {
        self.0.run(sql, limits)
    }
    fn run_untyped<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet> {
        self.0.run_untyped(sql, limits)
    }
    fn scalar_u64<'a>(&'a self, sql: &'a str) -> DbFuture<'a, u64> {
        self.0.scalar_u64(sql)
    }
    fn load_catalog(&self) -> DbFuture<'_, Catalog> {
        self.0.load_catalog()
    }
    fn apply<'a>(&'a self, statements: &'a [String], gate: &'a ApplyGate) -> BoxFuture<'a, Result<u64, ApplyError>> {
        self.0.apply(statements, gate)
    }
    fn transaction(&self) -> BoxFuture<'_, TransactionState> {
        self.0.transaction()
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn import_statement<'a>(&'a self, sql: &'a [u8]) -> DbFuture<'a, StatementDone> {
        if sql == b"BEGIN IMMEDIATE" || sql == b"COMMIT" {
            return Box::pin(async { Ok(StatementDone::default()) });
        }
        self.0.import_statement(sql)
    }
}
