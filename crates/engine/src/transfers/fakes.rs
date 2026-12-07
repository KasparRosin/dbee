//! The `fakes` feature: timed fake jobs for every M4 command, so the screens
//! are built and tested before the real commands exist.
//!
//! **Off until armed.** Built with the feature, a session is as without it until the first
//! `test.fakeTransfer`. From then on, each M4 command with a fake runs it instead of its own work,
//! also a command that works for real (`table.export`): the real command still checks its params
//! first (and opens its dialog on `dialog: true`), so a refusal is the real one.
//! `connection.openDatabase` has no fake (it opens a real connection).
//!
//! **Settings.** `test.fakeTransfer` sets what every later fake does, until the next call replaces
//! them all (`{}` is the defaults). Every shape a fake gives is built from the engine's own types
//! ([`Transfer`](super::Transfer), [`Progress`], [`ImportDraft`], [`ToolState`], [`FileFacts`], [`DatabaseError`],
//! [`TransferError`], [`Warning`]), so a screen drawn from a fake draws the real command's shapes.
//!
//! A fake transfer is listed in `State::transfers` while it runs: its rows, bytes and items grow
//! evenly over `ms`, then it takes its last steps (`step`, in order; by default `committing`, or
//! `swapping` for a MySQL-family replace) for `stepMs` each. While committing a cancel does
//! nothing; at any other time it shows STOPPING (with `undoing` where the real one undoes) for
//! `stopMs` and ends `cancelled`. An export writes a small file at the end, and
//! asks `needsConfirm` `overwriteFile(s)` before replacing one, as the real one will.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dbee_config::DbKind;
use dbee_config::settings::ToolFamily;
use dbee_core::TableRef;
use serde_json::{Map, json};

use super::{Failed, Progress, ServerError, Started, Step, TransferError, TransferFrom, TransferKind, Warning, WarningCode, Words};
use crate::cmd::database::{
    Cause, DatabaseError, Dependent, DumpKind, DumpSource, FileFacts, ForeignKeyFails, FormatFit, Gone, LeftOut, Leftover, Lost, MadeBy,
    ObjectCounts, OnTable, Refusal, Replaced, Replaces, ToolChosen, ToolFailed, ToolFound, ToolNeed, ToolState, Versions, gone_words,
};
use crate::cmd::import::{
    CellProblem, DateOrder, Decimal, EncodingFound, FileColumn, FileFormat, Formats, ImportDraft, ImportInto, Mapping, NewColumn, NewTable, Scan,
    TableColumn,
};
use crate::cmd::{self, COMES_LATER, CommandSpec, bad, p};
use crate::jobs::Stop;
use crate::{ConnectionId, EngineError, Json, Outcome, Session, Tab, UiRequest, Which};

pub(crate) const SPECS: &[CommandSpec] = &[CommandSpec {
    id: "test.fakeTransfer",
    label: "Fake Transfers (test)",
    menu: &[],
    shortcut: None,
    params: "{ms? = 3000, rows? = 48210, total?: n | null, items?, object?, step?: \"committing\" | \"swapping\" | \"undoing\" | \"cleaning\" | [step] | null, stepMs? = 800, stopStep?: \"undoing\" | \"cleaning\" | null, stopMs? = 1000, previewMs? = 150, fail?: {code, afterMs?, known?, object?, count?, serverCode?, why?, leftTable?}, warnings?: [\"sequenceNotAdvanced\" | \"contentlessFullText\" | \"settingDropped\" | \"routineGrantsNotKept\" | \"foreignKeyDamagedBefore\" | \"viewBrokenBefore\"], preview?: \"table\" | \"newTable\" | \"notUtf8\" | \"cut\" | \"problems\" | \"needsValue\" | ImportDraft, tools?: \"found\" | \"missing\" | \"sandboxed\" | \"refused\" | \"picked\", facts?: \"plain\" | \"archive\" | \"dataOnly\" | \"compressed\" | \"incomplete\" | \"mismatch\" | \"olderTarget\" | \"replaceRefused\" | \"rowsRefused\", dialogs?: {<dialog name>: {<data key>: value}}, leftover?: target}",
    enabled: cmd::always,
    run: arm,
    journal: false,
    undoable: false,
}];

/// The longest a fake waits at any point, so a run always ends.
const MAX_MS: usize = 120_000;
/// How often a fake transfer moves its progress.
const TICK: Duration = Duration::from_millis(40);
/// How long a fake that moves nothing (a preview, an inspection, a search) takes.
const QUICK: Duration = Duration::from_millis(150);

/// The dialogs `dialogs` may change.
const DIALOGS: &[&str] = &["export", "exportTables", "queryExport", "exportDatabase", "importDatabase"];

/// The commands that run fakes.
const FAKED: &[&str] = &[
    "table.export",
    "schema.exportTables",
    "query.export",
    "table.import",
    "schema.importNewTable",
    "import.preview",
    "database.export",
    "database.import",
    "database.inspectFile",
    "database.findTools",
    "database.setTool",
    "database.undoInterrupted",
];

/// The codes `fail` takes. The first six answer at once when no `afterMs` is given, as the real
/// commands refuse them before any job; the rest end the job.
const FAIL_CODES: &[&str] = &[
    "toolMissing",
    "toolRefused",
    "badMapping",
    "noColumns",
    "replaceRunning",
    "fileChanged",
    "server",
    "connectionLost",
    "sameKey",
    "badValue",
    "badFile",
    "file",
    "toolFailed",
    "dumpMismatch",
    "dumpRefused",
    "dumpIncomplete",
    "replaceRefused",
    "foreignKeyFails",
];
const AT_ONCE: usize = 6;

const KNOWN: &[Cause] = &[
    Cause::ConnectionLost,
    Cause::DiskFull,
    Cause::RoleMissing,
    Cause::DefinerMissing,
    Cause::DefinerNotAllowed,
    Cause::LockTimeout,
    Cause::ArchiveTooNew,
    Cause::AuthPlugin,
    Cause::Deadlock,
    Cause::OlderTarget,
    Cause::PasswordWrong,
    Cause::DatabaseMissing,
];

const PREVIEWS: &[&str] = &["table", "newTable", "notUtf8", "cut", "problems", "needsValue"];
const TOOLS: &[&str] = &["found", "missing", "unknownSystem", "noVersion", "sandboxed", "refused", "picked", "notTrusted", "notAnswered"];
const FACTS: &[&str] = &["plain", "archive", "dataOnly", "compressed", "incomplete", "mismatch", "olderTarget", "replaceRefused", "rowsRefused"];

/// A session's fakes, once `test.fakeTransfer` armed them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Fakes {
    settings: Settings,
    /// The last preview's `seq`.
    seq: u64,
    /// Leftover journals made so far.
    journals: u64,
}

#[derive(Clone, Debug)]
struct Settings {
    ms: u64,
    rows: u64,
    /// `None`: the rows; `Some(None)`: not known.
    total: Option<Option<u64>>,
    items: Option<u64>,
    object: Option<String>,
    /// The steps taken after the work, in order; `None`: the kind's own.
    step: Option<Vec<Step>>,
    step_ms: u64,
    /// `None`: the kind's own.
    stop_step: Option<Option<Step>>,
    stop_ms: u64,
    /// How long an armed preview reads.
    preview_ms: u64,
    fail: Option<Fail>,
    warnings: Vec<WarningCode>,
    preview: Preview,
    tools: String,
    facts: Option<String>,
    dialogs: Map<String, Json>,
    leftover: Option<String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            ms: 3000,
            rows: 48_210,
            total: None,
            items: None,
            object: None,
            step: None,
            step_ms: 800,
            stop_step: None,
            stop_ms: 1000,
            preview_ms: 150,
            fail: None,
            warnings: Vec::new(),
            preview: Preview::Named(None),
            tools: "found".into(),
            facts: None,
            dialogs: Map::new(),
            leftover: None,
        }
    }
}

#[derive(Clone, Debug)]
enum Preview {
    /// A canned draft; `None`: by the call (`newColumns` or `addId` make it a new table's).
    Named(Option<String>),
    Draft(Box<ImportDraft>),
}

#[derive(Clone, Debug)]
struct Fail {
    code: &'static str,
    after_ms: Option<u64>,
    /// `None`: the default; `Some(None)`: none.
    known: Option<Option<Cause>>,
    object: Option<Option<String>>,
    count: usize,
    server_code: Option<String>,
    why: Option<String>,
    /// `schema.importNewTable`: the new table could not be dropped again (`data.leftTable`).
    left_table: bool,
}

// ---- arming ---------------------------------------------------------------------------------------

fn ms(params: &Json, key: &str, default: u64) -> Result<u64, EngineError> {
    match p::opt_usize(params, key)? {
        Some(n) if n > MAX_MS => Err(bad(format!("`{key}` must be at most {MAX_MS}"))),
        Some(n) => Ok(u64::try_from(n).unwrap_or(u64::MAX)),
        None => Ok(default),
    }
}

/// `"name"` of `choices`, or `null`, as `Some(None)`; absent is `None`.
fn opt_step(params: &Json, key: &str, choices: &[Step]) -> Result<Option<Option<Step>>, EngineError> {
    match params.get(key) {
        None => Ok(None),
        Some(Json::Null) => Ok(Some(None)),
        Some(v) => match v.as_str().and_then(Step::parse).filter(|s| choices.contains(s)) {
            Some(step) => Ok(Some(Some(step))),
            None => Err(bad(format!("`{key}` must be one of {}, or null", choices.iter().map(|s| s.id()).collect::<Vec<_>>().join(", ")))),
        },
    }
}

/// `step`: a step, a list of them taken in order, or `null` for none; absent is `None`.
fn opt_steps(params: &Json) -> Result<Option<Vec<Step>>, EngineError> {
    let refused = || bad("`step` must be committing, swapping, undoing or cleaning, a list of them, or null");
    let one = |v: &Json| v.as_str().and_then(Step::parse).ok_or_else(refused);
    match params.get("step") {
        None => Ok(None),
        Some(Json::Null) => Ok(Some(Vec::new())),
        Some(Json::Array(steps)) if steps.len() <= 8 => steps.iter().map(one).collect::<Result<Vec<_>, _>>().map(Some),
        Some(Json::Array(_)) => Err(refused()),
        Some(v) => Ok(Some(vec![one(v)?])),
    }
}

fn one_of(params: &Json, key: &str, choices: &[&str]) -> Result<Option<String>, EngineError> {
    match p::opt_str(params, key)? {
        Some(v) if !choices.contains(&v) => Err(bad(format!("`{key}` must be one of {}", choices.join(", ")))),
        v => Ok(v.map(str::to_owned)),
    }
}

fn known_of(v: &Json) -> Result<Option<Cause>, EngineError> {
    if v.is_null() {
        return Ok(None);
    }
    KNOWN.iter().copied().find(|k| serde_json::to_value(k).ok().as_ref() == Some(v)).map(Some).ok_or_else(|| {
        let names: Vec<String> = KNOWN.iter().filter_map(|k| serde_json::to_value(k).ok()).map(|v| v.to_string()).collect();
        bad(format!("`fail.known` must be one of {}, or null", names.join(", ")))
    })
}

fn fail_of(v: &Json) -> Result<Fail, EngineError> {
    let code = p::str(v, "code")?;
    let code = FAIL_CODES.iter().copied().find(|c| *c == code).ok_or_else(|| bad(format!("`fail.code` must be one of {}", FAIL_CODES.join(", "))))?;
    let object = match v.get("object") {
        None => None,
        Some(Json::Null) => Some(None),
        Some(Json::String(s)) => Some(Some(s.clone())),
        Some(_) => return Err(bad("`fail.object` must be text or null")),
    };
    let count = p::opt_usize(v, "count")?.unwrap_or(1);
    if !(1..=1000).contains(&count) {
        return Err(bad("`fail.count` must be 1 to 1000"));
    }
    Ok(Fail {
        code,
        after_ms: p::opt_usize(v, "afterMs")?.map(|_| ms(v, "afterMs", 0)).transpose()?,
        known: v.get("known").map(known_of).transpose()?,
        object,
        count,
        server_code: p::opt_str(v, "serverCode")?.map(str::to_owned),
        why: p::opt_str(v, "why")?.map(str::to_owned),
        left_table: p::bool_or(v, "leftTable", false)?,
    })
}

fn settings_of(params: &Json) -> Result<Settings, EngineError> {
    let d = Settings::default();
    let rows = p::opt_usize(params, "rows")?.map_or(d.rows, |n| u64::try_from(n).unwrap_or(u64::MAX));
    let total = match params.get("total") {
        None => None,
        Some(Json::Null) => Some(None),
        Some(_) => Some(p::opt_usize(params, "total")?.map(|n| u64::try_from(n).unwrap_or(u64::MAX))),
    };
    let items = match p::opt_usize(params, "items")? {
        Some(n) if n > 100_000 => return Err(bad("`items` must be at most 100000")),
        n => n.map(|n| u64::try_from(n).unwrap_or(u64::MAX)),
    };
    let warnings = match p::opt_array(params, "warnings")? {
        None => Vec::new(),
        Some(codes) => codes
            .iter()
            .map(|c| c.as_str().and_then(WarningCode::parse))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad(format!("`warnings` holds codes: {}", WarningCode::ALL.map(WarningCode::id).join(", "))))?,
    };
    let preview = match params.get("preview") {
        None | Some(Json::Null) => Preview::Named(None),
        Some(Json::String(_)) => Preview::Named(one_of(params, "preview", PREVIEWS)?),
        Some(draft) => {
            Preview::Draft(Box::new(serde_json::from_value(draft.clone()).map_err(|e| bad(format!("`preview` is not an import draft: {e}")))?))
        }
    };
    let dialogs = match params.get("dialogs") {
        None | Some(Json::Null) => Map::new(),
        Some(Json::Object(m)) => {
            for (name, data) in m {
                if !DIALOGS.contains(&name.as_str()) || !data.is_object() {
                    return Err(bad(format!("`dialogs` maps a dialog ({}) to the data keys it changes", DIALOGS.join(", "))));
                }
            }
            m.clone()
        }
        Some(_) => return Err(bad("`dialogs` must be an object")),
    };
    Ok(Settings {
        ms: ms(params, "ms", d.ms)?,
        rows,
        total,
        items,
        object: p::opt_str(params, "object")?.map(str::to_owned),
        step: opt_steps(params)?,
        step_ms: ms(params, "stepMs", d.step_ms)?,
        stop_step: opt_step(params, "stopStep", &[Step::Undoing, Step::Cleaning])?,
        stop_ms: ms(params, "stopMs", d.stop_ms)?,
        preview_ms: ms(params, "previewMs", d.preview_ms)?,
        fail: params.get("fail").filter(|f| !f.is_null()).map(fail_of).transpose()?,
        warnings,
        preview,
        tools: one_of(params, "tools", TOOLS)?.unwrap_or(d.tools),
        facts: one_of(params, "facts", FACTS)?,
        dialogs,
        leftover: p::opt_str(params, "leftover")?.map(str::to_owned),
    })
}

/// `test.fakeTransfer`: arms the session's fakes with these settings, replacing the last ones.
/// `leftover` also lists an interrupted replace of that target on the active connection now (and on
/// every connect, until undone). Answers the settings in force.
fn arm(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let settings = settings_of(params)?;
    let mut fakes = s.fakes.take().unwrap_or_default();
    fakes.settings = settings;
    s.fakes = Some(fakes);
    if let Some(id) = s.state.connection(Which::Active).map(|c| c.id) {
        after_connect(s, id);
    }
    let st = s.fakes.as_ref().map(|f| f.settings.clone()).unwrap_or_default();
    let mut answer = params.as_object().cloned().unwrap_or_default();
    for (key, v) in [("ms", st.ms), ("rows", st.rows), ("stepMs", st.step_ms), ("stopMs", st.stop_ms), ("previewMs", st.preview_ms)] {
        answer.insert(key.into(), json!(v));
    }
    Ok(Outcome::Done(Json::Object(answer)))
}

/// After connection `id` connected: the armed leftover is listed on it.
pub(crate) fn after_connect(s: &mut Session, id: ConnectionId) {
    let Some(fakes) = s.fakes.as_mut() else { return };
    let Some(target) = fakes.settings.leftover.clone() else { return };
    if s.state.leftovers.iter().any(|l| l.connection == id && l.target == target) {
        return;
    }
    fakes.journals = fakes.journals.saturating_add(1);
    let journal = format!("fake{:04}", fakes.journals);
    s.state.leftovers.push(Leftover { connection: id, journal, target });
}

// ---- the hook in `Session::execute` ---------------------------------------------------------------

/// What command `id` answers with fakes armed: a dialog's data with the fakes' values on it, or
/// the fake where the real command answered "comes later". Unarmed, `result` as it is.
pub(crate) fn instead(s: &mut Session, id: &'static str, params: &Json, result: Result<Outcome, EngineError>) -> Result<Outcome, EngineError> {
    if s.fakes.is_none() || !FAKED.contains(&id) {
        return result;
    }
    match result {
        Ok(Outcome::Done(done)) if done.get("dialog").is_some() => s.guarded(id, |s| dialog(s, done)),
        Err(EngineError::Disabled { why, .. }) if why == COMES_LATER && !cmd::dialog_param(params).unwrap_or(false) => {
            s.guarded(id, |s| run(s, id, params))
        }
        other => other,
    }
}

fn settings(s: &Session) -> Settings {
    s.fakes.as_ref().map(|f| f.settings.clone()).unwrap_or_default()
}

fn run(s: &mut Session, id: &'static str, params: &Json) -> Result<Outcome, EngineError> {
    let st = settings(s);
    if let Some(fail) = st.fail.as_ref().filter(|f| f.after_ms.is_none() && FAIL_CODES[..AT_ONCE].contains(&f.code))
        && id != "database.findTools"
        && id != "database.inspectFile"
        && id != "database.setTool"
        && id != "import.preview"
    {
        let ctx = Ctx::of(s, id, params)?;
        return Err(failure(fail, &ctx).0);
    }
    match id {
        "table.export" | "query.export" => export_one(s, id, params, st),
        "schema.exportTables" => export_tables(s, params, st),
        "table.import" | "schema.importNewTable" => import_table(s, id, params, st),
        "import.preview" => preview(s, params, st),
        "database.export" => database_export(s, params, st),
        "database.import" => database_import(s, params, st),
        "database.inspectFile" => inspect_file(s, params, st),
        "database.findTools" => find_tools(s, params, st),
        "database.setTool" => Ok(Outcome::Done(json!({ "family": p::str(params, "family")?, "path": params.get("path") }))),
        "database.undoInterrupted" => undo(s, params, st),
        _ => Err(cmd::comes_later()),
    }
}

// ---- dialogs ------------------------------------------------------------------------------------

/// The pushed dialog's data: a suggested file name and a tool where the real data has none yet,
/// then the armed `dialogs` values, each of which must be a key the real data has.
fn dialog(s: &mut Session, done: Json) -> Result<Outcome, EngineError> {
    let st = settings(s);
    let tool = active_family(s).map(|(family, major)| tool_state(&st.tools, family, &major, dump_tool(family)));
    let Some(UiRequest::Dialog { name, data }) = s.ui_requests.iter_mut().rev().find(|r| matches!(r, UiRequest::Dialog { .. })) else {
        return Ok(Outcome::Done(done));
    };
    let ext = |data: &Json| data["options"]["format"].as_str().unwrap_or("csv").to_owned();
    let suggested = match *name {
        "queryExport" => Some(format!("result-{}.{}", cmd::export::stamp(), ext(data))),
        "exportDatabase" => {
            let database = data["database"].as_str().unwrap_or("database").to_owned();
            Some(format!(
                "{database}-{}.{}",
                cmd::export::stamp(),
                if tool.as_ref().is_some_and(|t| t.family == "postgres") { "dump" } else { "sql" }
            ))
        }
        _ => None,
    };
    if let (Some(name), Some(slot)) = (suggested, data.get_mut("suggested"))
        && slot.is_null()
    {
        *slot = json!(name);
    }
    if *name == "exportDatabase"
        && let Some(slot) = data.get_mut("tool")
        && slot.is_null()
    {
        *slot = serde_json::to_value(&tool).unwrap_or_default();
    }
    if let Some(Json::Object(over)) = st.dialogs.get(*name) {
        let dialog_name = *name;
        for (key, v) in over {
            match data.get_mut(key) {
                Some(slot) => *slot = v.clone(),
                None => {
                    let e = bad(format!("test.fakeTransfer's `dialogs.{dialog_name}` sets `{key}`, which the dialog's data does not have"));
                    s.ui_requests.pop();
                    return Err(e);
                }
            }
        }
    }
    Ok(Outcome::Done(done))
}

// ---- what a fake knows about where it runs -------------------------------------------------------

/// The active connection's tool family and its server's version, `None` on SQLite.
fn active_family(s: &Session) -> Option<(ToolFamily, String)> {
    let c = s.state.connection(Which::Active)?;
    family_of(c.config.kind).map(|f| (f, c.info.version.clone()))
}

fn family_of(kind: DbKind) -> Option<ToolFamily> {
    match kind {
        DbKind::Postgres => Some(ToolFamily::Postgres),
        DbKind::MySql => Some(ToolFamily::Mysql),
        DbKind::MariaDb => Some(ToolFamily::Mariadb),
        DbKind::Sqlite => None,
    }
}

/// What a failure names: the command, the file, the connection's kind and database, a table.
struct Ctx {
    id: &'static str,
    /// The command's file or folder, as the real checks took it; `None` for a command without one.
    path: Option<PathBuf>,
    kind: DbKind,
    version: String,
    database: String,
    schema: String,
    table: String,
}

impl Ctx {
    fn of(s: &Session, id: &'static str, params: &Json) -> Result<Ctx, EngineError> {
        let c = s.state.connection(Which::Active);
        // Checked as the real command checks it (an isolated run's folders included): a fake never
        // makes up a path the real checks did not give.
        let path = match cmd::transfer_path(s, params, "path")? {
            Some(path) => Some(path),
            None => cmd::transfer_path(s, params, "folder")?,
        };
        Ok(Ctx {
            id,
            path,
            kind: c.map_or(DbKind::Postgres, |c| c.config.kind),
            version: c.map_or_else(String::new, |c| c.info.version.clone()),
            database: p::opt_str(params, "database")?
                .map(str::to_owned)
                .or_else(|| c.map(|c| c.config.database.clone()).filter(|d| !d.is_empty()))
                .unwrap_or_else(|| "app_db".into()),
            schema: p::opt_str(params, "schema")?.unwrap_or("public").to_owned(),
            table: p::opt_str(params, "table")?.unwrap_or("prices").to_owned(),
        })
    }
}

// ---- tools and files ----------------------------------------------------------------------------

/// The major version a tool needs for a server of `version` (`14.19` → `14`, MySQL `8.0.46` → `8.0`).
fn needed(family: ToolFamily, version: &str) -> String {
    let parts: Vec<&str> = version.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).collect();
    match family {
        ToolFamily::Postgres => parts.first().copied().unwrap_or("18").to_owned(),
        _ => parts.iter().take(2).copied().collect::<Vec<_>>().join("."),
    }
}

fn dump_tool(family: ToolFamily) -> &'static str {
    match family {
        ToolFamily::Postgres => "pg_dump",
        ToolFamily::Mysql => "mysqldump",
        ToolFamily::Mariadb => "mariadb-dump",
    }
}

/// The tool an archive's import needs.
const RESTORE: &str = "pg_restore";

/// A [`ToolState`] for `tool` as `database.findTools` would find it on Ubuntu 26.04, for case
/// `case` of [`TOOLS`], built by the real rules: `install` by `install_hint` (`unknownSystem`: a
/// system dbee knows no package of), a misfit's words as the real search words them.
fn tool_state(case: &str, family: ToolFamily, server: &str, tool: &str) -> ToolState {
    use dbee_dump::tools::{Misfit, Os, OsRelease, Version, install_hint};
    let at_least = needed(family, server);
    let other_family = |is: ToolFamily| Some(cmd::database::misfit_words(&Misfit::WrongFamily { is, needed: family }));
    let (fitting, other) = match family {
        ToolFamily::Postgres => {
            let older = at_least.parse::<u32>().map_or(13, |m| m.saturating_sub(1).max(9));
            (
                ToolFound { tool: tool.into(), version: "18.1".into(), path: format!("/usr/lib/postgresql/18/bin/{tool}"), fits: true, why: None },
                ToolFound {
                    tool: tool.into(),
                    version: format!("{older}.22"),
                    path: format!("/usr/lib/postgresql/{older}/bin/{tool}"),
                    fits: false,
                    why: Some(cmd::database::misfit_words(&Misfit::OlderThan(at_least.clone()))),
                },
            )
        }
        ToolFamily::Mysql => (
            ToolFound { tool: tool.into(), version: "8.4.6".into(), path: "/usr/bin/mysqldump".into(), fits: true, why: None },
            ToolFound {
                tool: "mariadb-dump".into(),
                version: "11.8.3".into(),
                path: "/usr/bin/mariadb-dump".into(),
                fits: false,
                why: other_family(ToolFamily::Mariadb),
            },
        ),
        ToolFamily::Mariadb => (
            ToolFound { tool: tool.into(), version: "11.8.3".into(), path: "/usr/bin/mariadb-dump".into(), fits: true, why: None },
            ToolFound {
                tool: "mysqldump".into(),
                version: "8.4.6".into(),
                path: "/usr/bin/mysqldump".into(),
                fits: false,
                why: other_family(ToolFamily::Mysql),
            },
        ),
    };
    let chosen = |picked: bool| Some(ToolChosen { tool: fitting.tool.clone(), version: fitting.version.clone(), path: fitting.path.clone(), picked });
    // The other MySQL-family client, found in `/usr/bin`, is the package manager's.
    let other_installed = family != ToolFamily::Postgres;
    let hint = |id: &str, version_id: &str| {
        let release = OsRelease { id: id.into(), version_id: version_id.into() };
        let needs = Version::parse(&at_least).unwrap_or(Version { major: 0, minor: 0, patch: 0 });
        Some(cmd::database::install(install_hint(Os::Linux, Some(&release), family, needs, other_installed)))
    };
    let base = ToolState {
        family: family.as_str().into(),
        needs: ToolNeed { tool: tool.into(), at_least: at_least.clone() },
        formats: formats(family, server, tool, matches!(case, "found" | "picked")),
        ..ToolState::default()
    };
    match case {
        "missing" => ToolState { found: vec![other], install: hint("ubuntu", "26.04"), ..base },
        "unknownSystem" => ToolState { found: vec![other], install: hint("solus", "4.7"), ..base },
        "noVersion" => {
            let silent =
                ToolFound { version: String::new(), fits: false, why: Some(cmd::database::misfit_words(&Misfit::NoVersion)), ..fitting.clone() };
            ToolState { found: vec![silent, other], install: hint("ubuntu", "26.04"), ..base }
        }
        "sandboxed" => ToolState {
            sandboxed: true,
            refusal: Some(Refusal {
                why: Words::new("sandboxed", "This build of dbee runs in a sandbox, where it cannot run the database tools."),
                what_to_do: Words::new("useAnotherBuild", "Use the .deb, .rpm or AppImage build to export or import whole databases."),
            }),
            ..base
        },
        "refused" => ToolState {
            chosen: chosen(false),
            found: vec![fitting, other],
            refusal: Some(Refusal {
                why: Words::new(
                    "verifyFullWithoutCa",
                    format!("The connection checks the server's name against its certificate, which {tool} cannot do without a CA file."),
                ),
                what_to_do: Words::new("setCaFile", "Set a CA file in the connection's TLS settings."),
            }),
            ..base
        },
        // The fitting tool lies in a folder others may write to: listed, never run, nothing chosen.
        "notTrusted" => {
            let folder = fitting.path.rsplit_once('/').map_or("", |(f, _)| f).to_owned();
            let why = cmd::database::misfit_words(&Misfit::NotTrusted(format!("{folder} is writable by others")));
            let untrusted = ToolFound { version: String::new(), fits: false, why: Some(why), ..fitting.clone() };
            ToolState { found: vec![untrusted, other], install: hint("ubuntu", "26.04"), ..base }
        }
        // The fitting tool did not answer `--version` in time: nothing chosen, nothing kept.
        "notAnswered" => {
            let why = cmd::database::misfit_words(&Misfit::NoAnswer);
            let silent = ToolFound { version: String::new(), fits: false, why: Some(why), ..fitting.clone() };
            ToolState { found: vec![silent, other], install: hint("ubuntu", "26.04"), ..base }
        }
        _ => ToolState { chosen: chosen(case == "picked"), found: vec![fitting, other], ..base },
    }
}

/// The formats an export of `family` writes, as the real tool state lists them: each fits when
/// the case's tool can run (the fitting tool is new enough for each), with what each needs. An
/// import's state (`tool` is `pg_restore`) lists none.
fn formats(family: ToolFamily, server: &str, tool: &str, runs: bool) -> Vec<FormatFit> {
    use dbee_dump::tools::{Need as ToolRun, Version};
    if tool == RESTORE {
        return Vec::new();
    }
    let server = Version::parse(server).unwrap_or(Version { major: 18, minor: 0, patch: 0 });
    let needs = match family {
        ToolFamily::Postgres => vec![("archive", ToolRun::Export { family, server }), ("sql", ToolRun::PgPlainExport { server })],
        _ => vec![("sql", ToolRun::Export { family, server })],
    };
    needs
        .into_iter()
        .map(|(format, need)| FormatFit {
            format: format.into(),
            fits: runs,
            needs: ToolNeed { tool: need.tool().into(), at_least: need.at_least() },
            // The fitting Postgres tool is 18.1: what it writes needs 17 or newer to restore.
            restore_needs: (runs && family == ToolFamily::Postgres)
                .then(|| ToolNeed { tool: if format == "archive" { "pg_restore" } else { "psql" }.into(), at_least: "17".into() }),
        })
        .collect()
}

fn dump_kind(kind: DbKind) -> DumpKind {
    match kind {
        DbKind::Postgres => DumpKind::PgSql,
        DbKind::MySql => DumpKind::MysqlSql,
        DbKind::MariaDb => DumpKind::MariadbSql,
        DbKind::Sqlite => DumpKind::SqliteSql,
    }
}

fn made_by(kind: DbKind) -> MadeBy {
    let (tool, version) = match kind {
        DbKind::Postgres => ("pg_dump", "18.1"),
        DbKind::MySql => ("mysqldump", "8.4.6"),
        DbKind::MariaDb => ("mariadb-dump", "11.8.3"),
        DbKind::Sqlite => ("sqlite3", "3.50.4"),
    };
    MadeBy { tool: tool.into(), version: Some(version.into()) }
}

/// `database.inspectFile`'s facts for case `case` of [`FACTS`], on a connection of `kind`; an
/// archive that fits carries `restore`, the `pg_restore` its import needs.
fn file_facts(case: &str, kind: DbKind, database: &str, restore: Option<ToolState>) -> FileFacts {
    let product = |kind: DbKind| match kind {
        DbKind::Postgres => "PostgreSQL",
        DbKind::MySql => "MySQL",
        DbKind::MariaDb => "MariaDB",
        DbKind::Sqlite => "SQLite",
    };
    let plain = FileFacts {
        kind: dump_kind(kind),
        compressed: false,
        source: Some(DumpSource {
            engine: product(kind).into(),
            version: Some(made_by(kind).version.unwrap_or_default()),
            database: Some(database.into()),
        }),
        made_by: Some(made_by(kind)),
        made: Some("2026-12-01 14:30:00".into()),
        complete: Some(true),
        has_drops: true,
        has_owners: kind == DbKind::Postgres,
        fits: true,
        suggested_name: Some(dbee_dump::inspect::suggested_name(
            Some(database),
            Some("2026-12-01 14:30:00"),
            None,
            &[],
            dbee_dump::inspect::PG_NAME_BYTES,
        )),
        ..FileFacts::default()
    };
    let archive = || {
        let tables = ["orders", "customers", "products", "invoices"].map(|n| TableRef { schema: "public".into(), name: n.into() });
        FileFacts {
            kind: DumpKind::PgArchive,
            source: Some(DumpSource { engine: "PostgreSQL".into(), version: Some("18.1".into()), database: Some(database.into()) }),
            made_by: Some(made_by(DbKind::Postgres)),
            archive_format: Some("1.16".into()),
            has_owners: true,
            tables: Some(tables.to_vec()),
            objects: Some(ObjectCounts { tables: 4, views: 2, routines: 3, triggers: 1, events: 0 }),
            fits: kind == DbKind::Postgres,
            why: (kind != DbKind::Postgres)
                .then(|| Words::new("otherEngine", format!("This file is a PostgreSQL archive; this connection is {}.", product(kind)))),
            what_to_do: (kind != DbKind::Postgres).then(|| Words::new("useOtherConnection", "Import it into a PostgreSQL connection.")),
            tool: restore.clone().filter(|_| kind == DbKind::Postgres),
            ..plain.clone()
        }
    };
    match case {
        "archive" => archive(),
        "olderTarget" => FileFacts { older_target: Some(Versions { file: "PostgreSQL 18".into(), server: "PostgreSQL 14".into() }), ..archive() },
        "dataOnly" | "rowsRefused" => FileFacts { data_only: true, has_drops: false, has_owners: false, ..plain },
        "compressed" => FileFacts { compressed: true, ..plain },
        "incomplete" => FileFacts { complete: Some(false), ..plain },
        "mismatch" => {
            let other = if kind == DbKind::MySql { DbKind::Postgres } else { DbKind::MySql };
            FileFacts {
                kind: dump_kind(other),
                source: Some(DumpSource { engine: product(other).into(), version: made_by(other).version, database: Some(database.into()) }),
                made_by: Some(made_by(other)),
                fits: false,
                why: Some(Words::new("otherEngine", format!("This file is a {} dump; this connection is {}.", product(other), product(kind)))),
                what_to_do: Some(Words::new("useOtherConnection", format!("Import it into a {} connection.", product(other)))),
                ..plain
            }
        }
        _ => plain,
    }
}

/// What a replace with the fake file would do, as the real `replaces` says it: of rows for a file
/// of rows (`rowsRefused`: two foreign keys of other tables refuse it); else of the objects a whole dump makes (`replaceRefused`: an outside view refuses it;
/// an archive with `tables` picked: those tables only, named in `picked`). The token is fixed:
/// the fakes take any `confirmed`.
fn fake_replaces(case: &str, data_only: bool, params: &Json) -> Replaces {
    let token = "0f0f0f0f0f0f0f0f".to_owned();
    let public = |n: &str| format!("public.{n}");
    if data_only {
        return Replaces {
            schema: "public".into(),
            tables: vec!["orders".into(), "customers".into()],
            rows_of: vec![public("customers"), public("orders")],
            triggers: vec![OnTable { table: public("orders"), name: "orders_stamp".into() }],
            trigger_count: 1,
            refused: (case == "rowsRefused").then(|| {
                Vec::from(["invoices", "returns"].map(|t| Dependent {
                    kind: "foreignKey".into(),
                    schema: Some("public".into()),
                    name: format!("{t}.{t}_order_id_fkey"),
                    depends_on: public("orders"),
                    change: None,
                }))
            }),
            token,
            ..Replaces::default()
        };
    }
    let picked: Option<Vec<TableRef>> = params.get("tables").and_then(Json::as_array).filter(|_| case == "archive").map(|t| {
        t.iter()
            .filter_map(|x| Some(TableRef { schema: x.get("schema")?.as_str()?.to_owned(), name: x.get("table")?.as_str()?.to_owned() }))
            .collect()
    });
    let tables: Vec<String> = match &picked {
        Some(p) => p.iter().map(|t| format!("{}.{}", t.schema, t.name)).collect(),
        None => ["customers", "invoices", "orders", "products"].map(public).to_vec(),
    };
    let mut objects = tables.clone();
    if picked.is_none() {
        objects.extend([public("orders_id_seq"), public("orders_pkey"), public("order_totals")]);
    }
    let refused = if case == "replaceRefused" {
        vec![Dependent {
            kind: "view".into(),
            schema: Some("reports".into()),
            name: "order_summary".into(),
            depends_on: public("orders"),
            change: None,
        }]
    } else {
        Vec::new()
    };
    Replaces {
        rows_of: tables.iter().filter(|t| !t.ends_with("invoices")).cloned().collect(),
        triggers: vec![OnTable { table: public("orders"), name: "orders_stamp".into() }],
        trigger_count: 1,
        existed: Some(objects.iter().filter(|o| !o.ends_with("invoices")).cloned().collect()),
        objects: Some(objects),
        refused: Some(refused),
        lost: Some(vec![
            Lost {
                kind: "table".into(),
                object: public("orders"),
                owner: "app_owner".into(),
                grants: vec!["reporting SELECT".into(), "reporting UPDATE (status)".into()],
                gives_back: Vec::new(),
                message: "The replace makes public.orders again: it is made again owned by the importing account, not app_owner; its grants (reporting SELECT, reporting UPDATE (status)) are not made again.".into(),
            },
            Lost {
                kind: "function".into(),
                object: format!("{}(integer)", public("order_total")),
                owner: "app_owner".into(),
                grants: Vec::new(),
                gives_back: vec!["PUBLIC EXECUTE".into()],
                message: "The replace makes public.order_total(integer) again: it is made again owned by the importing account, not app_owner; the replace gives PUBLIC EXECUTE back: that right was revoked, and the function is made again with the server's default rights.".into(),
            },
        ]),
        gone: Some(vec![
            Gone {
                kind: "comment".into(),
                table: public("orders"),
                name: None,
                make_again: Some("COMMENT ON TABLE public.orders IS 'Orders as placed';".into()),
                message: gone_words("comment", "public", "orders", ""),
            },
            Gone {
                kind: "policy".into(),
                table: public("orders"),
                name: Some("orders_by_owner".into()),
                make_again: Some("CREATE POLICY orders_by_owner ON public.orders AS PERMISSIVE FOR ALL TO PUBLIC USING ((owner = CURRENT_USER));".into()),
                message: gone_words("policy", "public", "orders", "orders_by_owner"),
            },
        ]),
        gone_count: Some(2),
        picked,
        token,
        ..Replaces::default()
    }
}

/// The facts case for `path`: the armed one, else by its name.
fn facts_case(st: &Settings, path: &Path) -> String {
    if let Some(case) = &st.facts {
        return case.clone();
    }
    let name = path.to_string_lossy();
    if name.ends_with(".dump") {
        "archive".into()
    } else if name.ends_with(".gz") {
        "compressed".into()
    } else {
        "plain".into()
    }
}

// ---- failures -----------------------------------------------------------------------------------

/// The error `fail` makes, and what `lastTransfer` adds for it (a tool's command and output). With
/// `leftTable` on `schema.importNewTable`, the new table is named as left on the server.
fn failure(fail: &Fail, ctx: &Ctx) -> (EngineError, Option<(String, String)>) {
    let (mut e, extra) = failure_of(fail, ctx);
    if fail.left_table
        && ctx.id == "schema.importNewTable"
        && let EngineError::Db { message, data, .. } = &mut e
    {
        let before = message.trim_end_matches('.').to_owned();
        *message = format!("{before}. The new table {}.{} could not be dropped again (connection lost): drop it by hand.", ctx.schema, ctx.table);
        if !data.is_object() {
            *data = json!({});
        }
        if let Some(o) = data.as_object_mut() {
            o.insert("leftTable".into(), json!({ "schema": ctx.schema, "name": ctx.table }));
        }
    }
    (e, extra)
}

/// The error `fail` makes, before [`failure`]'s `leftTable`.
fn failure_of(fail: &Fail, ctx: &Ctx) -> (EngineError, Option<(String, String)>) {
    let family = family_of(ctx.kind).unwrap_or(ToolFamily::Postgres);
    let tools = |case: &str| tool_state(case, family, if ctx.version.is_empty() { "18.1" } else { &ctx.version }, dump_tool(family));
    // A command without a file names none (an empty path).
    let path = ctx.path.clone().unwrap_or_default();
    let transfer = |e: TransferError, message: String| (e.into_error(message), None);
    let database = |e: DatabaseError, message: String| (e.into_error(message), None);
    match fail.code {
        "server" if ctx.id == "database.import" => {
            // A statement of the file the server rejected (dbee's executor): where, and the cause
            // as classified from the server's code.
            let known = fail.known.unwrap_or(Some(Cause::RoleMissing));
            let (server_code, object, message, statement) = match known {
                Some(Cause::LockTimeout) => (
                    "55P03",
                    Some("public.orders"),
                    "canceling statement due to lock timeout",
                    "ALTER TABLE ONLY public.orders ADD CONSTRAINT orders_pkey PRIMARY KEY (id)",
                ),
                Some(Cause::Deadlock) => (
                    "40P01",
                    Some("public.orders"),
                    "deadlock detected",
                    "ALTER TABLE ONLY public.orders ADD CONSTRAINT orders_pkey PRIMARY KEY (id)",
                ),
                Some(Cause::OlderTarget) => (
                    "42704",
                    Some("transaction_timeout"),
                    "unrecognized configuration parameter \"transaction_timeout\"",
                    "SET transaction_timeout = 0",
                ),
                _ => ("42704", Some("app_owner"), "role \"app_owner\" does not exist", "ALTER TABLE public.orders OWNER TO app_owner"),
            };
            let object = fail.object.clone().unwrap_or_else(|| object.filter(|_| known.is_some()).map(str::to_owned));
            let rejected = ServerError {
                line: Some(4120),
                statement: Some(statement.into()),
                server_code: fail.server_code.clone().unwrap_or_else(|| server_code.into()),
                message: message.into(),
                detail: Some("Raised for the statement at line 4120 of the file.".into()),
                hint: Some("Change or remove that statement in the file, then import it again.".into()),
                known,
                object,
                ..ServerError::default()
            };
            let first = format!("Line 4120: the server refused the statement: {message}.");
            database(DatabaseError::Server(rejected), first)
        }
        "server" => {
            let server_code = fail.server_code.clone().unwrap_or_else(|| "23502".into());
            transfer(
                TransferError::Server(ServerError {
                    server_code,
                    message: "null value in column \"product\" violates not-null constraint".into(),
                    row: Some(2),
                    line: Some(3),
                    column: Some("product".into()),
                    table_column: Some("product".into()),
                    ..ServerError::default()
                }),
                "Row 2: the server refused it: null value in column \"product\" violates not-null constraint.".into(),
            )
        }
        "connectionLost" => {
            transfer(TransferError::ConnectionLost { row: Some(812) }, "The connection was lost at row 812; nothing was imported.".into())
        }
        "sameKey" => transfer(
            TransferError::SameKey { row: 2, line: Some(3), key: json!({ "id": "2" }) },
            format!("Row 2: {} already has a row with id 2.", ctx.table),
        ),
        "badValue" => transfer(
            TransferError::BadValue { row: 3, line: Some(4), column: "valid_from".into(), value: "31.02.2026".into() },
            "Row 3: valid_from \"31.02.2026\" is not a date.".into(),
        ),
        "badFile" => transfer(
            TransferError::BadFile { path, row: Some(7), line: Some(8), message: "row 7 has 4 fields; the header has 5".into(), cut: None },
            "The file cannot be read: row 7 has 4 fields; the header has 5.".into(),
        ),
        "fileChanged" => transfer(TransferError::FileChanged { path }, "The file changed since it was previewed. Look at it again.".into()),
        "file" => transfer(
            TransferError::File { path, os: "Permission denied (os error 13)".into() },
            "The file cannot be opened: permission denied.".into(),
        ),
        "noColumns" => transfer(
            TransferError::NoColumns { file_columns: vec!["a".into(), "b".into(), "c".into()] },
            format!("No column of the file matches a column of {}.", ctx.table),
        ),
        "badMapping" => {
            let why = fail.why.clone().unwrap_or_else(|| "needsValue".into());
            transfer(
                TransferError::BadMapping { column: "currency".into(), why },
                "currency needs a value: it is NOT NULL and has no default.".into(),
            )
        }
        "toolMissing" => {
            let state = tools("missing");
            let message = format!("{} {} or newer is needed, and none was found.", state.needs.tool, state.needs.at_least);
            database(DatabaseError::ToolMissing(Box::new(state)), message)
        }
        "toolRefused" => {
            let refusal = tools("refused").refusal.unwrap_or_default();
            let message = refusal.why.message.clone();
            database(DatabaseError::ToolRefused(refusal), message)
        }
        "toolFailed" => {
            let known = fail.known.unwrap_or(Some(Cause::RoleMissing));
            let default_object = match known {
                Some(Cause::RoleMissing) => Some("app_owner"),
                Some(Cause::DefinerMissing) => Some("'report'@'%'"),
                Some(Cause::LockTimeout | Cause::Deadlock) => Some("public.orders"),
                Some(Cause::OlderTarget) => Some("transaction_timeout"),
                Some(Cause::AuthPlugin) => Some("caching_sha2_password"),
                _ => None,
            };
            let object = fail.object.clone().unwrap_or_else(|| default_object.map(str::to_owned));
            let versions = matches!(known, Some(Cause::OlderTarget | Cause::ArchiveTooNew))
                .then(|| Versions { file: "PostgreSQL 18".into(), server: "PostgreSQL 14".into() });
            let tool = if family == ToolFamily::Postgres { "pg_restore" } else { dump_tool(family) };
            let first_line = match (known, &object) {
                (Some(Cause::RoleMissing), Some(o)) => format!("{tool}: error: could not execute query: ERROR:  role \"{o}\" does not exist"),
                (Some(Cause::OlderTarget), Some(o)) => {
                    format!("{tool}: error: could not execute query: ERROR:  unrecognized configuration parameter \"{o}\"")
                }
                (Some(Cause::Deadlock), _) => format!("{tool}: error: could not execute query: ERROR:  deadlock detected"),
                _ => format!("{tool}: error: the server refused a statement"),
            };
            let output = format!(
                "{tool}: connecting to database for restore\n{tool}: creating TABLE \"public.orders\"\n{first_line}\n{tool}: warning: errors ignored on restore: 1"
            );
            let message = first_line.clone();
            (
                DatabaseError::ToolFailed(ToolFailed { tool: tool.into(), exit: Some(1), first_line, known, object, versions }).into_error(message),
                Some((format!("{tool} --verbose --exit-on-error --dbname {} {}", ctx.database, path.display()), output)),
            )
        }
        "dumpMismatch" => {
            let other = if ctx.kind == DbKind::MySql { DbKind::Postgres } else { DbKind::MySql };
            database(
                DatabaseError::DumpMismatch { file_kind: dump_kind(other), connection_kind: ctx.kind.id().into() },
                "This file is for another kind of database.".into(),
            )
        }
        "dumpRefused" => database(
            DatabaseError::DumpRefused {
                why: Words::new("changesServer", "The file changes the server's settings (ALTER SYSTEM), which an import never does."),
                object: Some("work_mem".into()),
                statement: Some("ALTER SYSTEM SET work_mem = '64MB'".into()),
                line: Some(12),
                what_to_do: Words::new("removeStatement", "Remove that statement from the file and import it again."),
            },
            "Line 12: the file changes the server's settings; nothing was imported.".into(),
        ),
        "dumpIncomplete" => database(
            DatabaseError::DumpIncomplete { made_by: made_by(ctx.kind) },
            "The file ends early: it has no end mark, so it was cut; nothing was imported.".into(),
        ),
        "replaceRefused" => {
            let kinds = ["view", "rule", "policy", "trigger"];
            let objects = (0..fail.count)
                .map(|i| Dependent {
                    kind: kinds.get(i % kinds.len()).copied().unwrap_or("view").into(),
                    schema: Some("reporting".into()),
                    name: format!("orders_summary_{}", i + 1),
                    depends_on: "public.orders".into(),
                    change: None,
                })
                .collect();
            database(
                DatabaseError::ReplaceRefused {
                    objects,
                    what_to_do: Words::new("dropOrInclude", "Drop them or put them in the file, then replace again."),
                },
                format!("{} object(s) outside the file depend on what it replaces; nothing was changed.", fail.count),
            )
        }
        "foreignKeyFails" => database(
            DatabaseError::ForeignKeyFails(ForeignKeyFails {
                constraint: "invoices_order_id_fkey".into(),
                table: "billing.invoices".into(),
                references: "public.orders".into(),
                sample: json!({ "order_id": 4182 }),
            }),
            "billing.invoices would point at orders the file does not have (invoices_order_id_fkey); nothing was changed.".into(),
        ),
        _ => database(DatabaseError::ReplaceRunning { target: ctx.database.clone() }, format!("Another dbee is replacing {} now.", ctx.database)),
    }
}

// ---- the timed job -----------------------------------------------------------------------------------

/// What one fake transfer does.
struct Plan {
    kind: TransferKind,
    connection: ConnectionId,
    from: TransferFrom,
    file: Option<PathBuf>,
    total: Option<u64>,
    bytes_total: Option<u64>,
    items: Option<u64>,
    /// Bytes an export writes as it goes (its files are written at the end).
    bytes_out: u64,
    objects: Vec<String>,
    /// The step it is in while it works (`undoing` for an undo).
    during: Option<Step>,
    /// The steps after the work, in order.
    last: Vec<Step>,
    on_stop: Option<Step>,
    /// The files an export writes, at the end.
    writes: Vec<(PathBuf, String)>,
    /// The result, without `job`, `ms` and `warnings`.
    result: Json,
    /// What a success also changes.
    then: Option<Box<dyn FnOnce(&mut Session) + Send>>,
    ctx: Ctx,
}

enum Ended {
    Done,
    Cancelled,
    Failed,
}

fn start(s: &mut Session, id: &'static str, st: Settings, plan: Plan) -> Result<Outcome, EngineError> {
    let Plan { kind, connection, from, file, total, bytes_total, items, bytes_out, objects, during, last, on_stop, writes, result, then, ctx } = plan;
    let stop = Arc::new(Stop::default());
    let progress = Arc::new(Progress::new(total, bytes_total, items));
    progress.set_step(during);
    let (job_stop, job_progress) = (Arc::clone(&stop), Arc::clone(&progress));
    let fail = st.fail.clone().filter(|f| !FAIL_CODES[..AT_ONCE].contains(&f.code) || f.after_ms.is_some());
    let fail_at = fail.as_ref().map(|f| f.after_ms.unwrap_or(st.ms / 2));
    let (work, rows, step_ms, stop_ms) = (st.ms, st.rows, st.step_ms, st.stop_ms);
    let object = st.object.clone();
    let warnings: Vec<Warning> = st.warnings.iter().map(|c| warning(*c)).collect();
    let began = Instant::now();
    let started = Started { kind, connection, from, file, stop, progress };
    let work = move |_| async move {
        let p = job_progress;
        let ended = 'run: {
            loop {
                let elapsed = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
                if fail_at.is_some_and(|at| elapsed >= at) {
                    break 'run Ended::Failed;
                }
                if elapsed >= work {
                    break;
                }
                let share = |n: u64| u64::try_from(u128::from(n) * u128::from(elapsed) / u128::from(work.max(1))).unwrap_or(n);
                p.rows.store(share(rows), Ordering::Relaxed);
                p.bytes.store(share(bytes_total.unwrap_or(bytes_out)), Ordering::Relaxed);
                if let Some(n) = items {
                    let done = share(n);
                    p.items_done.store(done, Ordering::Relaxed);
                    let i = usize::try_from(done).unwrap_or(0);
                    p.set_object(object.clone().or_else(|| objects.get(i % objects.len().max(1)).cloned()));
                } else if object.is_some() || !objects.is_empty() {
                    let i = usize::try_from(elapsed / 500).unwrap_or(0);
                    p.set_object(object.clone().or_else(|| objects.get(i % objects.len().max(1)).cloned()));
                }
                tokio::select! {
                    () = job_stop.stopped() => {
                        p.set_step(on_stop);
                        tokio::time::sleep(Duration::from_millis(stop_ms)).await;
                        break 'run Ended::Cancelled;
                    }
                    () = tokio::time::sleep(TICK) => {}
                }
            }
            if fail_at.is_some() {
                break 'run Ended::Failed;
            }
            p.rows.store(rows, Ordering::Relaxed);
            p.bytes.store(bytes_total.unwrap_or(bytes_out), Ordering::Relaxed);
            if let Some(n) = items {
                p.items_done.store(n, Ordering::Relaxed);
            }
            for step in last {
                p.set_step(Some(step));
                if step == Step::Committing {
                    // A cancel now does nothing (`cancellable: false`).
                    tokio::time::sleep(Duration::from_millis(step_ms)).await;
                    continue;
                }
                tokio::select! {
                    () = job_stop.stopped() => {
                        p.set_step(on_stop);
                        tokio::time::sleep(Duration::from_millis(stop_ms)).await;
                        break 'run Ended::Cancelled;
                    }
                    () = tokio::time::sleep(Duration::from_millis(step_ms)) => {}
                }
            }
            Ended::Done
        };
        let written = match ended {
            Ended::Done => write_all(&writes),
            _ => Ok(0),
        };
        match (ended, written) {
            (Ended::Done, Ok(bytes)) => {
                let mut r = result;
                if let Some(m) = r.as_object_mut() {
                    m.insert("warnings".into(), serde_json::to_value(&warnings).unwrap_or_default());
                    if m.get("bytes").is_some_and(Json::is_null) {
                        m.insert("bytes".into(), json!(bytes));
                    }
                }
                Ok(r)
            }
            (Ended::Done, Err(e)) => Err(Failed::from(e)),
            (Ended::Cancelled, _) => Err(Failed::from(super::cancelled())),
            (Ended::Failed, _) => match &fail {
                Some(f) => {
                    let (e, extra) = failure(f, &ctx);
                    Err(Failed(Box::new((e, extra.map(|(command, output)| (command, output, 0))))))
                }
                None => Err(Failed::from(cmd::comes_later())),
            },
        }
    };
    let then = move |s: &mut Session| {
        if let Some(then) = then {
            then(s);
        }
    };
    Ok(Outcome::Started(super::start(s, id, started, work, then)))
}

/// Writes each file through a [`PartFile`]: the bytes written. The real
/// checks asked about a file already there, so it is replaced.
fn write_all(writes: &[(PathBuf, String)]) -> Result<u64, EngineError> {
    use std::io::Write as _;

    use dbee_driver::{PartError, PartFile};
    let mut bytes = 0u64;
    for (path, text) in writes {
        let failed = |os: String| super::file_failed(path, os);
        let refused = |e: PartError| failed(if let PartError::Io { os, .. } = e { os } else { e.to_string() });
        let mut part = PartFile::create(path, true, None).map_err(refused)?;
        part.write_all(text.as_bytes()).map_err(|e| failed(e.to_string()))?;
        part.finish().map_err(refused)?;
        bytes = bytes.saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX));
    }
    Ok(bytes)
}

/// A job that only waits a moment, then answers `result` after `then` changed the state.
fn quick(s: &mut Session, id: &'static str, result: Result<Json, EngineError>, then: Option<Box<dyn FnOnce(&mut Session) + Send>>) -> Outcome {
    quick_after(s, id, result, then, QUICK)
}

/// [`quick`], taking `wait`.
fn quick_after(
    s: &mut Session,
    id: &'static str,
    result: Result<Json, EngineError>,
    then: Option<Box<dyn FnOnce(&mut Session) + Send>>,
    wait: Duration,
) -> Outcome {
    Outcome::Started(s.spawn_job(id, async move {
        tokio::time::sleep(wait).await;
        let apply: crate::Apply = Box::new(move |s: &mut Session| {
            if result.is_ok()
                && let Some(then) = then
            {
                then(s);
            }
            result
        });
        apply
    }))
}

fn warning(code: WarningCode) -> Warning {
    let (object, message) = match code {
        WarningCode::SequenceNotAdvanced => {
            ("public.prices_id_seq", "The sequence public.prices_id_seq was not moved past the imported ids: this user may not change it.")
        }
        WarningCode::ContentlessFullText => ("notes_fts", "notes_fts is a contentless full-text table: its text is not in the file."),
        WarningCode::SettingDropped => ("transaction_timeout", "SET transaction_timeout was left out: this server does not know it."),
        WarningCode::RoutineGrantsNotKept => ("app_db.refresh_totals", "The grants on app_db.refresh_totals were not kept: grant them again."),
        WarningCode::ForeignKeyDamagedBefore => (
            "billing.invoices_order_id_fkey",
            "billing.invoices_order_id_fkey already had rows that reference nothing before the import; it was added again without checking them.",
        ),
        WarningCode::ForeignKeyDamagedInFile => {
            ("main.child", "2 row(s) of the file's own tables reference nothing in the file (first: child → parent).")
        }
        WarningCode::ViewBrokenBefore => {
            ("reporting.orders_summary", "reporting.orders_summary already failed before the import; it was left as it was.")
        }
        WarningCode::SettingNotCopied => ("lock_timeout", "The setting lock_timeout was not copied: the server refused it."),
        WarningCode::ColumnRenamed => ("id_2", "The result has the column id more than once: one of them is written as id_2."),
        WarningCode::EventsLeftOut => ("shop", "The file holds none of shop's events: the account lacks the EVENT right to read them."),
        WarningCode::RoutinesLeftOut => {
            ("shop", "The file holds none of shop's procedures and functions: the account lacks the SHOW_ROUTINE right to read them.")
        }
        WarningCode::TriggersLeftOut => ("shop", "The file holds none of shop's triggers: the account lacks the TRIGGER right to read them."),
        WarningCode::MaskingPoliciesLeftOut => (
            "shop",
            "The file holds none of shop's masking policies: the account lacks the SELECT on mysql.column_masking_policy right to read them.",
        ),
        WarningCode::SessionSettingsUnknown => {
            return Warning { code, object: None, message: "Some of the tab's settings could not be read; the query ran again without them.".into() };
        }
        WarningCode::LocalTimeTwice => (
            "created_at",
            "2 value(s) of created_at (the first: 2026-10-25 03:30:00) are a local time the tab's time zone has twice, in the hour its clocks \
             are turned back: the file cannot tell the two instants apart, and loads each as one of them. To keep every instant, run the \
             query on a session in time zone '+00:00' and export again.",
        ),
        WarningCode::DefaultsRepointed => {
            ("numbered", "1 column default read a sequence of the file's own database (shop); it reads the new database's sequence of that name.")
        }
        WarningCode::ZoneNotNamed => {
            return Warning {
                code,
                object: None,
                message: "The values are in the server's own time zone (SYSTEM), which the file cannot name: load it on a session in that zone, or TIMESTAMP values may load as other instants.".into(),
            };
        }
    };
    Warning { code, object: Some(object.into()), message: message.into() }
}

/// `needsConfirm` before replacing files that are there, unless `force`: `overwriteFiles` for a
/// folder of files (`schema.exportTables`), else `overwriteFile`.
fn overwrite(params: &Json, paths: &[PathBuf], folder: bool) -> Result<(), EngineError> {
    if p::bool_or(params, "force", false)? {
        return Ok(());
    }
    let there: Vec<&PathBuf> = paths.iter().filter(|p| p.exists()).collect();
    match there.as_slice() {
        [] => Ok(()),
        [one] if !folder => Err(super::overwrite_question(one)),
        many => Err(super::overwrite_files_question(many.len(), many.first().and_then(|p| p.parent()).unwrap_or(Path::new("")))),
    }
}

/// A small file in `format` with `rows` rows (at most 5 written).
fn sample(format: &str) -> String {
    let rows = [("1", "Coffee", "3.50"), ("2", "Tea", "2.80"), ("3", "Cocoa", "3.10")];
    match format {
        "json" => format!("[\n{}\n]\n", rows.map(|(i, n, p)| format!("  {{\"id\": {i}, \"name\": \"{n}\", \"price\": {p}}}")).join(",\n")),
        "jsonl" => rows.map(|(i, n, p)| format!("{{\"id\": {i}, \"name\": \"{n}\", \"price\": {p}}}\n")).concat(),
        "sql" => rows.map(|(i, n, p)| format!("INSERT INTO \"t\" (\"id\", \"name\", \"price\") VALUES ({i}, '{n}', {p});\n")).concat(),
        _ => format!("id,name,price\n{}", rows.map(|(i, n, p)| format!("{i},{n},{p}\n")).concat()),
    }
}

// ---- the commands --------------------------------------------------------------------------------

fn total(st: &Settings) -> Option<u64> {
    st.total.unwrap_or(Some(st.rows))
}

fn export_one(s: &mut Session, id: &'static str, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let path = cmd::needed_path(s, params, "path")?;
    let format = p::opt_str(params, "format")?.unwrap_or("csv").to_owned();
    let (connection, from, scope) = if id == "query.export" {
        let tab = match p::opt_tab_id(params, "tab")? {
            Some(t) => t,
            None => s.state.active.ok_or_else(|| cmd::disabled(cmd::NO_QUERY_TAB))?,
        };
        let c = s.state.connection(Which::Tab(tab)).map(|c| c.id).ok_or_else(|| cmd::disabled(cmd::NOT_CONNECTED))?;
        (c, TransferFrom::Tab(tab), p::opt_str(params, "rows")?.unwrap_or("all").to_owned())
    } else {
        let c = cmd::needed_connection(s, params)?;
        let from = match (p::opt_str(params, "schema")?, p::opt_str(params, "table")?) {
            (Some(schema), Some(table)) => TransferFrom::Table(TableRef { schema: schema.into(), name: table.into() }),
            _ => match s.state.active_tab() {
                Some(Tab::Table(t)) => TransferFrom::Tab(t.id),
                _ => return Err(cmd::disabled(cmd::table::NO_TABLE_TAB)),
            },
        };
        (c, from, "all".to_owned())
    };
    overwrite(params, std::slice::from_ref(&path), false)?;
    let text = sample(&format);
    let plan = Plan {
        kind: TransferKind::Export,
        connection,
        from,
        file: Some(path.clone()),
        total: total(&st),
        bytes_total: None,
        items: None,
        bytes_out: st.rows.saturating_mul(24),
        objects: Vec::new(),
        during: None,
        last: st.step.clone().unwrap_or_default(),
        on_stop: st.stop_step.unwrap_or(None),
        writes: vec![(path.clone(), text)],
        result: json!({ "path": path, "rows": st.rows, "bytes": null, "scope": scope }),
        then: None,
        ctx: Ctx::of(s, id, params)?,
    };
    start(s, id, st, plan)
}

fn export_tables(s: &mut Session, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let connection = cmd::needed_connection(s, params)?;
    let schema = p::str(params, "schema")?.to_owned();
    let folder = cmd::needed_path(s, params, "folder")?;
    let format = p::opt_str(params, "format")?.unwrap_or("csv").to_owned();
    let tables: Vec<String> = p::opt_array(params, "tables")?.unwrap_or_default().iter().filter_map(|t| t.as_str().map(str::to_owned)).collect();
    let names: Vec<&str> = tables.iter().map(String::as_str).collect();
    let paths = cmd::export::table_files(&folder, &schema, &names, &format)?;
    overwrite(params, &paths, true)?;
    let n = u64::try_from(tables.len()).unwrap_or(u64::MAX).max(1);
    let files: Vec<Json> = tables.iter().zip(&paths).map(|(t, p)| json!({ "table": t, "path": p, "rows": st.rows / n })).collect();
    let plan = Plan {
        kind: TransferKind::Export,
        connection,
        from: TransferFrom::Schema(schema.clone()),
        file: None,
        total: total(&st),
        bytes_total: None,
        items: Some(st.items.unwrap_or(n)),
        bytes_out: st.rows.saturating_mul(24),
        objects: tables.iter().map(|t| format!("{schema}.{t}")).collect(),
        during: None,
        last: st.step.clone().unwrap_or_default(),
        on_stop: st.stop_step.unwrap_or(None),
        writes: paths.iter().map(|p| (p.clone(), sample(&format))).collect(),
        result: json!({ "folder": folder, "files": files, "rows": st.rows, "bytes": null }),
        then: None,
        ctx: Ctx::of(s, "schema.exportTables", params)?,
    };
    start(s, "schema.exportTables", st, plan)
}

fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

fn import_table(s: &mut Session, id: &'static str, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let connection = cmd::needed_connection(s, params)?;
    let path = cmd::needed_path(s, params, "path")?;
    let schema = p::opt_str(params, "schema")?.map(str::to_owned);
    let table = p::opt_str(params, "table")?.map(str::to_owned);
    let from = match (p::opt_tab_id(params, "tab")?, &schema, &table) {
        (Some(tab), _, _) => TransferFrom::Tab(tab),
        (None, Some(schema), Some(table)) => TransferFrom::Table(TableRef { schema: schema.clone(), name: table.clone() }),
        (None, Some(schema), None) => TransferFrom::Schema(schema.clone()),
        _ => return Err(bad("`tab` or `schema` is required")),
    };
    let rows = st.rows;
    let result = if id == "table.import" {
        let updated = if p::opt_str(params, "sameKey")? == Some("update") { rows / 10 } else { 0 };
        let skipped = if p::opt_str(params, "sameKey")? == Some("skip") { rows / 10 } else { 0 };
        json!({ "schema": schema, "table": table, "rows": rows, "inserted": rows - updated - skipped, "updated": updated, "skipped": skipped })
    } else {
        let columns = p::opt_array(params, "newColumns")?.map_or(5, <[Json]>::len);
        json!({ "schema": schema, "table": table.unwrap_or_else(|| "prices".into()), "rows": rows, "columns": columns, "addedId": p::bool_or(params, "addId", false)? })
    };
    let plan = Plan {
        kind: TransferKind::Import,
        connection,
        from,
        file: Some(path.clone()),
        total: total(&st),
        bytes_total: Some(file_size(&path).unwrap_or(2_400_000)),
        items: None,
        bytes_out: 0,
        objects: Vec::new(),
        during: None,
        last: st.step.clone().unwrap_or_else(|| vec![Step::Committing]),
        on_stop: st.stop_step.unwrap_or(None),
        writes: Vec::new(),
        result,
        then: None,
        ctx: Ctx::of(s, id, params)?,
    };
    start(s, id, st, plan)
}

/// The armed preview: the canned (or armed) draft for the tab's target, with the page's `columns`,
/// `newColumns`, `addId` and read options applied, kept on the tab once the job ends unless a
/// later preview on the tab started meanwhile.
fn preview(s: &mut Session, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let tab = p::tab_id(params, "tab")?;
    let path = cmd::needed_path(s, params, "path")?;
    let new_table = matches!(cmd::import::import_tab(s, tab)?.into, ImportInto::NewTable { .. });
    let wait = Duration::from_millis(st.preview_ms);
    let mut draft = match &st.preview {
        Preview::Draft(d) => (**d).clone(),
        Preview::Named(name) => canned_draft(name.as_deref().unwrap_or(if new_table { "newTable" } else { "table" }), s),
    };
    let fakes = s.fakes.get_or_insert_with(Fakes::default);
    fakes.seq = fakes.seq.saturating_add(1);
    let seq = fakes.seq;
    draft.seq = seq;
    draft.path = path.clone();
    if let Some(bytes) = file_size(&path) {
        draft.bytes = bytes;
    }
    let result = match st.fail.as_ref().filter(|f| ["badFile", "file", "noColumns", "badMapping"].contains(&f.code)) {
        Some(f) => Err(failure(f, &Ctx::of(s, "import.preview", params)?).0),
        None => remap(&mut draft, params)
            .and_then(|()| serde_json::to_value(&draft).map_err(|e| EngineError::Internal { id: "import.preview".into(), msg: e.to_string() })),
    };
    let keep: Box<dyn FnOnce(&mut Session) + Send> = Box::new(move |s: &mut Session| {
        if let Some(Tab::Import(i)) = s.state.tab_mut(tab)
            && i.seq == seq
        {
            i.draft = Some(Arc::new(draft));
        }
    });
    let outcome = quick_after(s, "import.preview", result, Some(keep), wait);
    if let (Outcome::Started(job), Some(Tab::Import(i))) = (&outcome, s.state.tab_mut(tab)) {
        i.previewing = Some(*job);
        i.seq = seq;
    }
    Ok(outcome)
}

/// A `badMapping` refusal of table column `column`.
fn refused(column: &str, why: &str) -> EngineError {
    let message = match why {
        "noSuchColumn" => format!("The table has no column {column}."),
        "twice" => format!("{column} is given twice."),
        "noSuchFileColumn" => format!("The file has no such column for {column}."),
        "ambiguousFileColumn" => format!("Two columns of the file have the name given for {column}."),
        _ => format!("{column} is generated: it takes no value from the file."),
    };
    TransferError::BadMapping { column: column.into(), why: why.into() }.into_error(message)
}

/// The page's choices applied to `draft`: `columns` replaces those table columns' sources in
/// `applied` (the others keep the name match's), and `unused`, `needsValue` and `rows` follow;
/// `newColumns` and `addId` replace the new table's; `delimiter`, `decimal` and `dates` go into
/// `used`; `encoding` is what the draft says the file was read in. A row's value for a file column comes from the draft's own rows where its `applied`
/// took that column, else from the column's example.
fn remap(draft: &mut ImportDraft, params: &Json) -> Result<(), EngineError> {
    if let Some(e) = p::opt_one_of(params, "encoding", crate::cmd::import::ENCODINGS)? {
        draft.encoding = match e {
            "utf-8" => EncodingFound::Utf8,
            "utf-16" => EncodingFound::Utf16,
            "utf-16le" => EncodingFound::Utf16Le,
            "utf-16be" => EncodingFound::Utf16Be,
            "windows-1252" => EncodingFound::Windows1252,
            _ => EncodingFound::Windows1257,
        };
    }
    if let Some(d) = p::opt_str(params, "delimiter")? {
        draft.used.delimiter = d.chars().next();
    }
    match p::opt_str(params, "decimal")? {
        Some("comma") => draft.used.decimal = Decimal::Comma,
        Some("point") => draft.used.decimal = Decimal::Point,
        _ => {}
    }
    match p::opt_str(params, "dates")? {
        Some("ymd") => draft.used.dates = DateOrder::Ymd,
        Some("dmy") => draft.used.dates = DateOrder::Dmy,
        Some("mdy") => draft.used.dates = DateOrder::Mdy,
        _ => {}
    }
    if let Some(table) = draft.new_table.as_mut() {
        if let Some(items) = p::opt_array(params, "newColumns")? {
            table.columns = items
                .iter()
                .map(|c| {
                    Ok(NewColumn {
                        from: p::str(c, "from")?.into(),
                        index: p::opt_usize(c, "index")?,
                        name: p::str(c, "name")?.into(),
                        r#type: p::str(c, "type")?.into(),
                        key: p::bool_or(c, "key", false)?,
                        include: p::bool_or(c, "include", true)?,
                        problem: None,
                    })
                })
                .collect::<Result<_, EngineError>>()?;
        }
        table.add_id = p::bool_or(params, "addId", table.add_id)?;
    }
    let Some(items) = p::opt_array(params, "columns")? else { return Ok(()) };
    let mut applied = draft.by_name.clone();
    let mut named: Vec<&str> = Vec::new();
    for item in items {
        let column = p::str(item, "table")?;
        if named.contains(&column) {
            return Err(refused(column, "twice"));
        }
        named.push(column);
        let info = draft.table_columns.iter().find(|c| c.name == column).ok_or_else(|| refused(column, "noSuchColumn"))?;
        let from = match item.get("from") {
            None | Some(Json::Null) => None,
            Some(Json::String(name)) => {
                let mut hits = draft.file_columns.iter().filter(|f| &f.name == name);
                let hit = hits.next().ok_or_else(|| refused(column, "noSuchFileColumn"))?;
                if hits.next().is_some() {
                    return Err(refused(column, "ambiguousFileColumn"));
                }
                Some(hit.index)
            }
            Some(v) => Some(
                v.as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                    .filter(|i| draft.file_columns.iter().any(|f| f.index == *i))
                    .ok_or_else(|| refused(column, "noSuchFileColumn"))?,
            ),
        };
        if from.is_some() && info.generated {
            return Err(refused(column, "generated"));
        }
        match applied.iter_mut().find(|m| m.table == column) {
            Some(m) => m.from = from,
            None => applied.push(Mapping { table: column.into(), from }),
        }
    }
    let value = |row: &[Option<String>], from: Option<usize>| -> Option<String> {
        let from = from?;
        match draft.applied.iter().position(|m| m.from == Some(from)) {
            Some(at) => row.get(at).cloned().flatten(),
            None => draft.file_columns.iter().find(|f| f.index == from).and_then(|f| f.example.clone()),
        }
    };
    let rows: Vec<Vec<Option<String>>> = draft.rows.iter().map(|row| applied.iter().map(|m| value(row, m.from)).collect()).collect();
    let taken = |name: &str| applied.iter().any(|m| m.table == name && m.from.is_some());
    draft.needs_value =
        draft.table_columns.iter().filter(|c| c.not_null && !c.has_default && !c.generated && !taken(&c.name)).map(|c| c.name.clone()).collect();
    draft.unused = draft.file_columns.iter().map(|f| f.index).filter(|i| !applied.iter().any(|m| m.from == Some(*i))).collect();
    draft.rows = rows;
    draft.applied = applied;
    Ok(())
}

/// The canned preview, and its variants ([`PREVIEWS`]).
fn canned_draft(name: &str, s: &Session) -> ImportDraft {
    let file = ["id", "product", "price", "valid_from", "note"];
    let examples = ["1", "Coffee", "3,50", "01.03.2026", "house blend"];
    let file_columns: Vec<FileColumn> = file
        .iter()
        .zip(examples)
        .enumerate()
        .map(|(index, (name, ex))| FileColumn { index, name: (*name).into(), example: Some(ex.into()) })
        .collect();
    let column = |name: &str, type_label: &str, key: bool, has_default: bool| TableColumn {
        name: name.into(),
        type_label: type_label.into(),
        not_null: key || name == "currency",
        has_default,
        generated: false,
        key,
    };
    let needs_value = name == "needsValue";
    let table_columns = vec![
        column("id", "integer", true, false),
        column("product", "text", false, false),
        column("price", "numeric(10,2)", false, false),
        column("valid_from", "date", false, false),
        column("currency", "char(3)", false, !needs_value),
    ];
    let by_name: Vec<Mapping> = ["id", "product", "price", "valid_from", "currency"]
        .iter()
        .enumerate()
        .map(|(i, t)| Mapping { table: (*t).into(), from: (i < 4).then_some(i) })
        .collect();
    let used = Formats { delimiter: Some(';'), decimal: Decimal::Comma, dates: DateOrder::Dmy, dates_ambiguous: false, bom: false };
    let rows: Vec<Vec<Option<String>>> =
        [["1", "Coffee", "3.50", "2026-03-01"], ["2", "Tea", "2.80", "2026-03-15"], ["3", "Cocoa", "3.10", "2026-04-02"]]
            .iter()
            .map(|r| r.iter().map(|c| Some((*c).to_owned())).chain(std::iter::once(None)).collect())
            .collect();
    let mut draft = ImportDraft {
        bytes: 142,
        format: FileFormat::Csv,
        detected: used.clone(),
        used,
        file_columns,
        table_columns,
        applied: by_name.clone(),
        by_name,
        unused: vec![4],
        needs_value: if needs_value { vec!["currency".into()] } else { Vec::new() },
        scan: Scan { records: Some(3), complete: true, problems: Vec::new() },
        key: Some(vec!["id".into()]),
        same_key: None,
        rows,
        encodings: crate::cmd::import::ENCODINGS.iter().map(|e| (*e).to_owned()).collect(),
        stamp: Some("previewed".into()),
        ..ImportDraft::default()
    };
    match name {
        "newTable" => {
            let types = ["integer", "text", "numeric", "date", "text"];
            let type_choices = match s.state.connection(Which::Active).map(|c| c.config.kind) {
                Some(DbKind::Sqlite) => ["integer", "real", "text", "blob", "numeric"].map(String::from).to_vec(),
                Some(DbKind::MySql | DbKind::MariaDb) => {
                    ["int", "bigint", "decimal(12,2)", "double", "varchar(255)", "text", "date", "datetime"].map(String::from).to_vec()
                }
                _ => ["integer", "bigint", "numeric", "double precision", "text", "date", "timestamp", "boolean"].map(String::from).to_vec(),
            };
            draft.new_table = Some(NewTable {
                name: "prices".into(),
                columns: file
                    .iter()
                    .zip(types)
                    .enumerate()
                    .map(|(i, (f, t))| NewColumn {
                        from: (*f).into(),
                        index: Some(i),
                        name: (*f).into(),
                        r#type: t.into(),
                        key: *f == "id",
                        include: true,
                        problem: None,
                    })
                    .collect(),
                add_id: false,
                id_name: "id".into(),
                type_choices,
            });
            draft.table_columns = Vec::new();
            draft.by_name = Vec::new();
            draft.applied = Vec::new();
            draft.unused = Vec::new();
            draft.rows = draft.rows.into_iter().map(|r| r.into_iter().take(4).chain(std::iter::once(Some("house blend".into()))).collect()).collect();
        }
        "notUtf8" => draft.encoding = EncodingFound::NotUtf8 { line: 3, byte: 17, cut: None },
        "cut" => {
            draft.encoding = EncodingFound::NotUtf8 { line: 3, byte: 17, cut: Some(crate::cmd::import::Cut::Character) };
            draft.scan.problems = vec![CellProblem {
                row: 2,
                line: Some(3),
                byte: Some(12),
                column: String::new(),
                message: "the file ends in the middle of a quoted value that starts here: it was cut".into(),
                cut: Some(crate::cmd::import::Cut::QuotedField),
            }];
        }
        "problems" => {
            draft.scan.problems = vec![CellProblem {
                row: 2,
                line: Some(3),
                byte: None,
                column: "price".into(),
                message: "\"2,8x\" is not a number".into(),
                cut: None,
            }];
        }
        _ => {}
    }
    draft
}

/// The active connection's state of the tool a run needs (`None`: its family's dump tool):
/// `toolRefused` or `toolMissing` when a run cannot go.
fn tool_check(s: &Session, st: &Settings, tool: Option<&str>) -> Result<Option<ToolState>, EngineError> {
    let Some((family, version)) = active_family(s) else { return Ok(None) };
    let state = tool_state(&st.tools, family, &version, tool.unwrap_or(dump_tool(family)));
    if let Some(refusal) = state.refusal.clone() {
        let message = refusal.why.message.clone();
        return Err(DatabaseError::ToolRefused(refusal).into_error(message));
    }
    if state.chosen.is_none() {
        let message = format!("{} {} or newer is needed, and none was found.", state.needs.tool, state.needs.at_least);
        return Err(DatabaseError::ToolMissing(Box::new(state)).into_error(message));
    }
    Ok(Some(state))
}

/// The active connection's tables, qualified, at most 1000.
fn table_names(s: &Session) -> Vec<String> {
    s.state
        .connection(Which::Active)
        .map(|c| c.catalog.schemas.iter().filter(|sc| !sc.system).flat_map(|sc| &sc.tables).take(1000).map(|t| t.table.display()).collect())
        .unwrap_or_default()
}

fn database_export(s: &mut Session, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let connection = cmd::needed_connection(s, params)?;
    let path = cmd::needed_path(s, params, "path")?;
    overwrite(params, std::slice::from_ref(&path), false)?;
    let tool = tool_check(s, &st, None)?;
    let ctx = Ctx::of(s, "database.export", params)?;
    let names = table_names(s);
    let items = st.items.unwrap_or_else(|| u64::try_from(names.len()).unwrap_or(1).max(1));
    let database = (ctx.kind != DbKind::Sqlite).then(|| ctx.database.clone());
    let text = format!("-- a fake dump of {}\nCREATE TABLE t (id integer PRIMARY KEY);\nINSERT INTO t VALUES (1);\n", ctx.database);
    let plan = Plan {
        kind: TransferKind::DatabaseExport,
        connection,
        from: TransferFrom::Database(database),
        file: Some(path.clone()),
        total: None,
        bytes_total: None,
        items: Some(items),
        bytes_out: st.rows.saturating_mul(24),
        objects: names,
        during: None,
        last: st.step.clone().unwrap_or_default(),
        on_stop: st.stop_step.unwrap_or(Some(Step::Cleaning)),
        writes: vec![(path.clone(), text)],
        result: json!({ "path": path, "tables": items, "bytes": null, "tool": tool.and_then(|t| t.chosen) }),
        then: None,
        ctx,
    };
    start(s, "database.export", st, plan)
}

fn database_import(s: &mut Session, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let connection = cmd::needed_connection(s, params)?;
    let path = cmd::needed_path(s, params, "path")?;
    let replace = p::opt_str(params, "into")? == Some("replace");
    let ctx = Ctx::of(s, "database.import", params)?;
    let tool = match ctx.kind {
        DbKind::Postgres if facts_case(&st, &path) == "archive" => tool_check(s, &st, Some(RESTORE))?.and_then(|t| t.chosen),
        _ => None,
    };
    let mysql = matches!(ctx.kind, DbKind::MySql | DbKind::MariaDb);
    let name = p::opt_str(params, "name")?.unwrap_or("app_db_new").to_owned();
    let mut result = json!({ "into": if replace { "replace" } else { "new" }, "tool": tool });
    if let Some(m) = result.as_object_mut() {
        if ctx.kind == DbKind::Sqlite {
            let file = match cmd::transfer_path(s, params, "file")? {
                Some(f) if !replace => Some(f),
                _ => s.state.connection(Which::Active).and_then(|c| c.config.file.clone()),
            };
            m.insert("file".into(), json!(file));
        } else {
            m.insert("database".into(), json!(if replace { ctx.database.clone() } else { name.clone() }));
        }
        let replaced = Replaced {
            objects: ObjectCounts { tables: 12, views: 3, routines: 4, triggers: 2, events: u64::from(mysql) },
            carried_foreign_keys: 2,
            grants_kept: true,
        };
        let mut replaced = if replace { serde_json::to_value(replaced).unwrap_or_default() } else { Json::Null };
        // The real engine's names beside the counts: what the file makes, what of it the database
        // had, and the tables picked (`null` when none are).
        if let Some(r) = replaced.as_object_mut() {
            let schema = match ctx.kind {
                DbKind::Sqlite => "main".to_owned(),
                DbKind::Postgres => "public".to_owned(),
                _ => ctx.database.clone(),
            };
            let named = |names: &[&str]| names.iter().map(|n| format!("{schema}.{n}")).collect::<Vec<_>>();
            r.insert("objects".into(), json!(named(&["customers", "order_totals", "orders", "orders_2026"])));
            r.insert("existed".into(), json!(named(&["customers", "orders", "orders_2026"])));
            if ctx.kind == DbKind::Postgres {
                r.insert("picked".into(), params.get("tables").filter(|t| t.is_array()).cloned().unwrap_or(Json::Null));
            }
        }
        // A whole PostgreSQL replace names the partition's key copy it did not drop on its own.
        if ctx.kind == DbKind::Postgres
            && let Some(r) = replaced.as_object_mut()
        {
            let left =
                LeftOut { kind: "constraint".into(), object: "public.orders_2026.orders_2026_pkey".into(), taken_with: "public.orders".into() };
            r.insert("leftOut".into(), json!([left]));
            let gone = fake_replaces("plain", false, &Json::Null).gone.unwrap_or_default();
            r.insert("goneCount".into(), json!(gone.len()));
            r.insert("gone".into(), json!(gone));
        }
        m.insert("replaced".into(), replaced);
        // A pick into a new database names what it leaves out of a picked table.
        if !replace && ctx.kind == DbKind::Postgres && params.get("tables").is_some_and(Json::is_array) {
            let left_out = json!({ "count": 1, "listed": [{
                "kind": "policy", "schema": "public", "name": "orders by_customer",
                "why": "it needs the table public.customers, which is not picked",
            }] });
            m.insert("pickLeftOut".into(), left_out);
        }
    }
    let statements = ["CREATE TABLE public.orders", "COPY public.orders", "CREATE INDEX orders_placed_idx", "ALTER TABLE public.invoices"];
    let plan = Plan {
        kind: TransferKind::DatabaseImport,
        connection,
        from: TransferFrom::Database(Some(if replace { ctx.database.clone() } else { name })),
        file: Some(path.clone()),
        total: None,
        bytes_total: Some(file_size(&path).unwrap_or(48 * 1024 * 1024)),
        items: None,
        bytes_out: 0,
        objects: statements.map(String::from).to_vec(),
        during: None,
        last: st.step.clone().unwrap_or_else(|| vec![if mysql && replace { Step::Swapping } else { Step::Committing }]),
        on_stop: st.stop_step.unwrap_or((mysql && replace).then_some(Step::Undoing)),
        writes: Vec::new(),
        result,
        then: None,
        ctx,
    };
    start(s, "database.import", st, plan)
}

fn inspect_file(s: &mut Session, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let path = cmd::needed_path(s, params, "path")?;
    let ctx = Ctx::of(s, "database.inspectFile", params)?;
    let restore = active_family(s).filter(|(f, _)| *f == ToolFamily::Postgres).map(|(f, version)| tool_state(&st.tools, f, &version, RESTORE));
    let case = facts_case(&st, &path);
    let mut facts = file_facts(&case, ctx.kind, &ctx.database, restore);
    if ctx.kind == DbKind::Postgres && facts.fits && facts.complete != Some(false) {
        facts.replaces = Some(fake_replaces(&case, facts.data_only, params));
    }
    let result = serde_json::to_value(&facts).map_err(|e| EngineError::Internal { id: "database.inspectFile".into(), msg: e.to_string() });
    Ok(quick(s, "database.inspectFile", result, None))
}

fn find_tools(s: &mut Session, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let id = cmd::needed_connection(s, params)?;
    let Some((family, version)) = active_family(s) else {
        // SQLite needs no tool.
        return Ok(quick(s, "database.findTools", Ok(Json::Null), None));
    };
    let state = tool_state(&st.tools, family, &version, dump_tool(family));
    let result = serde_json::to_value(&state).map_err(|e| EngineError::Internal { id: "database.findTools".into(), msg: e.to_string() });
    let keep: Box<dyn FnOnce(&mut Session) + Send> = Box::new(move |s: &mut Session| {
        s.state.tools.retain(|(c, _)| *c != id);
        // As the real search: a state with a tool that did not answer in time is not kept.
        let unanswered = state.found.iter().any(|f| f.why.as_ref().is_some_and(|w| w.code == "notAnswered"));
        if s.state.connection(Which::Id(id)).is_some() && !unanswered {
            s.state.tools.push((id, state));
        }
    });
    Ok(quick(s, "database.findTools", result, Some(keep)))
}

fn undo(s: &mut Session, params: &Json, st: Settings) -> Result<Outcome, EngineError> {
    let connection = cmd::needed_connection(s, params)?;
    let journal = p::str(params, "journal")?.to_owned();
    let target = s
        .state
        .leftovers
        .iter()
        .find(|l| l.connection == connection && l.journal == journal)
        .map(|l| l.target.clone())
        .ok_or_else(|| bad(format!("no interrupted replace with journal `{journal}` is listed on this connection")))?;
    let then: Box<dyn FnOnce(&mut Session) + Send> = Box::new(move |s: &mut Session| {
        s.state.leftovers.retain(|l| l.journal != journal);
        if let Some(f) = s.fakes.as_mut() {
            f.settings.leftover = None;
        }
    });
    let plan = Plan {
        kind: TransferKind::DatabaseImport,
        connection,
        from: TransferFrom::Database(Some(target.clone())),
        file: None,
        total: None,
        bytes_total: None,
        items: Some(st.items.unwrap_or(6)),
        bytes_out: 0,
        objects: ["renaming tables back", "dropping dbee_old_app_db"].map(String::from).to_vec(),
        during: Some(Step::Undoing),
        last: st.step.clone().unwrap_or_default(),
        on_stop: Some(Step::Undoing),
        writes: Vec::new(),
        result: json!({ "journal": params["journal"], "target": target, "undone": true }),
        then: Some(then),
        ctx: Ctx::of(s, "database.undoInterrupted", params)?,
    };
    start(s, "database.undoInterrupted", st, plan)
}
