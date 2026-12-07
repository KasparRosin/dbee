//! Export of a table, several tables or a query result to CSV, JSON, JSON Lines or SQL INSERTs:
//! `table.export`, `schema.exportTables`, `query.export`, and
//! `export.cancel`, which also stops a `database.export`.
//!
//! Each runs on a connection of its own, one transfer per connection at a time
//! ([`crate::transfers`]); a read-only connection may export. `dialog: true` (menu-style
//! invocation) checks the target, pushes `UiRequest::Dialog` with what the dialog shows and does
//! nothing else.
//!
//! `table.export` runs on every engine in every format: the rows a table tab pages
//! through, with its filters and sort and in its order (the statement its pages are built from,
//! [`rows_sql`]), or every row of a table from the tree, streamed on a side connection
//! (`Purpose::Transfer`, through the session's tunnel) into a `PartFile` beside the file, which
//! takes the file's place only when every row is written. CSV takes `delimiter` and `header`; SQL
//! takes `sqlTable`, the name the INSERTs write into (the table's own name when not given); JSON
//! and JSON Lines take nothing. `schema.exportTables` writes several tables into one folder, one
//! file each ([`table_files`]), all or nothing. `query.export` writes a complete result
//! from the rows held, and runs a cut one again in full on a connection of its own, in a read-only
//! transaction with the tab's session copied, when the statement only reads ([`RerunPlan`]);
//! otherwise only the rows shown.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use dbee_config::DbKind;
use dbee_config::settings::{ExportOptions, Folder, load_export_options, load_folder, save_export_options, save_folder};
use dbee_core::formats::csv::{CsvOptions, Delimiter};
use dbee_core::{ColumnInfo, TableRef};
use dbee_driver::transfer::{BATCH_ROWS, Progress, RowsMsg, RowsOut, StreamEnd};
use dbee_driver::{DbError, PartFile, Purpose};
use dbee_sql::filter::Condition;
use dbee_sql::select::rows_sql;
use dbee_transfer::export::{Ended, Format, Written, write_rows};
use serde_json::json;

use super::query::NO_RESULT;
use super::table::NO_TABLE_TAB;
use super::{CommandSpec, NO_QUERY_TAB, bad, connected, dialog_param, disabled, needed_connection, needed_path, needs_db, open_dialog, p};
use crate::jobs::{Stop, stoppable};
use crate::transfers::{
    Started, TransferError, TransferFrom, TransferKind, Warning, WarningCode, Words, blocking, cancelled, db_failed, file_failed,
    overwrite_files_question, part_failed,
};
use crate::{EngineError, Json, Outcome, Session, Tab, TabId, Which};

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
        params: "{tab?, result?, run?, format?, path, header?, delimiter?, sqlTable?, rows?: \"all\" | \"shown\", force?, dialog?}",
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

/// [`export_enabled`] with a query tab active that shows a result, as the Query
/// menu and the result bar's EXPORT need it.
/// Why a query tab's result cannot be exported while its run goes.
const QUERY_RUNNING: &str = "Wait for the query to finish.";

fn result_exportable(s: &Session) -> Result<(), String> {
    export_enabled(s)?;
    match s.state.active_tab() {
        Some(Tab::Query(q)) if q.running.is_some() => Err(QUERY_RUNNING.into()),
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
    // The rows of a tab are its own connection's.
    if let Some(Tab::Table(t)) = tab.and_then(|t| s.state.tab(t))
        && t.connection != id
    {
        return Err(bad("`connection` names another connection than the table tab's; give `schema` and `table` to export from it"));
    }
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
        let mut data = json!({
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
        // The rows are this tab's, with its filters and sort; absent: the whole table's.
        if let Some(t) = tab {
            data["tab"] = json!(t.id);
        }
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
    let info = super::table::lookup(&catalog, &table)?;
    let columns = info.columns.clone();
    let dialect = s.state.dialect(Which::Id(id));
    // A tab's rows as its pages show them: its applied filters and sort, through the statement its
    // pages are built from. The tab's count is the export's total: it counts those same rows.
    let (sql, total) = match tab.and_then(|t| s.state.tab(t)) {
        Some(Tab::Table(t)) => (
            rows_sql(dialect, info, &t.applied, t.sort.as_ref()),
            match t.total {
                crate::Total::Exact(n) => Some(n),
                _ => None,
            },
        ),
        _ => (rows_sql(dialect, info, &Condition::None, None), None),
    };
    let sql = sql.map_err(|e| bad(e.to_string()))?;
    let header = p::bool_or(params, "header", true)?;
    let delimiter = p::opt_str(params, "delimiter")?.unwrap_or(",");
    let options = CsvOptions { delimiter: Delimiter::from_text(delimiter).unwrap_or_default(), header };
    let written = written_format(format, options, dialect, p::opt_str(params, "sqlTable")?.unwrap_or(&table.name), columns)?;
    // An armed session's fakes stand in for the export, after the real refusals: the window's
    // tests drive a timed fake export (`test.fakeTransfer`).
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(super::comes_later());
    }
    let part = part_file(s, &path, p::bool_or(params, "force", false)?)?;
    let stop = Arc::new(Stop::default());
    let progress = Arc::new(Progress::new(total, None, None));
    let open = crate::transfers::side::open_side_connection(s, id, Purpose::Transfer, Arc::clone(&stop))?;
    let work = export_table(open, sql, part, written, Arc::clone(&stop), Arc::clone(&progress));
    let from = match tab {
        Some(t) => TransferFrom::Tab(t),
        None => TransferFrom::Table(table),
    };
    let then = keep_choices(format, header, delimiter, path.parent().map(Path::to_path_buf));
    let started = Started { kind: TransferKind::Export, connection: id, from, file: Some(path), stop, progress };
    Ok(Outcome::Started(crate::transfers::start(s, "table.export", started, |_| work, then)))
}

/// After an export that ended well: its options and folder are kept for the next dialog.
fn keep_choices(format: &str, header: bool, delimiter: &str, folder: Option<PathBuf>) -> impl FnOnce(&mut Session) + Send + 'static {
    let kept = ExportOptions { format: format.to_owned(), header, delimiter: delimiter.to_owned() };
    move |s: &mut Session| {
        let dir = s.config_dir.clone();
        if let Err(e) = save_export_options(dir.as_deref(), &kept) {
            log::warn!("the export options were not kept: {e}");
        }
        if let Some(folder) = folder
            && let Err(e) = save_folder(dir.as_deref(), Folder::Export, &folder)
        {
            log::warn!("the export folder was not kept: {e}");
        }
    }
}

/// The format `format` names, with CSV's options from `params`; SQL writes into `sql_table` with
/// `columns` (the catalog's, matched by name).
fn written_format(
    format: &str,
    csv: CsvOptions,
    dialect: dbee_sql::Dialect,
    sql_table: &str,
    columns: Vec<ColumnInfo>,
) -> Result<Format, EngineError> {
    Ok(match format {
        "json" => Format::Json,
        "jsonl" => Format::JsonLines,
        "sql" => {
            if sql_table.trim().is_empty() || sql_table.contains('\0') {
                return Err(bad("`sqlTable` names the table the INSERTs write into"));
            }
            Format::Sql { dialect, table: sql_table.to_owned(), columns, literals: false, head: String::new() }
        }
        _ => Format::Csv(csv),
    })
}

/// The file name the export dialog suggests: `<schema>.<table>-YYYY-MM-DD-HHMM.<ext>`,
/// SQLite's `main.` left out, each name encoded as [`table_file`] does, so it is one file name.
fn suggested_name(table: &TableRef, kind: Option<DbKind>, ext: &str) -> String {
    let name = file_name_part(&table.name);
    let stem = match kind {
        Some(DbKind::Sqlite) if table.schema == "main" => name,
        _ => format!("{}.{name}", not_a_device(file_name_part(&table.schema))),
    };
    let end = format!("-{}.{}", stamp(), file_name_part(ext));
    // Cut to the longest name a file system takes, as the several tables' names are.
    let mut keep = NAME_BYTES.saturating_sub(end.len()).min(stem.len());
    while !stem.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{end}", &stem[..keep])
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
    PartFile::create(path, force, s.allowed_dirs.as_deref()).map_err(|e| part_failed(path, e))
}

/// The export's job: opens the side connection, streams `sql` into `part` in `format` and moves
/// the file into place when every row is written.
///
/// The side connection is dropped at the end, which ends whatever it still had on the server (the
/// transaction its `autocommit = 0` opened with the `SELECT`). Anything but a whole stream leaves
/// no file: the part file is deleted as it is dropped.
async fn export_table(
    open: impl Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    sql: String,
    part: PartFile,
    format: Format,
    stop: Arc<Stop>,
    progress: Arc<Progress>,
) -> Result<Json, EngineError> {
    let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
    let (part, written) = stream_into(&conn, &sql, part, format, &stop, progress, ReadIn::Plainly).await?;
    drop(conn);
    let path = finish(part).await?;
    Ok(json!({ "path": path, "rows": written.rows, "bytes": written.bytes, "scope": "all", "warnings": renamed(&written) }))
}

/// `sql`'s rows streamed on `conn` into `part` in `format`, on a blocking thread: the part file,
/// closed, whole and not yet in place, and what was written.
///
/// A stop sends the statement its cancel (`stoppable`, again until it ends), and the writer stops
/// reading and drops its end of the stream, so a driver waiting to send ends too. The rows written
/// must be the rows the stream says it sent.
async fn stream_into(
    conn: &Arc<dyn dbee_driver::Connection>,
    sql: &str,
    part: PartFile,
    format: Format,
    stop: &Arc<Stop>,
    progress: Arc<Progress>,
    read_in: ReadIn,
) -> Result<(PartFile, Written), EngineError> {
    // SQLite's values each keep a type of their own, whatever their column declares: in SQL each
    // is written as the literal of its own type, which the driver gives.
    let format = match format {
        Format::Sql { dialect, table, columns, .. } => {
            let head = match read_in {
                ReadIn::Plainly => {
                    print_plainly(conn, dialect, stop).await?;
                    if dialect == dbee_sql::Dialect::MySql { dbee_sql::export::MYSQL_FILE_HEAD.to_owned() } else { String::new() }
                }
                ReadIn::AsTheTab { head } => head,
            };
            Format::Sql { dialect, table, columns, literals: dialect == dbee_sql::Dialect::Sqlite, head }
        }
        other => other,
    };
    let literals = matches!(format, Format::Sql { literals: true, .. });
    write_from(part, format, stop, progress, |out| {
        let rows = if literals { conn.stream_literals(sql, out) } else { conn.stream(sql, out) };
        stoppable(conn.canceller(), rows, stop)
    })
    .await
}

/// How the session that reads an export's rows prints them for a SQL file.
enum ReadIn {
    /// dbee's own read of a table: printed plainly ([`print_plainly`]), and the file says so.
    Plainly,
    /// A re-run of the tab's statement: in exactly the session the tab had, nothing set that could
    /// change what the statement selects or computes; the file starts with `head`
    /// ([`rerun_head`]).
    AsTheTab { head: String },
}

/// What a re-run's SQL file starts with so that a loader reads its values as the tab's session
/// printed them, read from the re-run's session after the tab's settings were copied: MySQL's
/// time zone (none, and a [`WarningCode::ZoneNotNamed`] warning, when it is the server's
/// `SYSTEM` zone, which a loader elsewhere cannot know); Postgres's `DateStyle` and
/// `IntervalStyle`. Its float digits stay the tab's: the file holds what the tab printed.
async fn rerun_head(
    conn: &Arc<dyn dbee_driver::Connection>,
    dialect: dbee_sql::Dialect,
    stop: &Arc<Stop>,
) -> Result<(String, Option<Warning>), EngineError> {
    let read = |sql: &'static str| async move {
        let r = stoppable(conn.canceller(), conn.run_untyped(sql, SETTINGS_LIMITS), stop).await.map_err(|e| db_failed(&e))?;
        Ok::<Vec<Option<String>>, EngineError>(r.rows.into_iter().next().unwrap_or_default())
    };
    let words = |e: dbee_sql::SqlError| EngineError::Internal { id: "query.export".into(), msg: e.to_string() };
    match dialect {
        dbee_sql::Dialect::MySql => {
            let zone = read("SELECT @@session.time_zone").await?.into_iter().next().flatten().unwrap_or_default();
            if zone.is_empty() || zone.eq_ignore_ascii_case("SYSTEM") {
                let message = "The values are in the server's own time zone (SYSTEM), which the file cannot name: load it on a session in that zone, or TIMESTAMP values may load as other instants.".to_owned();
                return Ok((String::new(), Some(Warning { code: WarningCode::ZoneNotNamed, object: None, message })));
            }
            Ok((dbee_sql::export::mysql_zone_head(&zone).map_err(words)?, None))
        }
        dbee_sql::Dialect::Postgres => {
            let row = read("SELECT current_setting('DateStyle'), current_setting('IntervalStyle')").await?;
            let mut it = row.into_iter().map(Option::unwrap_or_default);
            let (date_style, interval_style) = (it.next().unwrap_or_default(), it.next().unwrap_or_default());
            Ok((dbee_sql::export::postgres_style_head(&date_style, &interval_style).map_err(words)?, None))
        }
        dbee_sql::Dialect::Sqlite => Ok((String::new(), None)),
    }
}

/// Sets how `conn`'s session prints values for a SQL file read by dbee itself (never a re-run):
/// Postgres in ISO style (`DateStyle`, which every loader's `DateStyle` reads back, and
/// `IntervalStyle`) with every float digit kept (`extra_float_digits`); MySQL and MariaDB in UTC,
/// which the file's first line gives its loader ([`dbee_sql::export::MYSQL_FILE_HEAD`]), so a
/// `TIMESTAMP` loads back as the same instant on a server in any zone.
async fn print_plainly(conn: &Arc<dyn dbee_driver::Connection>, dialect: dbee_sql::Dialect, stop: &Arc<Stop>) -> Result<(), EngineError> {
    let steps: &[(&str, &str)] = match dialect {
        dbee_sql::Dialect::Postgres => &[("DateStyle", "ISO"), ("IntervalStyle", "postgres"), ("extra_float_digits", "1")],
        _ => &[],
    };
    for (name, value) in steps {
        stoppable(conn.canceller(), conn.set_setting(name, value), stop).await.map_err(|e| db_failed(&e))?;
    }
    if dialect == dbee_sql::Dialect::MySql {
        stoppable(conn.canceller(), conn.run_untyped("SET SESSION time_zone = '+00:00'", SETTINGS_LIMITS), stop).await.map_err(|e| db_failed(&e))?;
    }
    Ok(())
}

/// What `feed` sends into its [`RowsOut`] written to `part` in `format` on a blocking thread: the
/// part file, closed, whole and not yet in place, and what was written. The rows written must be
/// the rows `feed` says it sent. A stop ends the writer before its next message; it drops its end,
/// so a feed waiting to send ends too.
async fn write_from<F: Future<Output = Result<StreamEnd, DbError>>>(
    part: PartFile,
    format: Format,
    stop: &Arc<Stop>,
    progress: Arc<Progress>,
    feed: impl FnOnce(RowsOut) -> F,
) -> Result<(PartFile, Written), EngineError> {
    let dest = part.destination().to_owned();
    let (out, mut rx) = RowsOut::channel();
    let writer_stop = Arc::clone(stop);
    let writer = blocking(move || {
        let mut part = part;
        let ended = write_rows(&mut rx, &mut part, format, &progress, &|| writer_stop.is_set());
        // The stream ends when its reader goes: on a stop, or a file that failed.
        drop(rx);
        (part, ended)
    });
    let streamed = feed(out).await;
    let (mut part, ended) = writer.await?;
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
    let part = blocking(move || part.close().map(|()| part)).await?.map_err(|e| part_failed(&dest, e))?;
    Ok((part, written))
}

/// A `columnRenamed` warning for each column written under a new name.
fn renamed(written: &Written) -> Vec<Warning> {
    written
        .renamed
        .iter()
        .map(|(old, new)| Warning {
            code: WarningCode::ColumnRenamed,
            message: format!("The result has the column {old} more than once: one of them is written as {new}."),
            object: Some(new.clone()),
        })
        .collect()
}

/// `part` moved into place, on a blocking thread.
async fn finish(part: PartFile) -> Result<PathBuf, EngineError> {
    let dest = part.destination().to_owned();
    blocking(move || part.finish()).await?.map_err(|e| part_failed(&dest, e))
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
            "folder": load_folder(s.config_dir.as_deref(), Folder::Export),
            // The new folder the dialog proposes inside `folder`.
            "suggested": format!("{}-{}", not_a_device(file_name_part(&schema)), stamp()),
            "options": options_json(s),
        });
        return open_dialog(s, "exportTables", data);
    }
    let tables = p::opt_array(params, "tables")?.ok_or_else(|| bad("`tables` is required (an array of table names)"))?;
    let names: Vec<&str> = tables.iter().filter_map(Json::as_str).collect();
    if names.len() != tables.len() || names.is_empty() {
        return Err(bad("`tables` must hold at least one table name"));
    }
    file_params(params)?;
    let folder = needed_path(s, params, "folder")?;
    let format = p::opt_str(params, "format")?.unwrap_or("csv");
    let force = p::bool_or(params, "force", false)?;
    if let Some(why) = crate::transfers::busy_reason(s, id) {
        return Err(disabled(why));
    }
    let catalog = super::table::catalog(s, Which::Id(id))?;
    let dialect = s.state.dialect(Which::Id(id));
    let header = p::bool_or(params, "header", true)?;
    let delimiter = p::opt_str(params, "delimiter")?.unwrap_or(",");
    let csv = CsvOptions { delimiter: Delimiter::from_text(delimiter).unwrap_or_default(), header };
    let paths = table_files(&folder, &schema, &names, format)?;
    let mut work = Vec::with_capacity(names.len());
    for (name, path) in names.iter().zip(paths) {
        let table = TableRef { schema: schema.clone(), name: (*name).to_owned() };
        let info = super::table::lookup(&catalog, &table)?;
        let sql = rows_sql(dialect, info, &Condition::None, None).map_err(|e| bad(e.to_string()))?;
        // SQL: each file writes into its own table's name.
        let written = written_format(format, csv, dialect, name, info.columns.clone())?;
        work.push(OneTable { table, path, sql, format: written });
    }
    // Files there are replaced only when told: one question for all of them.
    let there: Vec<PathBuf> = work.iter().filter(|w| std::fs::symlink_metadata(&w.path).is_ok()).map(|w| w.path.clone()).collect();
    if !there.is_empty() && !force {
        return Err(overwrite_files_question(there.len(), &folder));
    }
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(super::comes_later());
    }
    // The folder, made when it is not there (the dialog suggests a new one); removed again when
    // the export does not end well.
    let made = match std::fs::symlink_metadata(&folder) {
        Ok(m) if m.is_dir() => MadeFolder(None),
        Ok(_) => return Err(file_failed(&folder, "it is not a folder")),
        Err(_) => {
            std::fs::create_dir(&folder).map_err(|e| file_failed(&folder, e.to_string()))?;
            MadeFolder(Some(folder.clone()))
        }
    };
    // The first file now, so a folder that cannot be written is refused before the job.
    let first = match work.first() {
        Some(w) => part_file(s, &w.path, force)?,
        None => return Err(bad("`tables` must hold at least one table name")),
    };
    let stop = Arc::new(Stop::default());
    let progress = Arc::new(Progress::new(None, None, Some(u64::try_from(work.len()).unwrap_or(u64::MAX))));
    let open = crate::transfers::side::open_side_connection(s, id, Purpose::Transfer, Arc::clone(&stop))?;
    let job = SeveralTables { folder: folder.clone(), made, force, there, allowed: s.allowed_dirs.clone(), tables: work };
    let run = export_several(open, job, first, Arc::clone(&stop), Arc::clone(&progress));
    let then = keep_choices(format, header, delimiter, folder.parent().map(Path::to_path_buf));
    let started = Started { kind: TransferKind::Export, connection: id, from: TransferFrom::Schema(schema), file: None, stop, progress };
    Ok(Outcome::Started(crate::transfers::start(s, "schema.exportTables", started, |_| run, then)))
}

/// One table of a `schema.exportTables`: the file it goes to, its statement and format.
struct OneTable {
    table: TableRef,
    path: PathBuf,
    sql: String,
    format: Format,
}

/// A `schema.exportTables` job's plan.
struct SeveralTables {
    folder: PathBuf,
    /// The folder, when the export made it: removed unless the export finishes.
    made: MadeFolder,
    force: bool,
    /// The files that were there when it started (replaced only with `force`).
    there: Vec<PathBuf>,
    allowed: Option<Vec<PathBuf>>,
    tables: Vec<OneTable>,
}

/// Several tables into one folder on one side connection, one after another, all or nothing:
/// each file is written and closed as a part file, and only when every table is written do they
/// all move into place. A failure or a cancel leaves no file of the export's, and the folder it
/// made goes ([`MadeFolder`]). `first` is the first table's part file, made before the job.
async fn export_several(
    open: impl Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    job: SeveralTables,
    first: PartFile,
    stop: Arc<Stop>,
    progress: Arc<Progress>,
) -> Result<Json, EngineError> {
    let SeveralTables { folder, made, force, there, allowed, tables } = job;
    let parts = write_several(open, &tables, first, force, allowed.as_deref(), &stop, &progress).await?;
    // A stop that came while the last table was written places nothing.
    if stop.is_set() {
        drop(parts);
        return Err(cancelled());
    }
    // Every file this export replaces is kept aside first, so that a failure while the files move
    // into place puts each back as it was.
    let mut asides = Asides::default();
    if force {
        for t in &tables {
            if there.contains(&t.path)
                && let Err(e) = asides.keep(&t.path)
            {
                let left = asides.restore();
                return Err(with_kept_aside(file_failed(&t.path, e.to_string()), left));
            }
        }
    }
    // Into place, each in turn. A file that is there now and was not at the start is another
    // table's of this export on a folder that ignores case or Unicode normalisation (or a file
    // someone made meanwhile): never replaced.
    let mut placed: Vec<PathBuf> = Vec::with_capacity(parts.len());
    let mut files = Vec::with_capacity(parts.len());
    let mut warnings: Vec<Warning> = Vec::new();
    let (mut rows, mut bytes) = (0u64, 0u64);
    let mut failed = None;
    for ((part, w), t) in parts.into_iter().zip(&tables) {
        let dest = part.destination().to_owned();
        if !there.contains(&t.path) && std::fs::symlink_metadata(&dest).is_ok() {
            failed = Some(file_failed(
                &dest,
                format!("another table of this export has the same file name here (`{}`): this folder does not tell their names apart", t.table.name),
            ));
            break;
        }
        match finish(part).await {
            Ok(path) => placed.push(path),
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
        rows = rows.saturating_add(w.rows);
        bytes = bytes.saturating_add(w.bytes);
        files.push(json!({ "table": t.table.name, "path": t.path, "rows": w.rows }));
        warnings.extend(renamed(&w));
    }
    if let Some(e) = failed {
        for path in placed {
            if !asides.has(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
        let left = asides.restore();
        return Err(with_kept_aside(e, left));
    }
    asides.drop_all();
    made.keep();
    Ok(json!({ "folder": folder, "files": files, "rows": rows, "bytes": bytes, "warnings": warnings }))
}

/// The folder a several-table export made, removed when the export does not finish, however it
/// ends: a failure, a cancel, a stop when its connection closes, or its job dropped unfinished when
/// dbee quits. The export's own part files in it go first (a writer thread may still hold one);
/// a folder that holds anything else stays.
struct MadeFolder(Option<PathBuf>);

impl MadeFolder {
    /// The export finished: the folder stays.
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for MadeFolder {
    fn drop(&mut self) {
        let Some(folder) = self.0.take() else { return };
        let ours = format!(".dbee-{}-", std::process::id());
        if let Ok(entries) = std::fs::read_dir(&folder) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(&ours) && name.ends_with(dbee_driver::files::PART_SUFFIX) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let _ = std::fs::remove_dir(&folder);
    }
}

/// The file operations [`Asides`] makes, apart so that the tests can make each fail.
#[derive(Clone, Copy)]
struct FileOps {
    link: fn(&Path, &Path) -> std::io::Result<()>,
    copy: fn(&Path, &Path) -> std::io::Result<u64>,
    rename: fn(&Path, &Path) -> std::io::Result<()>,
}

impl Default for FileOps {
    fn default() -> FileOps {
        FileOps { link: |from, to| std::fs::hard_link(from, to), copy: copy_new, rename: |from, to| std::fs::rename(from, to) }
    }
}

/// `from` copied to `to`, a name no file has: a file there is never replaced (`AlreadyExists`).
fn copy_new(from: &Path, to: &Path) -> std::io::Result<u64> {
    let mut source = std::fs::File::open(from)?;
    let mut made = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    std::io::copy(&mut source, &mut made)
}

/// The files an export replaces, each kept under another name in its folder until the export is
/// placed: a second link to the same file, or a copy where the file system has no links.
#[derive(Default)]
struct Asides {
    kept: Vec<(PathBuf, PathBuf)>,
    ops: FileOps,
}

impl Asides {
    /// Keeps `path` aside, under the first kept name that is free. Neither the link nor the copy
    /// replaces a file: one that appears at a name meanwhile stays, and the next name is tried.
    fn keep(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        for aside in (0..ASIDE_TRIES).map(|n| aside_path(path, n)) {
            if std::fs::symlink_metadata(&aside).is_ok() {
                continue;
            }
            let linked = (self.ops.link)(path, &aside);
            if linked.is_err() {
                match (self.ops.copy)(path, &aside) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        // A copy that stopped part way is not the user's file: it made the name.
                        let _ = std::fs::remove_file(&aside);
                        return Err(e);
                    }
                }
            }
            self.kept.push((path.to_owned(), aside));
            return Ok(());
        }
        Err(std::io::Error::other("every name to keep it aside under is taken"))
    }

    fn has(&self, path: &std::path::Path) -> bool {
        self.kept.iter().any(|(p, _)| p == path)
    }

    /// Each file back at its own name, as it was: each `(path, aside)` that could not be. A file
    /// not replaced yet is still the one at its name (the kept name is a second link to it): a
    /// rename between two links of one file does nothing and says it went well, so the kept name
    /// is removed instead.
    fn restore(&mut self) -> Vec<(PathBuf, PathBuf)> {
        let rename = self.ops.rename;
        self.kept
            .drain(..)
            .filter(|(path, aside)| if same_file(path, aside) { std::fs::remove_file(aside).is_err() } else { rename(aside, path).is_err() })
            .collect()
    }

    /// The export is placed: the files it replaced go.
    fn drop_all(&mut self) {
        for (_, aside) in self.kept.drain(..) {
            let _ = std::fs::remove_file(aside);
        }
    }
}

/// `e`, saying for each file that could not be put back where it is kept now (`data.keptAside`).
fn with_kept_aside(e: EngineError, left: Vec<(PathBuf, PathBuf)>) -> EngineError {
    let EngineError::Db { code, mut message, mut data } = e else { return e };
    if left.is_empty() {
        return EngineError::Db { code, message, data };
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    for (path, aside) in &left {
        let (path_said, aside_said) = (crate::transfers::as_said(path, home.as_deref()), crate::transfers::as_said(aside, home.as_deref()));
        message.push_str(&format!(" dbee could not put {path_said} back as it was: that file is now {aside_said}."));
    }
    let kept: Vec<Json> = left.iter().map(|(path, aside)| json!({ "path": path, "keptAs": aside })).collect();
    match data.as_object_mut() {
        Some(fields) => {
            fields.insert("keptAside".into(), json!(kept));
        }
        None => data = json!({ "keptAside": kept }),
    }
    EngineError::Db { code, message, data }
}

/// The end of the name a file kept aside has.
const ASIDE_END: &str = ".dbee-old";
/// The names [`aside_path`] tries for one file.
const ASIDE_TRIES: u64 = 1000;

/// The name `path` is kept aside under while a forced export replaces it, beside it and not
/// hidden: `<name>.dbee-old`, else `<name>.<n>.dbee-old` (`n` from 1) when that is taken. Should
/// dbee end before the export finishes, a person finds the previous version next to the file;
/// nothing reads it back. The name is cut so the whole fits [`NAME_BYTES`], at a character when
/// it is UTF-8 text and at a byte otherwise.
fn aside_path(path: &Path, n: u64) -> PathBuf {
    let end = if n == 0 { ASIDE_END.to_owned() } else { format!(".{n}{ASIDE_END}") };
    let mut name = cut_name(path.file_name().unwrap_or_default(), NAME_BYTES.saturating_sub(end.len()));
    name.push(&end);
    path.with_file_name(name)
}

/// `name` cut to at most `room` bytes.
fn cut_name(name: &std::ffi::OsStr, room: usize) -> std::ffi::OsString {
    let text = |t: &str| {
        let mut at = room.min(t.len());
        while !t.is_char_boundary(at) {
            at = at.saturating_sub(1);
        }
        std::ffi::OsString::from(t.get(..at).unwrap_or_default())
    };
    if let Some(t) = name.to_str() {
        return text(t);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = name.as_bytes();
        std::ffi::OsString::from_vec(bytes.get(..room.min(bytes.len())).unwrap_or_default().to_vec())
    }
    #[cfg(not(unix))]
    {
        text(&name.to_string_lossy())
    }
}

/// `a` and `b` are two names of one file (where the system says so: on Unix by device and inode).
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// Every table of `tables` written to its part file, closed: the parts and what each holds.
async fn write_several(
    open: impl Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    tables: &[OneTable],
    first: PartFile,
    force: bool,
    allowed: Option<&[PathBuf]>,
    stop: &Arc<Stop>,
    progress: &Arc<Progress>,
) -> Result<Vec<(PartFile, Written)>, EngineError> {
    let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
    let mut parts = Vec::with_capacity(tables.len());
    let mut first = Some(first);
    for t in tables {
        if stop.is_set() {
            return Err(cancelled());
        }
        progress.set_object(Some(t.table.display()));
        let part = match first.take() {
            Some(part) => part,
            None => PartFile::create(&t.path, force, allowed).map_err(|e| part_failed(&t.path, e))?,
        };
        parts.push(stream_into(&conn, &t.sql, part, t.format.clone(), stop, Arc::clone(progress), ReadIn::Plainly).await?);
        progress.items_done.fetch_add(1, std::sync::atomic::Ordering::Release);
    }
    progress.set_object(None);
    Ok(parts)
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
///
/// On every system alike, so a folder of files means the same everywhere:
/// - a schema named like a Windows device (`CON`, `NUL`, `COM1` …, up to its first dot, in any
///   case and with trailing spaces), which would make `CON.orders.csv` the console there, has its
///   first letter encoded (`%43ON.orders.csv`);
/// - a name over 255 bytes, the longest most file systems take, is cut and ends with `~` and 16
///   hex digits of a hash of the schema and table names, so two long names stay two files.
///
/// `a.b` + `c` and `a` + `b.c` give the same file: one export has one schema, so they meet only
/// across two exports into one folder, where the overwrite question asks.
pub(crate) fn table_file(folder: &Path, schema: &str, table: &str, ext: &str) -> Result<PathBuf, EngineError> {
    file_in(folder, schema, table, ext, false)
}

/// The files of one `schema.exportTables`, in the order of `tables`: [`table_file`] for each,
/// except that names equal but for case (`Orders`, `orders`), which a folder that ignores case
/// (macOS, Windows) would make one file, each end with `~` and the hash of its own name: the same
/// file for the same table whatever else is exported, on every system.
pub(crate) fn table_files(folder: &Path, schema: &str, tables: &[&str], ext: &str) -> Result<Vec<PathBuf>, EngineError> {
    let plain = tables.iter().map(|t| table_file(folder, schema, t, ext)).collect::<Result<Vec<_>, _>>()?;
    let folded: Vec<String> = plain.iter().map(|p| p.as_os_str().to_string_lossy().to_lowercase()).collect();
    tables
        .iter()
        .zip(&plain)
        .zip(&folded)
        .map(
            |((t, path), key)| if folded.iter().filter(|k| *k == key).count() > 1 { file_in(folder, schema, t, ext, true) } else { Ok(path.clone()) },
        )
        .collect()
}

/// The longest file name written, in bytes.
const NAME_BYTES: usize = 255;

/// [`table_file`]'s name, ending with the names' hash when `tagged` or too long.
fn file_in(folder: &Path, schema: &str, table: &str, ext: &str, tagged: bool) -> Result<PathBuf, EngineError> {
    if schema.is_empty() || table.is_empty() {
        return Err(bad("a schema or table name is empty; it cannot name a file"));
    }
    let stem = format!("{}.{}", not_a_device(file_name_part(schema)), file_name_part(table));
    let ext = file_name_part(ext);
    let name = if tagged || stem.len() + 1 + ext.len() > NAME_BYTES {
        let tag = format!("~{:016x}", fnv1a(&[schema.as_bytes(), &[0], table.as_bytes()]));
        let mut keep = NAME_BYTES.saturating_sub(tag.len() + 1 + ext.len()).min(stem.len());
        while !stem.is_char_boundary(keep) {
            keep -= 1;
        }
        format!("{}{tag}.{ext}", &stem[..keep])
    } else {
        format!("{stem}.{ext}")
    };
    let path = folder.join(&name);
    // What the encoding promises, checked: one plain name, in `folder`.
    let one_name = matches!(Path::new(&name).components().collect::<Vec<_>>().as_slice(), [Component::Normal(n)] if *n == name.as_str());
    if !one_name || path.parent() != Some(folder) {
        return Err(bad(format!("`{schema}`.`{table}` cannot name a file in the folder")));
    }
    Ok(path)
}

/// `part` (a file name's start) with its first letter encoded when, up to its first dot and
/// without trailing spaces, it is a Windows device name in any case.
pub(crate) fn not_a_device(part: String) -> String {
    const DEVICES: &[&str] = &["CON", "PRN", "AUX", "NUL"];
    let stem = part.split('.').next().unwrap_or_default().trim_end_matches(' ').to_ascii_uppercase();
    let numbered = stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes().get(3).is_some_and(u8::is_ascii_digit);
    if !DEVICES.contains(&stem.as_str()) && !numbered {
        return part;
    }
    let mut chars = part.chars();
    match chars.next() {
        // Device names are ASCII, so their first letter is one byte.
        Some(c) => format!("%{:02X}{}", u32::from(c), chars.as_str()),
        None => part,
    }
}

/// FNV-1a, 64 bits, over `parts` one after another: a hash that is the same in every build.
pub(crate) fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in parts.iter().flat_map(|p| p.iter()) {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// `name` with each byte of a character a file name may not hold, and of `%`, as `%XX`. The
/// characters Windows refuses in a name (`<>:"/\|?*`) are encoded on every system, so a name is
/// the same wherever dbee runs.
pub(crate) fn file_name_part(name: &str) -> String {
    let refused = |c: char| c.is_control() || matches!(c, '/' | '\\' | '%' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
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
    // `run`: the result asked for is the one of that run, or a later run has replaced it.
    if let Some(run) = p::opt_usize(params, "run")?
        && q.results.get(index).is_none_or(|o| u64::try_from(run).ok() != Some(o.run))
    {
        let message = "The tab has run again since: the result asked for is gone. Nothing was written.";
        return Err(TransferError::StaleResult { run: q.results.get(index).map(|o| o.run) }.into_error(message));
    }
    let outcome = q.results.get(index).ok_or_else(|| disabled(NO_RESULT))?;
    let c = s.state.connection(Which::Tab(q.id)).ok_or_else(|| disabled(super::NOT_CONNECTED))?;
    let statement = outcome.statement.to_string();
    let result = Arc::clone(&outcome.result);
    let literals = outcome.literals.clone();
    let moved_since = outcome.session != c.session_moves;
    // Where the statement ran, not where the tab is now: a later statement of the same run may
    // have moved the session (`SELECT …; USE prod;`).
    let ran_in = outcome.ran_in.clone().unwrap_or_else(|| c.starts_in(q));
    let plan = RerunPlan::of(c, ran_in.clone(), &statement, &result, outcome.session);
    let sql_table = sql_name(&q.title);
    if dialog_param(params)? {
        let ext = load_export_options(s.config_dir.as_deref()).format;
        let data = json!({
            "tab": q.id,
            "result": index,
            "statement": statement,
            "shown": result.rows.len(),
            "complete": result.complete,
            // The rows the server sent, all of them counted: a cut result's text line says them.
            "rowsSeen": result.rows_seen,
            "rerun": !result.complete && plan.why.is_none(),
            "why": if result.complete { None } else { plan.why.clone() },
            "differs": if result.complete || plan.why.is_some() { Vec::new() } else { plan.differs.clone() },
            "transactionOpen": c.transaction().is_some(),
            "database": ran_in.summary(),
            "suggested": format!("{}-{}.{ext}", file_name_part(&sql_table), stamp()),
            // The table a SQL file's INSERTs name.
            "sqlTable": sql_table,
            "folder": load_folder(s.config_dir.as_deref(), Folder::Export),
            "options": options_json(s),
        });
        return open_dialog(s, "queryExport", data);
    }
    file_params(params)?;
    let path = needed_path(s, params, "path")?;
    let format = p::opt_str(params, "format")?.unwrap_or("csv");
    let shown_only = p::opt_one_of(params, "rows", &["all", "shown"])? == Some("shown");
    let id = c.id;
    if let Some(why) = crate::transfers::busy_reason(s, id) {
        return Err(disabled(why));
    }
    // Written from the rows held: a complete result, or the rows shown when asked for. Else the
    // statement runs again, when it may.
    let held = result.complete || shown_only;
    if !held && let Some(why) = &plan.why {
        return Err(disabled(why.message.clone()));
    }
    let header = p::bool_or(params, "header", true)?;
    let delimiter = p::opt_str(params, "delimiter")?.unwrap_or(",");
    let csv = CsvOptions { delimiter: Delimiter::from_text(delimiter).unwrap_or_default(), header };
    let dialect = c.dialect;
    // SQL: the result's own columns, typed by class (no catalog table to match).
    let written = written_format(format, csv, dialect, p::opt_str(params, "sqlTable")?.unwrap_or(&sql_table), Vec::new())?;
    let order = outcome.order().cloned();
    let from = TransferFrom::Tab(q.id);
    let query = c.query.as_ref().filter(|q| !q.is_closed()).map(Arc::clone);
    // A statement running on the query connection (a run of any tab, a commit or a rollback).
    let session_busy = c.query_run.is_some();
    let read_only = c.config.read_only || c.info.read_only;
    if !held && query.is_none() {
        return Err(disabled(SETTINGS_UNREADABLE));
    }
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(super::comes_later());
    }
    let part = part_file(s, &path, p::bool_or(params, "force", false)?)?;
    let stop = Arc::new(Stop::default());
    let total = if held { u64::try_from(result.rows.len()).ok() } else { Some(result.rows_seen) };
    let progress = Arc::new(Progress::new(total, None, None));
    progress.set_object(Some(statement_object(&statement)));
    let then = keep_choices(format, header, delimiter, path.parent().map(Path::to_path_buf));
    let started =
        Started { kind: TransferKind::Export, connection: id, from, file: Some(path), stop: Arc::clone(&stop), progress: Arc::clone(&progress) };
    if held {
        let scope = if result.complete { "all" } else { "shown" };
        // A MySQL file says which zone its values were printed in, read from the tab's session
        // when no statement may have changed it since. The export does not wait for a statement
        // running on that session: the file is then written without the zone, and says so.
        let zone = match (&written, &query) {
            (Format::Sql { dialect: dbee_sql::Dialect::MySql, .. }, _) if moved_since => Some(Err(zone_unknown())),
            (Format::Sql { dialect: dbee_sql::Dialect::MySql, .. }, None) => Some(Err(zone_unread(ZONE_NO_SESSION))),
            (Format::Sql { dialect: dbee_sql::Dialect::MySql, .. }, Some(_)) if session_busy => Some(Err(zone_unread(ZONE_BUSY))),
            (Format::Sql { dialect: dbee_sql::Dialect::MySql, .. }, Some(q)) => Some(Ok(Arc::clone(q))),
            _ => None,
        };
        let work = export_held(Held { result, order, literals, zone }, scope, part, written, stop, progress);
        return Ok(Outcome::Started(crate::transfers::start(s, "query.export", started, |_| work, then)));
    }
    let query = query.ok_or_else(|| disabled(SETTINGS_UNREADABLE))?;
    // A connection of its own, reading as the tab's does: `Purpose::Query`.
    let open = crate::transfers::side::open_side_connection(s, id, Purpose::Query, Arc::clone(&stop))?;
    let shown = u64::try_from(result.rows.len()).unwrap_or(u64::MAX);
    let timestamps = timestamp_columns(&result.columns).into_iter().map(|(_, name)| name.to_owned()).collect();
    let job = Rerun {
        statement,
        dialect,
        query,
        settings: plan.settings,
        variables: plan.variables,
        database: plan.database,
        read_only,
        shown,
        timestamps,
    };
    let work = async move { export_rerun(open, job, part, written, stop, progress).await.map_err(from_rerun) };
    Ok(Outcome::Started(crate::transfers::start(s, "query.export", started, |_| work, then)))
}

/// Why a cut result will not run again because the tab's session cannot be read now.
const SETTINGS_UNREADABLE: &str = "dbee can't read this tab's settings now, so the query won't run again: only the rows shown can be saved";

/// `name` as an SQL table name and a file name's start, as the export dialog prefills them from a
/// query tab's title: lower case, each run of other characters than letters,
/// digits and `_` one `_` (`Query 1` → `query_1`).
fn sql_name(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for c in title.trim().chars() {
        if c.is_alphanumeric() || c == '_' {
            out.extend(c.to_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_owned();
    if out.is_empty() { "query".to_owned() } else { out }
}

/// A statement as a transfer's `object`, which the footer draws as given: its first
/// words on one line, at most 60 characters, ending with `…` when cut.
fn statement_object(statement: &str) -> String {
    const MOST: usize = 60;
    let line = statement.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MOST {
        return line;
    }
    let cut: String = line.chars().take(MOST).collect();
    format!("{}…", cut.trim_end())
}

/// What the tab's session gives a re-run, as read when the export starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settings {
    /// Postgres: the `SET`s of the session (`pg_settings`) and the role.
    Postgres,
    /// MySQL: the session variables that differ from the global ones, by thread.
    ByThread,
    /// MariaDB, which does not list them by thread: a fixed list.
    FixedList,
    /// SQLite: nothing a fresh connection lacks that dbee can copy.
    None,
}

/// Whether a result may run again, and what a fresh session lacks.
struct RerunPlan {
    /// Why it may not; the dialog's `why`.
    why: Option<Words>,
    /// What a fresh session lacks; the dialog's `differs`.
    differs: Vec<Words>,
    settings: Settings,
    /// MySQL: the user variables the statement names.
    variables: Vec<String>,
    /// MySQL: the database to make current.
    database: Option<String>,
}

impl RerunPlan {
    /// `session`: [`crate::Connected::session_moves`] as it was when the result was made.
    /// `current`: the database the statement ran in.
    fn of(c: &crate::Connected, current: crate::state::CurrentDatabase, statement: &str, result: &dbee_core::ResultSet, session: u64) -> RerunPlan {
        let d = c.dialect;
        let kind = c.config.kind;
        let shown = thousands(result.rows.len() as u64);
        let words = |code: &str, message: String| Words::new(code, message);
        let settings = match kind {
            DbKind::Postgres => Settings::Postgres,
            DbKind::MySql => Settings::ByThread,
            DbKind::MariaDb => Settings::FixedList,
            _ => Settings::None,
        };
        let variables = dbee_sql::rerun::user_variables(d, statement);
        let database = current.database.clone().filter(|_| d == dbee_sql::Dialect::MySql);
        let failed = c.transaction().is_some_and(|t| t.state == dbee_driver::TransactionState::Failed);
        let unreadable = c.query.as_ref().is_none_or(|q| q.is_closed()) || c.query_run.is_some() || failed;
        let verdict = dbee_sql::rerun::verdict(d, statement);
        let why = match verdict.code() {
            Some("locksRows") => {
                Some(words("locksRows", format!("This statement locks rows, so it won't run again: only the {shown} rows shown are saved.")))
            }
            Some("changesSession") => Some(words(
                "changesSession",
                format!("This statement sets a user variable, so it won't run again: only the {shown} rows shown are saved."),
            )),
            Some(code) => Some(words(code, format!("This statement may change data, so it won't run again: only the {shown} rows shown are saved."))),
            // Another statement on the session (in any tab) may have changed what this one reads.
            None if session != c.session_moves => Some(words(
                "sessionChanged",
                format!(
                    "A statement run since this result was made may have changed what it reads (a SET, USE, temporary table or rollback), \
                     so the query won't run again: only the {shown} rows shown are saved."
                ),
            )),
            None if unreadable => match variables.first() {
                Some(v) => Some(
                    words(
                        "userVariableUnreadable",
                        format!("dbee can't copy `@{v}` from this tab, so the query won't run again: only the {shown} rows shown are saved."),
                    )
                    .about(format!("@{v}")),
                ),
                None => Some(words(
                    "settingsUnreadable",
                    format!("dbee can't read this tab's settings now, so the query won't run again: only the {shown} rows shown are saved."),
                )),
            },
            // Known to be none is fine: the fresh connection starts in none either.
            None if d == dbee_sql::Dialect::MySql && !current.known => Some(words(
                "databaseUnknown",
                format!("dbee can't tell which database this ran in, so it won't run again: only the {shown} rows shown are saved."),
            )),
            None => None,
        };
        let mut differs = Vec::new();
        if c.transaction().is_some() {
            differs.push(words("openTransaction", "the changes not yet committed in this tab".into()));
        }
        for name in dbee_sql::rerun::tables_named(d, statement) {
            let known = c.catalog.schemas.iter().flat_map(|sc| &sc.tables).any(|t| t.table.name.eq_ignore_ascii_case(&name));
            if !known
                && !(d == dbee_sql::Dialect::Postgres && name.starts_with("pg_"))
                && !(d == dbee_sql::Dialect::Sqlite && name.starts_with("sqlite_"))
            {
                differs.push(words("temporaryTable", format!("the temporary table `{name}`")).about(name));
            }
        }
        if settings == Settings::FixedList {
            differs.push(words("sessionSettingsUnknown", "some of this tab's settings (dbee couldn't read them all)".into()));
        }
        RerunPlan { why, differs, settings, variables, database }
    }
}

/// `n` with a comma between each group of three digits.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A result held in memory, as an export writes it.
struct Held {
    result: Arc<dbee_core::ResultSet>,
    /// The order the grid shows its rows in, after a `query.sortResult`.
    order: Option<Arc<[u32]>>,
    /// SQLite: each value's own literal.
    literals: Option<Arc<dbee_driver::HeldLiterals>>,
    /// MySQL's SQL file: the tab's query connection to read the zone its values were printed in,
    /// or the warning that it cannot be named.
    zone: Option<Result<Arc<dyn dbee_driver::Connection>, Warning>>,
}

/// Why the zone of a held result's SQL file was not read: no session of the tab is open.
const ZONE_NO_SESSION: &str = "This tab has no open session to read its time zone from";
/// Why the zone of a held result's SQL file was not read: a statement runs on the tab's session.
const ZONE_BUSY: &str = "Another statement is running on this tab's session, so dbee did not wait to read its time zone";

/// The [`WarningCode::ZoneNotNamed`] warning of a held result whose zone was not read: `why`.
fn zone_unread(why: &str) -> Warning {
    let message = format!(
        "{why}, so the file cannot name the zone its values are in: load it on a session in that zone, \
         or TIMESTAMP values may load as other instants."
    );
    Warning { code: WarningCode::ZoneNotNamed, object: None, message }
}

/// The [`WarningCode::ZoneNotNamed`] warning of a held result whose zone may have changed since.
fn zone_unknown() -> Warning {
    let message = "A statement run since this result was made may have changed the tab's time zone, which the file therefore cannot name: \
                   load it on a session in the zone the values were printed in, or TIMESTAMP values may load as other instants."
        .to_owned();
    Warning { code: WarningCode::ZoneNotNamed, object: None, message }
}

/// How far apart the two instants of a local time a zone has twice can be: the clocks go back
/// half an hour, an hour or two.
const TWICE_SHIFTS: [u32; 3] = [1800, 3600, 7200];
/// The values of a held result's column asked about in one statement.
const TWICE_BATCH: usize = 200;
/// The distinct values of one column of a held result asked about at most; a column with more
/// gets the warning that it may hold such a time, unchecked.
const TWICE_CHECKED: usize = 10_000;
/// The years asked about for a re-run, whose values are not held: those a TIMESTAMP holds.
const TWICE_YEARS: std::ops::RangeInclusive<u32> = 1970..=2037;

/// The indexes and names of the columns of `columns` typed `TIMESTAMP`: the type MySQL and
/// MariaDB print in the session's time zone and read back in the loader's.
fn timestamp_columns(columns: &[dbee_core::Column]) -> Vec<(usize, &str)> {
    columns.iter().enumerate().filter(|(_, c)| c.base_type.eq_ignore_ascii_case("timestamp")).map(|(i, c)| (i, c.name.as_str())).collect()
}

/// What a user does about a local time the zone has twice.
const TWICE_WHAT_TO_DO: &str = "To keep every instant, run the query on a session in time zone '+00:00' and export again.";

/// The `localTimeTwice` warning of `column` when it may hold such a time but dbee did not check
/// each value.
fn twice_may(column: &str) -> Warning {
    let message = format!(
        "The tab's time zone turns its clocks back, so a value of {column} in the hour it has twice cannot be told apart \
         from the other instant of that local time: the file holds the local time, which loads as one of the two. {TWICE_WHAT_TO_DO}"
    );
    Warning { code: WarningCode::LocalTimeTwice, object: Some(column.to_owned()), message }
}

/// MySQL and MariaDB print a `TIMESTAMP` in the session's time zone, so in the hour a zone that
/// turns its clocks back has twice, two instants print as the same local time and a file of that
/// text loads both as one of them. The `localTimeTwice` warning of each `TIMESTAMP` column of a
/// held `result` that holds such a time, asked of the session that printed it, `conn`. A
/// question the server does not answer costs the precision, not the export: the column gets the
/// warning that it may hold one.
async fn twice_held(conn: &Arc<dyn dbee_driver::Connection>, result: &dbee_core::ResultSet, stop: &Arc<Stop>) -> Result<Vec<Warning>, EngineError> {
    let mut warnings = Vec::new();
    for (i, column) in timestamp_columns(&result.columns) {
        let mut values: Vec<&str> = result.rows.iter().filter_map(|r| r.get(i).and_then(|c| c.as_deref())).collect();
        values.sort_unstable();
        values.dedup();
        if values.len() > TWICE_CHECKED {
            warnings.push(twice_may(column));
            continue;
        }
        let mut twice: Vec<String> = Vec::new();
        let mut unanswered = false;
        for batch in values.chunks(TWICE_BATCH) {
            let Ok(sql) = twice_question(batch) else {
                unanswered = true;
                break;
            };
            match stoppable(conn.canceller(), conn.run_untyped(&sql, SETTINGS_LIMITS), stop).await {
                Ok(r) => twice.extend(r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten())),
                Err(DbError::Cancelled) => return Err(cancelled()),
                Err(_) => {
                    unanswered = true;
                    break;
                }
            }
        }
        if unanswered {
            warnings.push(twice_may(column));
        } else if let Some(first) = twice.iter().min() {
            let message = format!(
                "{} value(s) of {column} (the first: {first}) are a local time the tab's time zone has twice, in the hour its clocks \
                 are turned back: the file cannot tell the two instants apart, and loads each as one of them. {TWICE_WHAT_TO_DO}",
                twice.len()
            );
            warnings.push(Warning { code: WarningCode::LocalTimeTwice, object: Some(column.to_owned()), message });
        }
    }
    Ok(warnings)
}

/// The statement that selects those of `values` (local times as the session printed them) the
/// session's time zone has twice: a local time that also names the instant half an hour, an hour
/// or two hours away from the one the server reads it as.
fn twice_question(values: &[&str]) -> Result<String, dbee_sql::SqlError> {
    let rows = values.iter().map(|v| dbee_sql::Dialect::MySql.literal(v).map(|l| format!("SELECT {l} AS v"))).collect::<Result<Vec<_>, _>>()?;
    let other = TWICE_SHIFTS
        .iter()
        .map(|d| format!("FROM_UNIXTIME(UNIX_TIMESTAMP(x.v) - {d}), FROM_UNIXTIME(UNIX_TIMESTAMP(x.v) + {d})"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!("SELECT x.v FROM ({}) x WHERE CAST(x.v AS DATETIME(6)) IN ({other})", rows.join(" UNION ALL ")))
}

/// A re-run's values are not held, so its `localTimeTwice` warning names each `TIMESTAMP`
/// column, `columns`, when the session's time zone, read on `conn`, changes its offset in any
/// year a `TIMESTAMP` holds (its time of day at noon UTC differs between January and July).
async fn twice_rerun(conn: &Arc<dyn dbee_driver::Connection>, columns: &[String], stop: &Arc<Stop>) -> Result<Vec<Warning>, EngineError> {
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    let years = TWICE_YEARS.map(|y| format!("SELECT {y} AS y")).collect::<Vec<_>>().join(" UNION ALL ");
    let at = |month: &str| format!("TIME(CONVERT_TZ(CONCAT(x.y, '-{month}-15 12:00:00'), '+00:00', @@session.time_zone))");
    let sql = format!("SELECT COUNT(*) FROM ({years}) x WHERE {} <> {}", at("01"), at("07"));
    let changes = match stoppable(conn.canceller(), conn.run_untyped(&sql, SETTINGS_LIMITS), stop).await {
        Ok(r) => r.rows.into_iter().next().and_then(|row| row.into_iter().next().flatten()).is_none_or(|n| n != "0"),
        Err(DbError::Cancelled) => return Err(cancelled()),
        Err(_) => true,
    };
    Ok(if changes { columns.iter().map(|c| twice_may(c)).collect() } else { Vec::new() })
}

/// The rows a result holds written to `part`, in the order the grid shows them, without the
/// server. On SQLite a SQL file writes each value as the literal of its own type, as the run
/// kept it; on MySQL it starts with the zone its values were printed in ([`rerun_head`]).
async fn export_held(
    held: Held,
    scope: &'static str,
    part: PartFile,
    format: Format,
    stop: Arc<Stop>,
    progress: Arc<Progress>,
) -> Result<Json, EngineError> {
    let Held { result, order, literals, zone } = held;
    let mut warnings = Vec::new();
    let format = match format {
        Format::Sql { dialect, table, columns, head, .. } => {
            let head = match zone {
                // A session that fails to answer (gone, killed) costs the file its zone, not
                // the export.
                Some(Ok(conn)) => match rerun_head(&conn, dialect, &stop).await {
                    Ok((head, warning)) => {
                        warnings.extend(warning);
                        // A zone named in the file: values it has twice cannot be told apart.
                        if dialect == dbee_sql::Dialect::MySql && !head.is_empty() {
                            warnings.extend(twice_held(&conn, &result, &stop).await?);
                        }
                        head
                    }
                    Err(_) if stop.is_set() => return Err(cancelled()),
                    Err(e) => {
                        warnings.push(zone_unread(&format!("dbee could not read this tab's time zone ({})", e.to_string().trim_end_matches('.'))));
                        head
                    }
                },
                Some(Err(warning)) => {
                    warnings.push(warning);
                    head
                }
                None => head,
            };
            let literal = dialect == dbee_sql::Dialect::Sqlite && literals.is_some();
            Format::Sql { dialect, table, columns, literals: literal, head }
        }
        other => other,
    };
    let as_literals = matches!(format, Format::Sql { literals: true, .. }).then_some(literals).flatten();
    let feed_stop = Arc::clone(&stop);
    let feed = move |out: RowsOut| async move {
        out.send(RowsMsg::Columns(result.columns.clone())).await?;
        let n = result.rows.len();
        // The row shown at `i`, by its place in the result.
        let at = |i: usize| match &order {
            Some(order) => order.get(i).and_then(|r| usize::try_from(*r).ok()),
            None => Some(i),
        };
        let row_of = |r: usize| -> Result<Option<Vec<dbee_core::Cell>>, DbError> {
            let Some(row) = result.rows.get(r) else { return Ok(None) };
            let Some(held) = &as_literals else { return Ok(Some(row.clone())) };
            let cells = row.iter().enumerate().map(|(c, shown)| held.literal(r, c, shown.as_deref())).collect::<Result<Vec<_>, String>>();
            cells.map(Some).map_err(|e| DbError::Other(format!("a value cannot be written as SQL: {e}")))
        };
        let mut sent = 0u64;
        let mut i = 0;
        while i < n {
            if feed_stop.is_set() {
                return Err(DbError::Cancelled);
            }
            let mut batch: Vec<Vec<dbee_core::Cell>> = Vec::with_capacity(BATCH_ROWS.min(n - i));
            for r in (i..n.min(i + BATCH_ROWS)).filter_map(at) {
                batch.extend(row_of(r)?);
            }
            sent = sent.saturating_add(batch.len() as u64);
            out.send(RowsMsg::Batch(batch)).await?;
            i += BATCH_ROWS;
        }
        Ok(StreamEnd { rows: sent })
    };
    let (part, written) = write_from(part, format, &stop, progress, feed).await?;
    let path = finish(part).await?;
    warnings.extend(renamed(&written));
    Ok(json!({ "path": path, "rows": written.rows, "bytes": written.bytes, "scope": scope, "warnings": warnings }))
}

/// A re-run's job: what it runs and what of the tab's session it carries.
struct Rerun {
    statement: String,
    dialect: dbee_sql::Dialect,
    /// The tab's query connection, which the settings are read on.
    query: Arc<dyn dbee_driver::Connection>,
    settings: Settings,
    variables: Vec<String>,
    database: Option<String>,
    /// The connection is read-only: SQLite's `query_only` is on already, and refuses a reset.
    read_only: bool,
    /// The rows the result holds, which can be exported when the re-run is refused.
    shown: u64,
    /// The result's `TIMESTAMP` columns, by name: what a SQL file in a zone that turns its
    /// clocks back may not tell apart.
    timestamps: Vec<String>,
}

/// Limits for reading a session's settings: a few hundred rows of short text.
const SETTINGS_LIMITS: dbee_driver::Limits = dbee_driver::Limits { max_rows: 2_000, max_bytes: 4 * 1024 * 1024 };

/// The MySQL session variables never copied: the connection's own (`autocommit`, session tracking
/// dbee sets), and those that only mean something on the connection that has them.
const NOT_COPIED: &[&str] = &[
    "autocommit",
    "gtid_next",
    "identity",
    "insert_id",
    "last_insert_id",
    "pseudo_thread_id",
    "rand_seed1",
    "rand_seed2",
    "session_track_gtids",
    "session_track_schema",
    "session_track_state_change",
    "session_track_system_variables",
    "session_track_transaction_info",
    "sql_log_bin",
    "timestamp",
    "transaction_read_only",
    "tx_read_only",
];

/// True for a MySQL setting of how text is encoded on the connection (`character_set_*`,
/// `collation_*`): never copied, so the fresh connection reads dbee's statements and sends its
/// rows as UTF-8, whatever the tab's session was given.
fn is_encoding_setting(name: &str) -> bool {
    name.starts_with("character_set_") || name.starts_with("collation_")
}

/// The Postgres session settings never copied: how text is read (`client_encoding`,
/// `standard_conforming_strings`, `backslash_quote`: dbee's connections keep their own values),
/// and `idle_in_transaction_session_timeout`, which would end the re-run's transaction while a
/// slow file is written.
const PG_NOT_COPIED: &[&str] = &["client_encoding", "standard_conforming_strings", "backslash_quote", "idle_in_transaction_session_timeout"];

/// One step that gives a fresh connection the tab's session.
#[derive(Debug, PartialEq)]
enum SessionStep {
    /// A statement of dbee's own text, values quoted (MySQL: one statement per message, as its
    /// client never allows more).
    Sql(String),
    /// A Postgres setting, its name and value bound ([`dbee_driver::Connection::set_setting`]).
    Setting { name: String, value: String },
}

/// The steps that copy MySQL session variables, from rows of (name, value) as
/// `performance_schema.variables_by_thread` or the fixed list give them: each `SET SESSION` with
/// the variable it copies. Left out: a variable [`NOT_COPIED`], one of the text's encoding
/// ([`is_encoding_setting`]), a NULL, and a name that is not letters, digits and `_`. A value is
/// written bare when it is a number, else as the dialect's literal.
fn mysql_steps(rows: &[Vec<Option<String>>], d: dbee_sql::Dialect) -> Result<Vec<(SessionStep, String)>, DbError> {
    let mut out = Vec::new();
    for row in rows {
        let [Some(name), Some(value)] = row.as_slice() else { continue };
        let name = name.to_ascii_lowercase();
        if NOT_COPIED.contains(&name.as_str())
            || is_encoding_setting(&name)
            || name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        let value = if !value.is_empty() && value.parse::<f64>().is_ok() {
            value.clone()
        } else {
            d.literal(value).map_err(|e| DbError::Other(e.to_string()))?
        };
        out.push((SessionStep::Sql(format!("SET SESSION {name} = {value}")), name));
    }
    Ok(out)
}

/// MariaDB's settings a re-run copies when the session's own cannot be listed.
const FIXED_LIST: &[&str] = &["time_zone", "sql_mode", "div_precision_increment", "group_concat_max_len", "sql_select_limit", "max_join_size"];

/// The first table the statement names that is a temporary table of the tab's session, read on
/// its query connection: a re-run on a connection of its own would not see it, or would read the
/// permanent table it hides. Postgres lists the session's temporary schema, SQLite its `temp`
/// schema; MySQL and MariaDB list no session's temporary tables, so each name is asked for with
/// `SHOW CREATE TABLE`, which says `TEMPORARY` (a name that is no table there is no temporary one).
/// Names are compared without case: a name too many refuses a re-run, never one too few.
async fn temporary_table_read(job: &Rerun) -> Result<Option<String>, DbError> {
    let names = dbee_sql::rerun::tables_named(job.dialect, &job.statement);
    if names.is_empty() {
        return Ok(None);
    }
    let q = &job.query;
    let listed = match job.dialect {
        dbee_sql::Dialect::Postgres => "SELECT relname FROM pg_catalog.pg_class WHERE relnamespace = pg_catalog.pg_my_temp_schema()",
        dbee_sql::Dialect::Sqlite => "SELECT name FROM sqlite_temp_master WHERE type IN ('table', 'view')",
        dbee_sql::Dialect::MySql => {
            for name in names {
                let Ok(ident) = job.dialect.ident(&name) else { continue };
                let Ok(rs) = q.run(&format!("SHOW CREATE TABLE {ident}"), SETTINGS_LIMITS).await else { continue };
                let temporary = rs.rows.first().and_then(|r| r.get(1)).and_then(Option::as_deref).is_some_and(|create| {
                    create.split_whitespace().take(2).map(str::to_ascii_uppercase).eq(["CREATE", "TEMPORARY"].map(str::to_owned))
                });
                if temporary {
                    return Ok(Some(name));
                }
            }
            return Ok(None);
        }
    };
    let rs = q.run(listed, SETTINGS_LIMITS).await?;
    let temporary: Vec<&str> = rs.rows.iter().filter_map(|r| r.first().and_then(Option::as_deref)).collect();
    Ok(names.into_iter().find(|n| temporary.iter().any(|t| t.eq_ignore_ascii_case(n))))
}

/// The statements that give a fresh connection the tab's session, read on the tab's query
/// connection: each with the setting it copies.
///
/// Also whether the settings could only be read from the fixed list where they were expected by
/// thread (MySQL with `performance_schema` off), which the dialog did not say.
///
/// These reads run on the tab's query connection without marking it running: a cancel the user
/// aims at a statement queued behind them can land on dbee's read instead. The export then fails,
/// and the user's statement runs uncancelled; the tab's transaction is not touched.
async fn read_session(job: &Rerun) -> Result<(Vec<(SessionStep, String)>, bool), DbError> {
    let q = &job.query;
    let d = job.dialect;
    // Not stoppable: a cancel request on the tab's connection would hit whatever runs on it then,
    // which may be the user's next statement. These reads are short.
    let read = |sql: String| async move { q.run(&sql, SETTINGS_LIMITS).await };
    let lit = |v: &str| d.literal(v).map_err(|e| DbError::Other(e.to_string()));
    let mut out = Vec::new();
    let mut unknown = false;
    match job.settings {
        Settings::Postgres => {
            let rs = read(
                "SELECT name, setting FROM pg_settings WHERE (source = 'session' AND context IN ('user', 'superuser') \
                 AND name NOT IN ('role', 'session_authorization', 'transaction_read_only', 'transaction_isolation', 'transaction_deferrable')) \
                 OR name = 'client_encoding'"
                    .into(),
            )
            .await?;
            for row in &rs.rows {
                let [Some(name), Some(setting)] = row.as_slice() else { continue };
                // The tab's values were read through its own encoding: other than UTF-8, they are
                // not the text the session holds.
                if name == "client_encoding" && !setting.eq_ignore_ascii_case("UTF8") {
                    return Err(DbError::Other(format!(
                        "the tab's session reads text as {setting}, not UTF-8, so dbee did not run the statement again: its settings \
                         would not read the same. Run SET client_encoding = 'UTF8' in the tab first, or export the rows shown."
                    )));
                }
                if PG_NOT_COPIED.contains(&name.as_str()) {
                    continue;
                }
                out.push((SessionStep::Setting { name: name.clone(), value: setting.clone() }, name.clone()));
            }
            let rs = read("SELECT current_user, session_user".into()).await?;
            if let Some([Some(current), Some(session)]) = rs.rows.first().map(Vec::as_slice)
                && current != session
            {
                out.push((SessionStep::Setting { name: "role".into(), value: current.clone() }, "role".into()));
            }
        }
        Settings::ByThread | Settings::FixedList => {
            // The query connection's thread: none is listed when `performance_schema` is off, and
            // then the fixed list is copied, with a warning that other settings may differ.
            let by_thread = job.settings == Settings::ByThread
                && read("SELECT THREAD_ID FROM performance_schema.threads WHERE PROCESSLIST_ID = CONNECTION_ID()".into())
                    .await
                    .is_ok_and(|rs| !rs.rows.is_empty());
            unknown = job.settings == Settings::ByThread && !by_thread;
            let rows = match by_thread {
                true => {
                    read(
                        "SELECT v.VARIABLE_NAME, v.VARIABLE_VALUE FROM performance_schema.variables_by_thread v \
                     JOIN performance_schema.global_variables g ON g.VARIABLE_NAME = v.VARIABLE_NAME \
                     WHERE v.THREAD_ID = (SELECT THREAD_ID FROM performance_schema.threads WHERE PROCESSLIST_ID = CONNECTION_ID()) \
                     AND NOT (v.VARIABLE_VALUE <=> g.VARIABLE_VALUE)"
                            .into(),
                    )
                    .await?
                    .rows
                }
                false => {
                    let names: Vec<String> = FIXED_LIST.iter().map(|n| format!("@@SESSION.{n}")).collect();
                    let rs = read(format!("SELECT {}", names.join(", "))).await?;
                    let values = rs.rows.into_iter().next().unwrap_or_default();
                    FIXED_LIST.iter().zip(values).map(|(n, v)| vec![Some((*n).to_owned()), v]).collect()
                }
            };
            out.extend(mysql_steps(&rows, d)?);
            if !job.variables.is_empty() {
                let names = job
                    .variables
                    .iter()
                    .map(|v| d.ident(v).map(|i| format!("@{i}")))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| DbError::Other(e.to_string()))?;
                let rs = read(format!("SELECT {}", names.join(", "))).await?;
                let values = rs.rows.into_iter().next().unwrap_or_default();
                for ((var, value), column) in names.iter().zip(values).zip(&rs.columns) {
                    let value = match value {
                        None => "NULL".to_owned(),
                        Some(v) if column.class == dbee_core::TypeClass::Number && v.parse::<f64>().is_ok() => v,
                        Some(v)
                            if column.class == dbee_core::TypeClass::Binary
                                && v.starts_with("0x")
                                && v[2..].bytes().all(|b| b.is_ascii_hexdigit()) =>
                        {
                            v
                        }
                        Some(v) => lit(&v)?,
                    };
                    out.push((SessionStep::Sql(format!("SET {var} = {value}")), var.clone()));
                }
            }
        }
        Settings::None => {}
    }
    Ok((out, unknown))
}

/// A cut result's statement run again on a connection of its own (`open`), after the tab's
/// session is read and given to it, in a read-only transaction, its rows streamed into `part`.
/// A setting the fresh connection refuses is a warning (`settingNotCopied`); a user variable or
/// the database it refuses fails the export, as the statement would read something else.
async fn export_rerun(
    open: impl Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send,
    job: Rerun,
    part: PartFile,
    format: Format,
    stop: Arc<Stop>,
    progress: Arc<Progress>,
) -> Result<Json, EngineError> {
    if let Some(table) = temporary_table_read(&job).await.map_err(|e| db_failed(&e))? {
        let message = format!(
            "The statement reads `{table}`, a temporary table of this tab's session, which dbee cannot read from another connection, \
             so it did not run it again. The {} rows shown can still be exported.",
            job.shown
        );
        return Err(TransferError::RerunTemporaryTable { shown: job.shown, table }.into_error(message));
    }
    let (copy, unknown) = read_session(&job).await.map_err(|e| db_failed(&e))?;
    let conn = open.await.map_err(|e| db_failed(&e.into_db_error()))?;
    let d = job.dialect;
    let send = |sql: String| {
        let conn = Arc::clone(&conn);
        let stop = Arc::clone(&stop);
        async move { stoppable(conn.canceller(), conn.run_untyped(&sql, SETTINGS_LIMITS), &stop).await.map(drop) }
    };
    let mut warnings = Vec::new();
    if unknown {
        warnings.push(Warning {
            code: WarningCode::SessionSettingsUnknown,
            object: None,
            message: "Some of the tab's settings could not be read; the query ran again without them.".into(),
        });
    }
    let set = |name: String, value: String| {
        let conn = Arc::clone(&conn);
        let stop = Arc::clone(&stop);
        async move { stoppable(conn.canceller(), conn.set_setting(&name, &value), &stop).await }
    };
    for (step, name) in copy {
        let sent = match step {
            SessionStep::Sql(sql) => send(sql).await,
            SessionStep::Setting { name, value } => set(name, value).await,
        };
        match sent {
            Ok(()) => {}
            Err(e) if name.starts_with('@') => return Err(db_failed(&e)),
            Err(DbError::Cancelled) => return Err(cancelled()),
            Err(e) => warnings.push(Warning {
                code: WarningCode::SettingNotCopied,
                message: format!("The setting {name} was not copied: {e}"),
                object: Some(name),
            }),
        }
    }
    if let Some(database) = &job.database
        && let Ok(Some(sql)) = d.use_database(database)
    {
        send(sql).await.map_err(|e| db_failed(&e))?;
    }
    // The server is the second line of defence: a write in the statement is refused.
    if !(d == dbee_sql::Dialect::Sqlite && job.read_only) {
        send(dbee_sql::rerun::begin_read_only(d).to_owned()).await.map_err(|e| db_failed(&e))?;
    }
    if stop.is_set() {
        return Err(cancelled());
    }
    // The re-run reads in the tab's session as copied: its SQL file says how to read the values.
    let read_in = match &format {
        Format::Sql { dialect, .. } => {
            let (head, warning) = rerun_head(&conn, *dialect, &stop).await?;
            warnings.extend(warning);
            if *dialect == dbee_sql::Dialect::MySql && !head.is_empty() {
                warnings.extend(twice_rerun(&conn, &job.timestamps, &stop).await?);
            }
            ReadIn::AsTheTab { head }
        }
        _ => ReadIn::Plainly,
    };
    let (part, written) =
        stream_into(&conn, &job.statement, part, format, &stop, progress, read_in).await.map_err(|e| refused_write(e, job.shown))?;
    drop(conn);
    let path = finish(part).await?;
    warnings.extend(renamed(&written));
    Ok(json!({ "path": path, "rows": written.rows, "bytes": written.bytes, "scope": "all", "warnings": warnings }))
}

/// A re-run's error, said in the user's terms when it is the read-only transaction refusing a
/// write (the statement wrote through a function): `rerunWrites`. Postgres says so with SQLSTATE
/// `25006`, MySQL and MariaDB with error 1792; the driver may have named it `readOnly` already.
fn refused_write(e: EngineError, shown: u64) -> EngineError {
    let server_code = e.data().get("serverCode").and_then(Json::as_str).map(str::to_owned);
    let refused = e.code() == "readOnly" || (e.code() == "server" && matches!(server_code.as_deref(), Some("25006" | "1792")));
    if !refused {
        // Any other refusal: the server's own words, in the user's terms around them.
        return match e {
            EngineError::Db { code: "server", message, data } => EngineError::Db {
                code: "server",
                message: format!("The query could not run again: {}. The {shown} rows shown can still be exported.", message.trim_end_matches('.')),
                data,
            },
            other => other,
        };
    }
    let message =
        format!("The statement tried to write, so dbee did not run it again. Nothing was written. The {shown} rows shown can still be exported.");
    TransferError::RerunWrites { shown }.into_error(message)
}

fn cancel(s: &mut Session, params: &Json) -> Result<Outcome, EngineError> {
    crate::transfers::cancel(s, params, true)
}

/// A re-run's failure, its data saying `rerun: true` (the rows shown can still be saved); a
/// cancel is not a failure and stays as it is.
fn from_rerun(e: EngineError) -> EngineError {
    match e {
        EngineError::Db { code, message, mut data } if code != "cancelled" => {
            match &mut data {
                Json::Object(m) => {
                    m.insert("rerun".into(), json!(true));
                }
                other => *other = json!({ "rerun": true }),
            }
            EngineError::Db { code, message, data }
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    /// Every failure of a re-run says it came from the re-run; a cancel does not.
    #[test]
    fn a_rerun_failure_says_rerun_in_its_data() {
        let server = DbError::Server(Box::new(dbee_driver::ServerError {
            code: "42P01".into(),
            code_label: None,
            message: "relation \"shop.gone\" does not exist".into(),
            detail: None,
            hint: None,
            position: None,
            meaning: None,
        }));
        for e in [
            refused_write(db_failed(&server), 7),
            TransferError::RerunWrites { shown: 7 }.into_error("wrote"),
            TransferError::RerunTemporaryTable { shown: 7, table: "t".into() }.into_error("temporary"),
            db_failed(&DbError::ConnectionLost),
        ] {
            let code = e.code();
            let e = from_rerun(e);
            assert_eq!((e.code(), &e.data()["rerun"]), (code, &json!(true)), "{e} {}", e.data());
        }
        let e = from_rerun(cancelled());
        assert_eq!((e.code(), e.data().get("rerun")), ("cancelled", None), "{}", e.data());
    }

    /// Only the read-only transaction's refusal reads as "the statement tried to write": any other
    /// server error of a re-run keeps the server's words and code.
    #[test]
    fn a_rerun_failing_on_the_server_keeps_its_words_and_code() {
        let server = |code: &str, message: &str| {
            DbError::Server(Box::new(dbee_driver::ServerError {
                code: code.into(),
                code_label: None,
                message: message.into(),
                detail: None,
                hint: None,
                position: None,
                meaning: None,
            }))
        };
        for (code, message) in [
            ("42P01", "relation \"shop.gone\" does not exist"),
            ("22012", "division by zero"),
            ("1146", "Table 'shop.gone' doesn't exist"),
            ("1365", "Division by 0"),
        ] {
            let e = refused_write(db_failed(&server(code, message)), 7);
            assert_eq!(e.code(), "server", "{code}");
            assert_eq!(e.data().get("serverCode").and_then(Json::as_str), Some(code));
            assert!(e.to_string().contains(message), "{code}: {e}");
            // In the user's terms around the server's words: what did not happen, what still can.
            assert!(e.to_string().starts_with("The query could not run again: "), "{code}: {e}");
            assert!(e.to_string().ends_with("The 7 rows shown can still be exported."), "{code}: {e}");
        }
        for e in [
            db_failed(&server("25006", "cannot execute INSERT in a read-only transaction")),
            db_failed(&server("1792", "Cannot execute statement in a READ ONLY transaction.")),
            db_failed(&DbError::ReadOnly { message: "read-only".into() }),
        ] {
            let e = refused_write(e, 7);
            assert_eq!(e.code(), "rerunWrites");
            assert!(e.to_string().contains("The 7 rows shown can still be exported"), "{e}");
        }
    }

    /// The MySQL re-run's copy of a session, from rows as a server with the performance schema
    /// lists a thread's variables that differ from the global ones.
    #[test]
    fn the_mysql_rerun_never_copies_encoding_settings() {
        let row = |n: &str, v: Option<&str>| vec![Some(n.to_owned()), v.map(str::to_owned)];
        let rows = vec![
            row("character_set_client", Some("latin1")),
            row("character_set_connection", Some("latin1")),
            row("character_set_results", Some("latin1")),
            row("CHARACTER_SET_DATABASE", Some("latin1")),
            row("character_set_filesystem", Some("binary")),
            row("collation_connection", Some("latin1_swedish_ci")),
            row("Collation_Database", Some("latin1_swedish_ci")),
            row("autocommit", Some("OFF")),
            row("session_track_schema", Some("OFF")),
            row("transaction_read_only", Some("ON")),
            row("sql_mode", Some("ANSI_QUOTES,NO_BACKSLASH_ESCAPES")),
            row("time_zone", Some("+02:00")),
            row("max_join_size", Some("1000")),
            row("lc_time_names", Some("it'IT\\")),
            row("sql_select_limit", None),
            row("x; DROP TABLE t", Some("1")),
            row("", Some("1")),
            vec![Some("only_a_name".to_owned())],
        ];
        let steps = mysql_steps(&rows, dbee_sql::Dialect::MySql).unwrap();
        let sql: Vec<String> = steps
            .iter()
            .map(|(step, _)| match step {
                SessionStep::Sql(sql) => sql.clone(),
                SessionStep::Setting { name, .. } => panic!("a Postgres step: {name}"),
            })
            .collect();
        assert_eq!(
            sql,
            [
                "SET SESSION sql_mode = 'ANSI_QUOTES,NO_BACKSLASH_ESCAPES'",
                "SET SESSION time_zone = '+02:00'",
                "SET SESSION max_join_size = 1000",
                "SET SESSION lc_time_names = _utf8mb4 X'69742749545C'",
            ]
        );
        let names: Vec<&str> = steps.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(names, ["sql_mode", "time_zone", "max_join_size", "lc_time_names"]);
    }

    use std::time::{Duration, Instant};

    /// The names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// A file system without links whose copy stops part way: the half copy kept aside goes, and
    /// the export fails before it replaces anything.
    #[test]
    fn a_partial_copy_kept_aside_is_removed() {
        let home = dbee_testkit::temp_home(None, None);
        let path = home.home.join("a.csv");
        std::fs::write(&path, "the user's\n").unwrap();
        let ops = FileOps {
            link: |_, _| Err(std::io::Error::other("no links here")),
            copy: |_, to| {
                std::fs::write(to, "the u")?;
                Err(std::io::Error::other("the disk is full"))
            },
            ..FileOps::default()
        };
        let mut asides = Asides { kept: Vec::new(), ops };
        assert!(asides.keep(&path).is_err());
        let left: Vec<String> = names(&home.home).into_iter().filter(|n| n.contains("dbee-old")).collect();
        assert_eq!(left, Vec::<String>::new(), "no half copy left");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "the user's\n");
    }

    /// A file that appears at the kept-aside name between the check and the link is never
    /// replaced, also where the file system has no links and the file is copied: the file is kept
    /// under the next name.
    #[test]
    fn a_file_appearing_at_the_kept_name_is_never_replaced() {
        let home = dbee_testkit::temp_home(None, None);
        let path = home.home.join("a.csv");
        std::fs::write(&path, "the user's\n").unwrap();
        let ops = FileOps {
            link: |_, to| {
                // Once, at the first kept name, after the check found it free.
                if to.to_string_lossy().ends_with("a.csv.dbee-old") {
                    std::fs::write(to, "appeared meanwhile\n")?;
                }
                Err(std::io::Error::other("no links here"))
            },
            ..FileOps::default()
        };
        let mut asides = Asides { kept: Vec::new(), ops };
        asides.keep(&path).unwrap();
        assert_eq!(std::fs::read_to_string(home.home.join("a.csv.dbee-old")).unwrap(), "appeared meanwhile\n");
        assert_eq!(std::fs::read_to_string(home.home.join("a.csv.1.dbee-old")).unwrap(), "the user's\n");
    }

    /// A file is kept aside beside itself, under its own name and `.dbee-old`, numbered when that
    /// is taken, and cut to fit a file name, also when the name is not UTF-8.
    #[test]
    fn aside_names_sit_beside_the_file() {
        let name = |p: PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(aside_path(Path::new("/d/a-b.csv"), 0), PathBuf::from("/d/a-b.csv.dbee-old"));
        assert_eq!(aside_path(Path::new("/d/a-b.csv"), 2), PathBuf::from("/d/a-b.csv.2.dbee-old"));
        let long = format!("/d/{}", "é".repeat(200));
        let cut = name(aside_path(Path::new(&long), 12));
        assert!(cut.len() <= NAME_BYTES && cut.ends_with(".12.dbee-old") && cut.starts_with("éé"), "{cut}");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::{OsStrExt, OsStringExt};
            let odd = std::ffi::OsString::from_vec(vec![b'a', 0xff, b'.', b'c']);
            let aside = aside_path(&Path::new("/d").join(&odd), 0);
            assert_eq!(aside.file_name().unwrap().as_bytes(), b"a\xff.c.dbee-old");
        }
        let home = dbee_testkit::temp_home(None, None);
        let path = home.home.join("a.csv");
        std::fs::write(&path, "the user's\n").unwrap();
        std::fs::write(home.home.join("a.csv.dbee-old"), "an older one\n").unwrap();
        let mut asides = Asides::default();
        asides.keep(&path).unwrap();
        assert!(asides.has(&path));
        assert_eq!(std::fs::read_to_string(home.home.join("a.csv.1.dbee-old")).unwrap(), "the user's\n");
        assert_eq!(std::fs::read_to_string(home.home.join("a.csv.dbee-old")).unwrap(), "an older one\n");
        // Not replaced yet: the kept name goes, the file stays.
        assert_eq!(asides.restore(), Vec::new());
        let left: Vec<String> = names(&home.home).into_iter().filter(|n| n.starts_with("a.csv")).collect();
        assert_eq!(left, vec!["a.csv".to_owned(), "a.csv.dbee-old".to_owned()]);
    }

    /// A file kept aside that cannot be put back: the error names where it is.
    #[test]
    fn a_failed_put_back_names_where_the_file_is_kept() {
        let home = dbee_testkit::temp_home(None, None);
        let path = home.home.join("a.csv");
        std::fs::write(&path, "the user's\n").unwrap();
        let ops = FileOps { rename: |_, _| Err(std::io::Error::other("refused")), ..FileOps::default() };
        let mut asides = Asides { kept: Vec::new(), ops };
        asides.keep(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let left = asides.restore();
        let aside = home.home.join(names(&home.home).into_iter().find(|n| n.ends_with(".dbee-old")).unwrap());
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), "the user's\n");
        let e = with_kept_aside(file_failed(&path, "it failed"), left);
        let EngineError::Db { message, data, .. } = &e else { panic!("{e:?}") };
        let aside_name = aside.file_name().unwrap().to_string_lossy().into_owned();
        assert!(message.contains(&aside_name), "{message}");
        assert_eq!(data["keptAside"], json!([{ "path": path, "keptAs": aside }]), "{data}");
    }

    use dbee_core::{Catalog, RelKind, SchemaInfo, TableInfo};

    use super::*;
    use crate::transfers::{Transfer, TransferKind};
    use crate::{ConnectionId, SessionOptions};

    /// A session with two connections on stand-in servers (no network), each with `shop.orders`:
    /// their ids, the second active. Only a session with more than one connection can name a
    /// connection that is not the active one.
    fn two_connections() -> (Session, ConnectionId, ConnectionId) {
        let options = SessionOptions {
            config_dir: None,
            secrets: Some(Arc::new(dbee_config::MemoryStore::default())),
            ssh: dbee_ssh::SshEnv::default(),
            notify: None,
            allowed_targets: None,
            allowed_dirs: None,
            drivers: dbee_driver::Drivers::default(),
            updates: None,
        };
        let mut s = Session::new(options).unwrap();
        for _ in 0..2 {
            let orders = TableInfo {
                table: TableRef { schema: "shop".into(), name: "orders".into() },
                kind: RelKind::Table,
                columns: Vec::new(),
                primary_key: Vec::new(),
                unique_keys: Vec::new(),
                foreign_keys: Vec::new(),
                estimated_rows: None,
                no_edit_reason: None,
            };
            let catalog = Catalog { schemas: vec![SchemaInfo { name: "shop".into(), system: false, tables: vec![orders] }], default_schema: None };
            let conn: Arc<dyn dbee_driver::Connection> = Arc::new(crate::turns::tests::Quick::default());
            let c = crate::Connected {
                id: s.state.take_connection_id(),
                config: dbee_config::ConnectionConfig { database: "shop".into(), ..Default::default() },
                info: conn.info().clone(),
                dialect: dbee_sql::Dialect::Postgres,
                catalog: Arc::new(catalog),
                lost: false,
                browse: crate::turns::InTurn::new(conn),
                query: None,
                query_database: crate::state::CurrentDatabase::default(),
                query_run: None,
                session_moves: 0,
                transaction: None,
                tunnel: None,
                credentials: Default::default(),
                apply_gate: None,
                replacing: None,
            };
            s.state.connections.push(c);
        }
        s.state.screen = crate::Screen::Workspace;
        let (a, b) = (s.state.connections[0].id, s.state.connections[1].id);
        (s, a, b)
    }

    /// The `connection` param naming a connection that is not the active one,
    /// while an export runs on it, is refused though the active connection is free (`enabled`
    /// looks at the active one only).
    #[test]
    fn a_second_export_on_a_named_busy_connection_is_refused() {
        let (mut s, busy, active) = two_connections();
        assert_eq!(s.state.connection(Which::Active).map(|c| c.id), Some(active));
        s.state.transfers.push(Transfer {
            job: crate::JobId(77),
            kind: TransferKind::Export,
            connection: busy,
            from: crate::transfers::TransferFrom::Schema("shop".into()),
            file: None,
            started: Instant::now(),
            stop: Arc::default(),
            progress: Arc::default(),
        });
        assert_eq!(s.enabled("table.export"), Ok(()));
        let folder = std::env::temp_dir().join(format!("dbee-busy-{}", std::process::id()));
        let why = crate::transfers::EXPORT_RUNNING;
        let e = s.execute("table.export", json!({ "connection": busy.0, "schema": "shop", "table": "orders", "path": folder.join("a.csv") }));
        assert_eq!(e.unwrap_err(), EngineError::Disabled { id: "table.export".into(), why: why.into() });
        let e = s.execute("schema.exportTables", json!({ "connection": busy.0, "schema": "shop", "tables": ["orders"], "folder": folder }));
        assert_eq!(e.unwrap_err(), EngineError::Disabled { id: "schema.exportTables".into(), why: why.into() });
        assert!(!folder.exists());
    }

    /// A folder the export made, into which something else put a file meanwhile: an unfinished
    /// export removes only its own part files, and leaves the folder and that file.
    #[test]
    fn an_unfinished_export_leaves_a_made_folder_holding_another_file() {
        let folder = std::env::temp_dir().join(format!("dbee-made-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&folder).unwrap();
        let theirs = folder.join("notes.txt");
        std::fs::write(&theirs, "keep me").unwrap();
        let ours = folder.join(format!(".dbee-{}-1{}", std::process::id(), dbee_driver::files::PART_SUFFIX));
        std::fs::write(&ours, "part").unwrap();
        drop(MadeFolder(Some(folder.clone())));
        assert!(!ours.exists(), "its own part file goes");
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "keep me", "the other file stays, and its folder");
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// Closing one connection stops its own transfer and leaves another connection's running.
    #[test]
    fn closing_one_connection_leaves_another_connections_transfer_running() {
        let (mut s, a, b) = two_connections();
        let start = |s: &mut Session, connection: ConnectionId| {
            let stop = Arc::new(Stop::default());
            let started = Started {
                kind: TransferKind::Export,
                connection,
                from: crate::transfers::TransferFrom::Schema("shop".into()),
                file: None,
                stop: Arc::clone(&stop),
                progress: Arc::default(),
            };
            crate::transfers::start(s, "schema.exportTables", started, |_| std::future::pending::<Result<Json, EngineError>>(), |_| {});
            stop
        };
        let (stop_a, stop_b) = (start(&mut s, a), start(&mut s, b));
        s.run_blocking("connection.close", json!({ "connection": a.0, "force": true }), Duration::from_secs(10)).unwrap();
        assert!(stop_a.is_set(), "the closed connection's transfer is stopped");
        assert!(!stop_b.is_set(), "the other connection's transfer runs on");
        assert_eq!(s.state.transfers.iter().map(|t| t.connection).collect::<Vec<_>>(), [b]);
    }

    /// A table tab's rows are its own connection's: `table.export` from the tab, naming another
    /// connection, is refused before anything is written.
    #[test]
    fn table_export_from_a_tab_refuses_another_connection() {
        let (mut s, other, active) = two_connections();
        let tab = s.state.take_tab_id();
        let t = crate::state::TableTab::new(
            tab,
            active,
            TableRef { schema: "shop".into(), name: "orders".into() },
            vec![],
            crate::state::PageView::default(),
        );
        s.state.tabs.push(Tab::Table(t));
        s.state.active = Some(tab);
        let folder = std::env::temp_dir().join(format!("dbee-other-{}", std::process::id()));
        let e = s.execute("table.export", json!({ "connection": other.0, "path": folder.join("a.csv") })).unwrap_err();
        assert_eq!(e.code(), "badParams", "{e}");
        assert!(!folder.exists());
    }

    /// The characters Windows refuses in a file name are encoded on every system.
    #[test]
    fn windows_refused_characters_are_encoded_everywhere() {
        assert_eq!(file_name_part("odd \"Name\" <a>:b|c?d*e"), "odd %22Name%22 %3Ca%3E%3Ab%7Cc%3Fd%2Ae");
        assert_eq!(file_name_part("é-ok.x"), "é-ok.x");
    }

    fn name(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn export_tables_names_stay_in_the_folder() {
        let folder = Path::new("/tmp/out");
        for table in ["../up", "a/b", "a\\b", "..", ".", "nul\0byte", "line\nbreak", "/abs", "%2F", "C:x"] {
            let path = table_file(folder, "s", table, "csv").unwrap();
            assert_eq!(path.parent(), Some(folder), "{table:?}");
            assert_eq!(path.components().count(), folder.components().count() + 1, "{table:?}");
        }
        assert_ne!(table_file(folder, "s", "a/b", "csv").unwrap(), table_file(folder, "s", "a%2Fb", "csv").unwrap());
        assert_eq!(table_file(folder, "s", "", "csv").unwrap_err().code(), "badParams");
        assert_eq!(table_file(folder, "", "t", "csv").unwrap_err().code(), "badParams");
        // `a.b` + `c` and `a` + `b.c` are one file; across two exports into one folder the overwrite
        // question asks (PartFile), and one export has one schema, so they never meet in it.
        assert_eq!(table_file(folder, "a.b", "c", "csv").unwrap(), table_file(folder, "a", "b.c", "csv").unwrap());
    }

    /// Two tables whose names differ only in case are two files on a folder that ignores case
    /// (macOS, Windows): decided on every system alike, so the files are the same everywhere.
    #[test]
    fn export_tables_case_only_names_on_a_case_insensitive_folder() {
        let folder = Path::new("/tmp/out");
        let files = table_files(folder, "s", &["Orders", "orders", "ORDERS", "items"], "csv").unwrap();
        let folded: std::collections::HashSet<String> = files.iter().map(|p| name(p).to_lowercase()).collect();
        assert_eq!(folded.len(), 4, "{files:?}");
        assert_eq!(name(&files[3]), "s.items.csv", "a name nothing collides with is kept");
        // The same table gets the same name whatever the other tables' order.
        let again = table_files(folder, "s", &["items", "ORDERS", "orders", "Orders"], "csv").unwrap();
        assert_eq!((&again[3], &again[2], &again[1]), (&files[0], &files[1], &files[2]));
        assert!(files.iter().all(|p| name(p).ends_with(".csv")));
    }

    #[test]
    fn export_tables_long_name_is_shortened_uniquely() {
        let folder = Path::new("/tmp/out");
        let long = "é".repeat(200);
        let (a, b) = (format!("{long}a"), format!("{long}b"));
        let files = table_files(folder, "s", &[&a, &b, "short"], "jsonl").unwrap();
        for f in &files {
            assert!(name(f).len() <= 255, "{} bytes", name(f).len());
            assert!(name(f).ends_with(".jsonl"), "{}", name(f));
            assert_eq!(f.parent(), Some(folder));
        }
        assert_ne!(files[0], files[1]);
        assert_eq!(name(&files[2]), "s.short.jsonl");
        assert_eq!(table_files(folder, "s", &[&a], "jsonl").unwrap()[0], files[0], "the same name each time");
    }

    /// A schema named like a Windows device (`CON`, `nul`, `COM1`, …) would make the file a device
    /// there (`CON.orders.csv` is the console): its first letter is encoded, on every system.
    #[test]
    fn export_tables_device_names_are_not_devices() {
        let folder = Path::new("/tmp/out");
        for schema in ["CON", "nul", "Aux", "PRN", "com1", "LPT9", "con "] {
            let f = name(&table_file(folder, schema, "t", "csv").unwrap());
            let stem = f.split('.').next().unwrap().trim_end().to_ascii_uppercase();
            assert!(!["CON", "NUL", "AUX", "PRN", "COM1", "LPT9"].contains(&stem.as_str()), "{schema}: {f}");
            assert!(f.ends_with(".t.csv"), "{f}");
        }
        assert_eq!(name(&table_file(folder, "console", "t", "csv").unwrap()), "console.t.csv");
        assert_eq!(name(&table_file(folder, "s", "con", "csv").unwrap()), "s.con.csv", "only the name's start matters");
    }

    /// A several-table export into a folder it made, of one table, whose side connection `open`
    /// gives: the folder and the job.
    fn several_into_a_new_folder(name: &str) -> (PathBuf, SeveralTables, PartFile) {
        let folder = std::env::temp_dir().join(dbee_testkit::unique(name));
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("s.t.csv");
        let first = PartFile::create(&path, false, None).unwrap();
        let table = OneTable {
            table: TableRef { schema: "s".into(), name: "t".into() },
            path,
            sql: "select 1".into(),
            format: Format::Csv(CsvOptions::default()),
        };
        let job = SeveralTables {
            folder: folder.clone(),
            made: MadeFolder(Some(folder.clone())),
            force: false,
            there: Vec::new(),
            allowed: None,
            tables: vec![table],
        };
        (folder, job, first)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    /// The side connection cannot open: the export fails, and the folder it made goes with its
    /// first part file.
    #[test]
    fn an_unfinished_export_removes_the_empty_folder_it_made_on_failure() {
        let (folder, job, first) = several_into_a_new_folder("export_made_fail");
        let open = async { Err(crate::transfers::side::SideError::Failed(DbError::Other("no login".into()))) };
        let stop = Arc::new(Stop::default());
        let progress = Arc::new(Progress::new(None, None, Some(1)));
        let e = runtime().block_on(export_several(open, job, first, stop, progress)).unwrap_err();
        assert!(e.to_string().contains("no login"), "{e}");
        assert!(!folder.exists(), "left: {:?}", std::fs::read_dir(&folder).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>()));
    }

    /// dbee quits while the export runs: its job is dropped unfinished, and the folder it made
    /// goes with its part file.
    #[test]
    fn an_unfinished_export_removes_the_empty_folder_it_made_on_quit() {
        let (folder, job, first) = several_into_a_new_folder("export_made_quit");
        let open = std::future::pending();
        let stop = Arc::new(Stop::default());
        let progress = Arc::new(Progress::new(None, None, Some(1)));
        let run = export_several(open, job, first, stop, progress);
        let ended = runtime().block_on(async { tokio::time::timeout(Duration::from_millis(50), run).await });
        assert!(ended.is_err(), "still waiting for its connection when dropped");
        assert!(!folder.exists(), "left: {:?}", std::fs::read_dir(&folder).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>()));
    }

    /// Dropped before it ever ran (dbee quits right after the start): the same.
    #[test]
    fn an_export_dropped_before_it_ran_removes_the_folder_it_made() {
        let (folder, job, first) = several_into_a_new_folder("export_made_unrun");
        let open = std::future::pending();
        drop(export_several(open, job, first, Arc::new(Stop::default()), Arc::new(Progress::new(None, None, Some(1)))));
        assert!(!folder.exists());
    }
}
