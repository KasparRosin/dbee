//! Export of a table, several tables or a query result to CSV, JSON, JSON Lines or SQL INSERTs
//! (arch §3, contract §1): `table.export`, `schema.exportTables`, `query.export`, and
//! `export.cancel`, which also stops a `database.export`.
//!
//! Each runs on a connection of its own, one transfer per connection at a time
//! ([`crate::transfers`]); a read-only connection may export. `dialog: true` (menu-style
//! invocation) checks the target, pushes `UiRequest::Dialog` with what the dialog shows and does
//! nothing else.
//!
//! `table.export` runs on every engine in every format (M4.6–M4.8): `SELECT *` of the table
//! streamed on a side connection (`Purpose::Transfer`, through the session's tunnel) into a
//! `PartFile` beside the file, which takes the file's place only when every row is written. CSV
//! takes `delimiter` and `header`; SQL takes `sqlTable`, the name the INSERTs write into (the
//! table's own name when not given); JSON and JSON Lines take nothing. A table tab with a filter,
//! `schema.exportTables` and `query.export` answer [`super::COMES_LATER`] (M4.9, M4.10).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use dbee_config::DbKind;
use dbee_config::settings::{ExportOptions, Folder, load_export_options, load_folder, save_export_options, save_folder};
use dbee_core::TableRef;
use dbee_core::formats::csv::{CsvOptions, Delimiter};
use dbee_driver::transfer::{Progress, RowsOut};
use dbee_driver::{DbError, PartError, PartFile, Purpose};
use dbee_transfer::export::{Ended, Format, write_rows};
use serde_json::json;

use super::query::NO_RESULT;
use super::table::NO_TABLE_TAB;
use super::{CommandSpec, NO_QUERY_TAB, bad, comes_later, connected, dialog_param, disabled, needed_connection, needed_path, needs_db, p};
use crate::jobs::{Stop, stoppable};
use crate::transfers::{Started, TransferFrom, TransferKind, cancelled, db_failed, file_failed};
use crate::{EngineError, Json, Need, Outcome, Session, Tab, TabId, UiRequest, Which};

pub(crate) const SPECS: &[CommandSpec] = &[
    CommandSpec {
        id: "table.export",
        label: "Export Table…",
        menu: &["File"],
        shortcut: None,
        params: "{schema?, table?, connection?, format?: \"csv\" | \"json\" | \"jsonl\" | \"sql\", path, header?, delimiter?: \",\" | \";\" | \"\\t\", sqlTable?, force?, dialog?}",
        enabled: export_enabled,
        run: table_export,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "schema.exportTables",
        label: "Export Tables…",
        menu: &[],
        shortcut: None,
        params: "{schema, tables: [name], connection?, folder, format?, header?, delimiter?, force?, dialog?}",
        enabled: export_enabled,
        run: export_tables,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "query.export",
        label: "Export Result…",
        menu: &["Query"],
        shortcut: None,
        params: "{tab?, result?, format?, path, header?, delimiter?, sqlTable?, rows?: \"all\" | \"shown\", force?, dialog?}",
        enabled: result_exportable,
        run: query_export,
        journal: false,
        undoable: false,
    },
    CommandSpec {
        id: "export.cancel",
        label: "Cancel Export",
        menu: &[],
        shortcut: None,
        params: "{job?}",
        enabled: connected,
        run: cancel,
        journal: false,
        undoable: false,
    },
];

/// Not lost, and no other transfer on the connection. Read-only connections may export.
fn export_enabled(s: &Session) -> Result<(), String> {
    needs_db(s)?;
    crate::transfers::none_running(s)
}

/// [`export_enabled`] with a query tab active that shows a result (contract §1.4), as the Query
/// menu and the result bar's EXPORT need it.
fn result_exportable(s: &Session) -> Result<(), String> {
    export_enabled(s)?;
    match s.state.active_tab() {
        Some(Tab::Query(q)) if q.shown_result().is_some() => Ok(()),
        Some(Tab::Query(_)) => Err(NO_RESULT.into()),
        _ => Err(NO_QUERY_TAB.into()),
    }
}

/// The params every export takes besides its target: format, header, delimiter, force.
fn file_params(params: &Json) -> Result<(), EngineError> {
    p::opt_one_of(params, "format", ExportOptions::FORMATS)?;
    p::bool_or(params, "header", true)?;
    p::opt_one_of(params, "delimiter", ExportOptions::DELIMITERS)?;
    p::bool_or(params, "force", false)?;
    Ok(())
}

fn open_dialog(s: &mut Session, name: &'static str, data: Json) -> Result<Outcome, EngineError> {
    s.ui_requests.push(UiRequest::Dialog { name, data });
    Ok(Outcome::Done(json!({ "dialog": name })))
}

/// The export options the dialog starts from: the last ones used.
fn options_json(s: &Session) -> Json {
    let o = load_export_options(s.config_dir.as_deref());
    json!({ "format": o.format, "header": o.header, "delimiter": o.delimiter })
}

/// `{schema?, table?}`: both or neither; neither is the active table tab's.
fn table_target(s: &Session, params: &Json) -> Result<(TableRef, Option<TabId>), EngineError> {
    match (p::opt_str(params, "schema")?, p::opt_str(params, "table")?) {
        (Some(schema), Some(name)) => Ok((TableRef { schema: schema.to_owned(), name: name.to_owned() }, None)),
        (None, None) => match s.state.active_tab() {
            Some(Tab::Table(t)) => Ok((t.table.clone(), Some(t.id))),
            _ => Err(disabled(NO_TABLE_TAB)),
        },
        _ => Err(bad("`schema` and `table` go together")),
    }
}

fn table_export(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    let (table, tab) = table_target(s, params)?;
    if dialog_param(params)? {
        let catalog = super::table::catalog(s, Which::Id(id))?;
        super::table::lookup(&catalog, &table)?;
        let tab = tab.and_then(|t| match s.state.tab(t) {
            Some(Tab::Table(t)) => Some(t),
            _ => None,
        });
        let total = tab.and_then(|t| match t.total {
            crate::Total::Exact(n) => Some(n),
            _ => None,
        });
        let data = json!({
            "connection": id,
            "schema": table.schema,
            "table": table.name,
            "filtered": tab.is_some_and(|t| t.applied != dbee_sql::filter::Condition::None),
            "total": total,
            "staged": tab.map_or(0, |t| t.edits.count()),
            "suggested": suggested_name(&table, s.state.connection(Which::Id(id)).map(|c| c.config.kind), &load_export_options(s.config_dir.as_deref()).format),
            "folder": load_folder(s.config_dir.as_deref(), Folder::Export),
            "options": options_json(s),
        });
        return open_dialog(s, "export", data);
    }
    file_params(params)?;
    p::opt_str(params, "sqlTable")?;
    let path = needed_path(s, params, "path")?;
    let format = p::opt_str(params, "format")?.unwrap_or("csv");
    if let Some(why) = crate::transfers::busy_reason(s, id) {
        return Err(disabled(why));
    }
    let catalog = super::table::catalog(s, Which::Id(id))?;
    let columns = super::table::lookup(&catalog, &table)?.columns.clone();
    let total = match tab.and_then(|t| s.state.tab(t)) {
        // A tab's filters and sort (M4.9): until then only a tab that shows every row exports.
        Some(Tab::Table(t)) if t.applied != dbee_sql::filter::Condition::None => return Err(comes_later()),
        Some(Tab::Table(t)) => match t.total {
            crate::Total::Exact(n) => Some(n),
            _ => None,
        },
        _ => None,
    };
    let header = p::bool_or(params, "header", true)?;
    let delimiter = p::opt_str(params, "delimiter")?.unwrap_or(",");
    let options = CsvOptions { delimiter: Delimiter::from_text(delimiter).unwrap_or_default(), header };
    let written = match format {
        "json" => Format::Json,
        "jsonl" => Format::JsonLines,
        "sql" => {
            let name = p::opt_str(params, "sqlTable")?.unwrap_or(&table.name);
            if name.trim().is_empty() || name.contains('\0') {
                return Err(bad("`sqlTable` names the table the INSERTs write into"));
            }
            Format::Sql { dialect: s.state.dialect(Which::Id(id)), table: name.to_owned(), columns }
        }
        _ => Format::Csv(options),
    };
    // An armed session's fakes stand in for the export, after the real refusals: the UI lane's
    // tests drive a timed fake export (`test.fakeTransfer`).
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(comes_later());
    }
    let part = part_file(s, &path, p::bool_or(params, "force", false)?)?;
    let stop = Arc::new(Stop::default());
    let progress = Arc::new(Progress::new(total, None, None));
    let open = crate::transfers::side::open_side_connection(s, id, Purpose::Transfer, Arc::clone(&stop))?;
    let work = export_table(open, table.clone(), part, written, Arc::clone(&stop), Arc::clone(&progress));
    let from = match tab {
        Some(t) => TransferFrom::Tab(t),
        None => TransferFrom::Table(table),
    };
    let kept = ExportOptions { format: format.to_owned(), header, delimiter: delimiter.to_owned() };
    let folder = path.parent().map(Path::to_path_buf);
    let then = move |s: &mut Session| {
        let dir = s.config_dir.clone();
        if let Err(e) = save_export_options(dir.as_deref(), &kept) {
            log::warn!("the export options were not kept: {e}");
        }
        if let Some(folder) = folder
            && let Err(e) = save_folder(dir.as_deref(), Folder::Export, &folder)
        {
            log::warn!("the export folder was not kept: {e}");
        }
    };
    let started = Started { kind: TransferKind::Export, connection: id, from, file: Some(path), stop, progress };
    Ok(Outcome::Started(crate::transfers::start(s, "table.export", started, work, then)))
}

/// The file name the export dialog suggests (flows §2.4): `<schema>.<table>-YYYY-MM-DD-HHMM.<ext>`,
/// SQLite's `main.` left out, each name encoded as [`table_file`] does, so it is one file name.
fn suggested_name(table: &TableRef, kind: Option<DbKind>, ext: &str) -> String {
    let name = file_name_part(&table.name);
    let at = stamp();
    match kind {
        Some(DbKind::Sqlite) if table.schema == "main" => format!("{name}-{at}.{ext}"),
        _ => format!("{}.{name}-{at}.{ext}", file_name_part(&table.schema)),
    }
}

/// `2026-12-05-1430`: now, in UTC (dbee reads no time zone yet).
pub(crate) fn stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let minutes = secs % 86_400 / 60;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}-{:02}{:02}", minutes / 60, minutes % 60)
}

/// The part file an export writes `path` through. A file there is replaced only with `force`
/// (else `needsConfirm` `overwriteFile`); a folder there, or one that cannot be written, is a
/// `file` error; outside an isolated run's folders, `config`.
fn part_file(s: &Session, path: &Path, force: bool) -> Result<PartFile, EngineError> {
    PartFile::create(path, force, s.allowed_dirs.as_deref()).map_err(|e| match e {
        PartError::Exists(at) => overwrite_question(&at),
        PartError::NotAllowed(message) => EngineError::Db { code: "config", message, data: json!({ "path": path }) },
        PartError::NotAFile(at) => file_failed(&at, "it is a folder or another thing that is not a file"),
        PartError::Io { path, os } => file_failed(&path, os),
    })
}

/// `needsConfirm` `overwriteFile`: a file is at `path`.
fn overwrite_question(path: &Path) -> EngineError {
    EngineError::Needs { need: Need::Confirm { what: "overwriteFile".into() }, message: format!("{} is there already. Replace it?", path.display()) }
}

/// The export's job: opens the side connection, streams `SELECT *` of `table` into `part` in
/// `format` on a blocking thread, and moves the file into place when every row is written.
///
/// A stop sends the statement its cancel (`stoppable`, again until it ends), and the writer stops
/// reading and drops its end of the stream, so a driver waiting to send ends too. The side
/// connection is dropped at the end, which ends whatever it still had on the server (the
/// transaction its `autocommit = 0` opened with the `SELECT`). Anything but a whole stream leaves
/// no file: the part file is deleted as it is dropped.
async fn export_table(
    open: impl Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    table: TableRef,
    part: PartFile,
    format: Format,
    stop: Arc<Stop>,
    progress: Arc<Progress>,
) -> Result<Json, EngineError> {
    let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
    let sql = match conn.dialect().table(&table) {
        Ok(name) => format!("SELECT * FROM {name}"),
        Err(e) => return Err(bad(e.to_string())),
    };
    let dest = part.destination().to_owned();
    let (out, mut rx) = RowsOut::channel();
    let writer_stop = Arc::clone(&stop);
    let writer = tokio::task::spawn_blocking(move || {
        let mut part = part;
        let ended = write_rows(&mut rx, &mut part, format, &progress, &|| writer_stop.is_set());
        // The stream ends when its reader goes: on a stop, or a file that failed.
        drop(rx);
        (part, ended)
    });
    let streamed = stoppable(conn.canceller(), conn.stream(&sql, out), &stop).await;
    let written = writer.await;
    drop(conn);
    let (part, ended) = written.map_err(|e| EngineError::Internal { id: "table.export".into(), msg: e.to_string() })?;
    if stop.is_set() {
        return Err(cancelled());
    }
    let written = match (ended, streamed) {
        // A value the format cannot write (SQL's literals): not the file's fault.
        (Err(e), _) if e.kind() == std::io::ErrorKind::InvalidData => return Err(db_failed(&DbError::Other(e.to_string()))),
        (Err(e), _) => return Err(file_failed(&dest, e.to_string())),
        (Ok(_), Err(e)) => return Err(db_failed(&e)),
        (Ok(Ended::Stopped), Ok(_)) => return Err(cancelled()),
        (Ok(Ended::StreamEnded(w)), Ok(end)) if end.rows == w.rows => w,
        (Ok(Ended::StreamEnded(w)), Ok(end)) => {
            return Err(db_failed(&DbError::Other(format!("the server sent {} rows, but {} were written", end.rows, w.rows))));
        }
    };
    let path = tokio::task::spawn_blocking(move || part.finish())
        .await
        .map_err(|e| EngineError::Internal { id: "table.export".into(), msg: e.to_string() })?
        .map_err(|e| match e {
            PartError::Exists(at) => overwrite_question(&at),
            PartError::Io { path, os } => file_failed(&path, os),
            other => file_failed(&dest, other.to_string()),
        })?;
    Ok(json!({ "path": path, "rows": written.rows, "bytes": written.bytes, "scope": "all" }))
}

fn export_tables(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let id = needed_connection(s, params)?;
    let schema = p::str(params, "schema")?.to_owned();
    if dialog_param(params)? {
        let catalog = super::table::catalog(s, Which::Id(id))?;
        let Some(info) = catalog.schemas.iter().find(|sc| sc.name == schema) else {
            return Err(bad(format!("there is no schema `{schema}` (refresh the schema if it is new)")));
        };
        let tables: Vec<Json> =
            info.tables.iter().map(|t| json!({ "name": t.table.name, "kind": t.kind, "estimatedRows": t.estimated_rows })).collect();
        let data = json!({
            "connection": id,
            "schema": schema,
            "tables": tables,
            "suggestedFolder": load_folder(s.config_dir.as_deref(), Folder::Export),
            "options": options_json(s),
        });
        return open_dialog(s, "exportTables", data);
    }
    let tables = p::opt_array(params, "tables")?.ok_or_else(|| bad("`tables` is required (an array of table names)"))?;
    if tables.iter().any(|t| !t.is_string()) {
        return Err(bad("`tables` must hold table names"));
    }
    file_params(params)?;
    let folder = needed_path(s, params, "folder")?;
    let ext = p::opt_str(params, "format")?.unwrap_or("csv");
    for table in tables.iter().filter_map(Json::as_str) {
        table_file(&folder, &schema, table, ext)?;
    }
    Err(comes_later())
}

/// The file `schema.exportTables` writes for `table` of `schema` into `folder`:
/// `<schema>.<table>.<ext>`, always one file name directly in `folder`.
///
/// A name the database allows can hold what a file name cannot: a separator (`/` is legal in a
/// quoted identifier), `..`, NUL, or a character Windows refuses in file names. So each name is
/// encoded rather than refused: every byte of `/`, `\`, `%` and a control character, and on Windows
/// also of `: * ? " < > |`, is written `%XX`. Different names give different files, and a table
/// with such a name can still be exported. Dots, spaces, quotes (where allowed) and non-ASCII
/// letters stay as they are. An empty name, which no engine's catalog lists, is refused.
pub(crate) fn table_file(folder: &Path, schema: &str, table: &str, ext: &str) -> Result<PathBuf, EngineError> {
    if schema.is_empty() || table.is_empty() {
        return Err(bad("a schema or table name is empty; it cannot name a file"));
    }
    let name = format!("{}.{}.{}", file_name_part(schema), file_name_part(table), file_name_part(ext));
    let path = folder.join(&name);
    // What the encoding promises, checked: one plain name, in `folder`.
    let one_name = matches!(Path::new(&name).components().collect::<Vec<_>>().as_slice(), [Component::Normal(n)] if *n == name.as_str());
    if !one_name || path.parent() != Some(folder) {
        return Err(bad(format!("`{schema}`.`{table}` cannot name a file in the folder")));
    }
    Ok(path)
}

/// `name` with each byte of a character a file name may not hold, and of `%`, as `%XX`.
fn file_name_part(name: &str) -> String {
    let refused =
        |c: char| c.is_control() || matches!(c, '/' | '\\' | '%') || (cfg!(windows) && matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'));
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if refused(c) {
            let mut bytes = [0u8; 4];
            for b in c.encode_utf8(&mut bytes).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn query_export(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    let q = match p::opt_tab_id(params, "tab")? {
        Some(id) => match s.state.tab(id) {
            Some(Tab::Query(q)) => q,
            Some(_) => return Err(bad(format!("tab {} is not a query tab", id.0))),
            None => return Err(bad(format!("no tab {} is open", id.0))),
        },
        None => match s.state.active_tab() {
            Some(Tab::Query(q)) => q,
            _ => return Err(disabled(NO_QUERY_TAB)),
        },
    };
    if q.running.is_some() {
        return Err(EngineError::Busy("the tab's run is going".into()));
    }
    let index = p::opt_usize(params, "result")?.unwrap_or(q.shown);
    let outcome = q.results.get(index).ok_or_else(|| disabled(NO_RESULT))?;
    if dialog_param(params)? {
        let c = s.state.connection(Which::Tab(q.id));
        let data = json!({
            "tab": q.id,
            "result": index,
            "statement": q.text.get(outcome.range.clone()),
            "shown": outcome.result.rows.len(),
            "complete": outcome.result.complete,
            "rerun": false,
            "why": crate::transfers::Words::new("comesLater", super::COMES_LATER),
            "differs": [],
            "transactionOpen": c.and_then(|c| c.transaction()).is_some(),
            "database": c.map(|c| c.starts_in(q).summary()),
            "suggested": Json::Null,
            "options": options_json(s),
        });
        return open_dialog(s, "queryExport", data);
    }
    file_params(params)?;
    p::opt_str(params, "sqlTable")?;
    p::opt_one_of(params, "rows", &["all", "shown"])?;
    needed_path(s, params, "path")?;
    Err(comes_later())
}

fn cancel(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    crate::transfers::cancel(s, params, true)
}
