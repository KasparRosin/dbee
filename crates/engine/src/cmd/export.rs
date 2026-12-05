//! Export of a table, several tables or a query result to CSV, JSON, JSON Lines or SQL INSERTs
//! (arch §3, contract §1): `table.export`, `schema.exportTables`, `query.export`, and
//! `export.cancel`, which also stops a `database.export`.
//!
//! Each runs on a connection of its own, one transfer per connection at a time
//! ([`crate::transfers`]); a read-only connection may export. `dialog: true` (menu-style
//! invocation) checks the target, pushes `UiRequest::Dialog` with what the dialog shows and does
//! nothing else. The skeleton (M4.1) parses every param and answers the rest
//! [`super::COMES_LATER`]; the export itself comes with M4.6, M4.9 and M4.10.

use std::path::{Component, Path, PathBuf};

use dbee_config::settings::{ExportOptions, Folder, load_export_options, load_folder};
use dbee_core::TableRef;
use serde_json::json;

use super::query::NO_RESULT;
use super::table::NO_TABLE_TAB;
use super::{CommandSpec, NO_QUERY_TAB, bad, comes_later, connected, dialog_param, disabled, needed_connection, needed_path, needs_db, p};
use crate::{EngineError, Json, Outcome, Session, Tab, TabId, UiRequest, Which};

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
            "staged": tab.is_some_and(|t| t.has_staged_edits()),
            "suggested": Json::Null,
            "folder": load_folder(s.config_dir.as_deref(), Folder::Export),
            "options": options_json(s),
        });
        return open_dialog(s, "export", data);
    }
    file_params(params)?;
    p::opt_str(params, "sqlTable")?;
    needed_path(s, params, "path")?;
    Err(comes_later())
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
