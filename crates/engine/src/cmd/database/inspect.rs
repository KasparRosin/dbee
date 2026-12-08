//! `database.inspectFile`: what a dump file is, read in a job without running any of it
//! ([`dbee_dump::inspect`]), and whether it fits the connection: its engine, the server it came
//! from against this one, the client an import runs (`pg_restore`, `psql`, `mysql`, `mariadb`),
//! and the name NEW DATABASE proposes against the databases the server already has.

use std::path::PathBuf;
use std::sync::Arc;

use dbee_config::DbKind;
use dbee_driver::Purpose;
use dbee_dump::inspect::{self, Inspected, Kind};
use dbee_dump::tools::{ArchiveFormat, Need, ToolFamily, Version, search};

use super::{DumpKind, DumpSource, FileFacts, MadeBy, ObjectCounts, Versions, tools};
use crate::jobs::Stop;
use crate::transfers::side::open_side_connection;
use crate::transfers::{TransferError, Words};
use crate::{EngineError, Outcome, Session, Which};

/// The connection a file is inspected for, as the command saw it.
struct For {
    kind: DbKind,
    /// The server's major (Postgres) or `major.minor` (MySQL-family) version.
    server: Version,
    product: &'static str,
}

/// The product an engine's files and servers are named by.
pub(super) fn product(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Postgres => "PostgreSQL",
        DbKind::MySql => "MySQL",
        DbKind::MariaDb => "MariaDB",
        DbKind::Sqlite => "SQLite",
    }
}

/// The wire's kind of a file.
pub(super) fn dump_kind(kind: Kind) -> DumpKind {
    match kind {
        Kind::PgArchive => DumpKind::PgArchive,
        Kind::PgSql => DumpKind::PgSql,
        Kind::MysqlSql => DumpKind::MysqlSql,
        Kind::MariadbSql => DumpKind::MariadbSql,
        Kind::SqliteSql => DumpKind::SqliteSql,
        Kind::SqliteDatabase => DumpKind::SqliteDatabase,
        Kind::Sql => DumpKind::Sql,
    }
}

/// Whether a file of `kind` can go into a connection of `to`. SQL no known tool made goes into
/// any: the engine's own client (or SQLite) runs it as written into a new database.
pub(super) fn fits(kind: Kind, to: DbKind) -> bool {
    match kind {
        Kind::PgArchive | Kind::PgSql => to == DbKind::Postgres,
        Kind::MysqlSql | Kind::MariadbSql => matches!(to, DbKind::MySql | DbKind::MariaDb),
        Kind::SqliteSql | Kind::SqliteDatabase => to == DbKind::Sqlite,
        Kind::Sql => true,
    }
}

/// The engine whose connection a file of `kind` needs, as a product name.
fn engine_of(kind: Kind) -> &'static str {
    match kind {
        Kind::PgArchive | Kind::PgSql => "PostgreSQL",
        Kind::MysqlSql => "MySQL",
        Kind::MariadbSql => "MySQL or MariaDB",
        Kind::SqliteSql | Kind::SqliteDatabase => "SQLite",
        Kind::Sql => "SQL",
    }
}

/// The words of a file that cannot go into this connection.
pub(super) fn mismatch(kind: Kind, to: DbKind) -> (Words, Words) {
    let what = match kind {
        Kind::PgArchive => "a PostgreSQL archive".to_owned(),
        Kind::SqliteDatabase => "a SQLite database file".to_owned(),
        _ => format!("a {} dump", engine_of(kind)),
    };
    (
        Words::new("otherEngine", format!("This file is {what}; this connection is {}.", product(to))),
        Words::new("useOtherConnection", format!("Import it into a {} connection.", engine_of(kind))),
    )
}

/// Whether dbee's rows from `engine` (the engine its first line names) go into `to`.
fn rows_fit(engine: &str, to: DbKind) -> bool {
    match engine {
        "PostgreSQL" => to == DbKind::Postgres,
        "MySQL" => matches!(to, DbKind::MySql | DbKind::MariaDb),
        "SQLite" => to == DbKind::Sqlite,
        _ => true,
    }
}

/// Whether the file is SQL rows dbee wrote, and from which engine.
fn dbee_rows_of(read: &Inspected) -> Option<&'static str> {
    (read.kind == Kind::Sql && read.tool.as_ref().is_some_and(|(t, _)| t == "dbee")).then_some(read.engine).flatten()
}

/// The tool that made the file, as the inspection read it (empty when none is known).
pub(super) fn made_by(facts: &Inspected) -> MadeBy {
    facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default()
}

/// `dumpIncomplete`: the file has no end mark.
pub(super) fn dump_incomplete(facts: &Inspected) -> EngineError {
    super::DatabaseError::DumpIncomplete { made_by: made_by(facts) }
        .into_error("The file ends early: it has no end mark, so it was cut; nothing was imported.")
}

/// `dumpMismatch`: a file of `kind`, a dump of another engine than `to`'s, cannot be imported
/// into `to`.
pub(super) fn not_for(kind: Kind, to: DbKind) -> EngineError {
    let (why, _) = mismatch(kind, to);
    let connection_kind = match to {
        DbKind::Postgres => "postgres",
        DbKind::MySql => "mysql",
        DbKind::MariaDb => "mariadb",
        DbKind::Sqlite => "sqlite",
    };
    super::DatabaseError::DumpMismatch { file_kind: dump_kind(kind), connection_kind: connection_kind.into() }.into_error(why.message)
}

/// The facts as the command answers them.
fn facts_of(read: &Inspected, size: u64, to: Option<&For>, tool: Option<super::ToolState>, suggested: Option<String>) -> FileFacts {
    // dbee's rows make no table: they go into no new database (`rowsOnly`), and the words name
    // the engine they came from when it is not this connection's.
    let rows = dbee_rows_of(read);
    // A file whose head names a database of its own goes there, not into a new MySQL or MariaDB
    // database.
    let named = to.filter(|t| matches!(t.kind, DbKind::MySql | DbKind::MariaDb) && fits(read.kind, t.kind)).and(read.names_database.as_ref());
    // What SQLite's import refuses of a file whatever it holds, said before anything else.
    let refused = to
        .filter(|t| t.kind == DbKind::Sqlite)
        .and_then(|_| super::sqlite_import::refused(read.compressed, read.kind == Kind::SqliteDatabase, size));
    let fit = !read.empty && refused.is_none() && to.is_none_or(|t| fits(read.kind, t.kind) && rows.is_none()) && named.is_none();
    let (why, what_to_do) = match (to, rows) {
        _ if refused.is_some() => refused.unzip(),
        _ if read.empty => {
            let (why, what) = super::import::empty_words();
            (Some(why), Some(what))
        }
        (Some(t), Some(engine)) if !rows_fit(engine, t.kind) => (
            Some(Words::new("otherEngine", format!("This file holds rows dbee exported from {engine}; this connection is {}.", product(t.kind)))),
            Some(Words::new("useOtherConnection", format!("Run it in a query tab of a {engine} connection."))),
        ),
        (Some(_), Some(_)) => {
            let (why, what) = super::import::rows_only_words(read);
            (Some(why), Some(what))
        }
        (Some(_), None) if named.is_some() => named.map(super::import::names_database_words).unzip(),
        (Some(t), None) if !fits(read.kind, t.kind) => {
            let (why, what) = mismatch(read.kind, t.kind);
            (Some(why), Some(what))
        }
        _ => (None, None),
    };
    let older_target = match (to, read.server_major(), read.engine) {
        (Some(t), Some(file), Some(engine)) if fit && t.kind == DbKind::Postgres && file > t.server.major => Some(Versions {
            file: format!("{engine} {}", read.server_version.clone().unwrap_or_default()),
            server: format!("{} {}", t.product, t.server.major),
        }),
        _ => None,
    };
    FileFacts {
        kind: dump_kind(read.kind),
        compressed: read.compressed,
        source: read.engine.map(|engine| DumpSource { engine: engine.into(), version: read.server_version.clone(), database: read.database.clone() }),
        made_by: read.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }),
        made: read.made.clone(),
        archive_format: read.archive_format.map(|f| format!("{}.{}", f.major, f.minor)),
        complete: read.complete,
        tables: read
            .tables
            .as_ref()
            .map(|t| t.iter().map(|(schema, name)| dbee_core::TableRef { schema: schema.clone(), name: name.clone() }).collect()),
        objects: read.counts.map(|c| ObjectCounts { tables: c.tables, views: c.views, routines: c.routines, triggers: c.triggers, events: 0 }),
        fits: fit,
        why,
        what_to_do,
        tool,
        older_target,
        suggested_name: suggested,
    }
}

/// `ask` (a connection's export search) as the search for the client an import of `read` runs:
/// `pg_restore` and the `psql` beside it for a PostgreSQL archive (the set that reads its format
/// and has a `psql` that may run its script), `psql` for a plain
/// PostgreSQL dump, the connection's family's client for a MySQL or MariaDB dump, and the
/// connection's client for SQL no known tool made; `None` for dbee's rows, for a file of
/// another engine, and on MySQL and MariaDB for a file whose head names a database of its own,
/// which no client of this connection imports.
pub(super) fn import_ask(mut ask: tools::Ask, read: &Inspected) -> Option<tools::Ask> {
    let postgres = ask.family == ToolFamily::Postgres;
    ask.need = match read.kind {
        Kind::PgArchive if postgres => Need::PgImport { archive: read.archive_format.unwrap_or(ArchiveFormat { major: 1, minor: 16 }) },
        _ if read.data_only || read.empty || (!postgres && read.names_database.is_some()) => return None,
        Kind::PgSql | Kind::Sql if postgres => ask.need.plain_import(),
        Kind::MysqlSql | Kind::MariadbSql | Kind::Sql if !postgres => ask.need.plain_import(),
        _ => return None,
    };
    Some(ask)
}

/// The tools an archive's import runs, as its tool state and its answer name them.
pub(super) const RESTORE_AND_PSQL: &str = "pg_restore and psql";

/// `state` as an archive's import names its tools: a PostgreSQL set is found by its `pg_dump`,
/// and the import runs the set's `pg_restore` and the `psql` beside it (the chosen tool, named
/// [`RESTORE_AND_PSQL`], with `pg_restore`'s path).
pub(super) fn restore_named(state: &mut super::ToolState) {
    let restore = |path: &str| path.strip_suffix("pg_dump").map_or_else(|| path.to_owned(), |dir| format!("{dir}pg_restore"));
    if let Some(c) = state.chosen.as_mut() {
        c.tool = RESTORE_AND_PSQL.into();
        c.path = restore(&c.path);
    }
    for f in &mut state.found {
        f.tool = "pg_restore".into();
        f.path = restore(&f.path);
    }
}

/// The longest database name of an engine, in bytes (MySQL counts 64 characters; bytes are the
/// safe side).
fn name_bytes(kind: DbKind) -> usize {
    match kind {
        DbKind::Postgres => inspect::PG_NAME_BYTES,
        DbKind::MySql | DbKind::MariaDb => 64,
        DbKind::Sqlite => 200,
    }
}

/// `{path, connection?}` → a job answering the file's [`FileFacts`].
pub(super) fn inspect_file(s: &mut Session, params: &crate::Json) -> Result<Outcome, EngineError> {
    let id = super::connection_param(s, params)?;
    let path = super::needed_path(s, params, "path")?;
    let tables = super::tables_param(params, "tables")?;
    let to = id.and_then(|id| s.state.connection(Which::Id(id))).map(|c| For {
        kind: c.config.kind,
        server: super::export::server_version(c),
        product: product(c.config.kind),
    });
    // The names the server has, for NEW DATABASE's proposal: read on a connection of its own.
    let lister = match (id, &to) {
        (Some(id), Some(t)) if t.kind != DbKind::Sqlite => open_side_connection(s, id, Purpose::Browse, Arc::new(Stop::default())).ok(),
        _ => None,
    };
    // The search for the client an import runs: none for SQLite, which needs no tool.
    let ask = id.and_then(|id| tools::export_ask(s, id, false));
    let job = s.spawn_job("database.inspectFile", async move {
        let file = path.clone();
        let read = tokio::task::spawn_blocking(move || inspect::inspect(&file)).await;
        let read = match read {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        };
        let r = match read {
            // Tables picked from an archive: why they cannot be picked, as the import answers it.
            Ok(read) => match &tables {
                Some(t) => match super::import::pick(&path, read.kind, t).await {
                    Ok(_) => Ok(finish(read, to, lister, ask, &path).await),
                    Err(e) => Err(e),
                },
                None => Ok(finish(read, to, lister, ask, &path).await),
            },
            Err(os) => Err(read_failed(path, os)),
        };
        let apply: crate::Apply = Box::new(move |_: &mut Session| {
            let facts = r?;
            serde_json::to_value(&facts).map_err(|e| EngineError::Internal { id: "database.inspectFile".into(), msg: e.to_string() })
        });
        apply
    });
    Ok(Outcome::Started(job))
}

/// What `read` reads of the file at `path`, on a blocking thread; [`read_failed`] when it (or
/// the thread) fails.
pub(super) async fn read_file<T: Send + 'static>(
    path: &std::path::Path,
    read: impl FnOnce(&std::path::Path) -> Result<T, String> + Send + 'static,
) -> Result<T, EngineError> {
    let file = path.to_owned();
    let r = match tokio::task::spawn_blocking(move || read(file.as_path())).await {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    r.map_err(|os| read_failed(path.to_owned(), os))
}

/// `file`: the dump file could not be read, as the system said.
pub(super) fn read_failed(path: PathBuf, os: String) -> EngineError {
    let message = format!("dbee can't read {}: {os}.", path.display());
    TransferError::File { path, os }.into_error(message)
}

async fn finish(
    read: Inspected,
    to: Option<For>,
    lister: Option<impl std::future::Future<Output = Result<Arc<dyn dbee_driver::Connection>, crate::transfers::side::SideError>> + Send>,
    ask: Option<tools::Ask>,
    path: &std::path::Path,
) -> FileFacts {
    let conn = match lister {
        Some(open) => open.await.ok(),
        None => None,
    };
    let taken = match &conn {
        Some(conn) => conn.list_databases().await.unwrap_or_default(),
        None => Vec::new(),
    };
    let tool = match ask.and_then(|ask| import_ask(ask, &read)) {
        Some(ask) => tokio::task::spawn_blocking(move || {
            let found = search(&ask.env, ask.family);
            let mut state = tools::look(&found, &ask).state;
            state.formats = Vec::new();
            if matches!(ask.need, Need::PgImport { .. }) {
                restore_named(&mut state);
            }
            state
        })
        .await
        .ok(),
        None => None,
    };
    let stem = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let max = to.as_ref().map_or(inspect::PG_NAME_BYTES, |t| name_bytes(t.kind));
    let suggested = inspect::suggested_name(read.database.as_deref(), read.made.as_deref(), stem.as_deref(), &taken, max);
    let size = std::fs::metadata(path).map_or(0, |m| m.len());
    facts_of(&read, size, to.as_ref(), tool, Some(suggested))
}
