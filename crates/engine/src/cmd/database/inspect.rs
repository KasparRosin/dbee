//! `database.inspectFile`: what a dump file is, read in a job without running any of it
//! ([`dbee_dump::inspect`]), and whether it fits the connection: its engine, the server it came
//! from against this one, the `pg_restore` a PostgreSQL archive needs, and the name NEW DATABASE
//! proposes against the databases the server already has. A file of rows inspected for an open
//! PostgreSQL database also says what a replace with it would empty, and the user's triggers,
//! rules and row-security policies on those tables ([`Replaces`]).

use std::path::PathBuf;
use std::sync::Arc;

use dbee_config::DbKind;
use dbee_driver::{Connection, Purpose, QUERY_LIMITS};
use dbee_dump::inspect::{self, Inspected, Kind};
use dbee_dump::tools::{ArchiveFormat, Need, Version, search};

use super::{DumpKind, DumpSource, FileFacts, MadeBy, ObjectCounts, OnTable, REPLACES_LISTED, Replaces, Versions, tools};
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
        Kind::Sql => DumpKind::Sql,
    }
}

/// Whether a file of `kind` can go into a connection of `to`; unknown SQL is tried anywhere (the
/// allowlist of the connection's engine judges each statement).
pub(super) fn fits(kind: Kind, to: DbKind) -> bool {
    match kind {
        Kind::PgArchive | Kind::PgSql => to == DbKind::Postgres,
        Kind::MysqlSql | Kind::MariadbSql => matches!(to, DbKind::MySql | DbKind::MariaDb),
        Kind::SqliteSql => to == DbKind::Sqlite,
        Kind::Sql => true,
    }
}

/// The engine whose connection a file of `kind` needs, as a product name.
fn engine_of(kind: Kind) -> &'static str {
    match kind {
        Kind::PgArchive | Kind::PgSql => "PostgreSQL",
        Kind::MysqlSql => "MySQL",
        Kind::MariadbSql => "MySQL or MariaDB",
        Kind::SqliteSql => "SQLite",
        Kind::Sql => "SQL",
    }
}

/// The words of a file that cannot go into this connection.
pub(super) fn mismatch(kind: Kind, to: DbKind) -> (Words, Words) {
    let what = if kind == Kind::PgArchive { "a PostgreSQL archive".to_owned() } else { format!("a {} dump", engine_of(kind)) };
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

/// Why a file of `kind`, which is not a dump of `to`'s engine, cannot be imported into `to`: SQL
/// no known tool made (`unknownMaker`) or a dump of another engine (`dumpMismatch`).
pub(super) fn not_for(kind: Kind, to: DbKind) -> EngineError {
    if kind == Kind::Sql {
        let (why, what) = unknown_maker(to);
        return super::DatabaseError::DumpRefused { why, object: None, statement: None, line: None, what_to_do: what }
            .into_error("No known tool made this file; nothing was imported.");
    }
    let (why, _) = mismatch(kind, to);
    let connection_kind = match to {
        DbKind::Postgres => "postgres",
        DbKind::MySql => "mysql",
        DbKind::MariaDb => "mariadb",
        DbKind::Sqlite => "sqlite",
    };
    super::DatabaseError::DumpMismatch { file_kind: dump_kind(kind), connection_kind: connection_kind.into() }.into_error(why.message)
}

/// Why an import into `to` refuses a file of SQL no known tool made, and what to do, in the
/// words the import answers with.
pub(super) fn unknown_maker(to: DbKind) -> (Words, Words) {
    let why = Words::new("unknownMaker", "No known tool made this file, so dbee cannot tell whether it is complete.");
    let tools = match to {
        DbKind::Postgres => "pg_dump or dbee, as plain SQL or an archive",
        DbKind::MySql | DbKind::MariaDb => "mysqldump, mariadb-dump or dbee",
        DbKind::Sqlite => "dbee or the sqlite3 shell's .dump",
    };
    (why, Words::new("useDumpTool", format!("Export the database again with {tools}.")))
}

/// The facts as the command answers them.
fn facts_of(read: &Inspected, to: Option<&For>, tool: Option<super::ToolState>, suggested: Option<String>) -> FileFacts {
    let rows = dbee_rows_of(read);
    // MySQL, MariaDB and SQLite import only a dump a known tool made: a file of other SQL (or
    // none at all) is refused there, in these words.
    let refused = to
        .filter(|t| read.kind == Kind::Sql && t.kind != DbKind::Postgres)
        .map(|t| if read.data_only { super::import::rows_only_words(read) } else { unknown_maker(t.kind) });
    let fit = refused.is_none() && to.is_none_or(|t| fits(read.kind, t.kind) && rows.is_none_or(|e| rows_fit(e, t.kind)));
    let (why, what_to_do) = match (to, rows, refused) {
        (_, _, Some((why, what))) => (Some(why), Some(what)),
        (Some(t), Some(engine), None) if !fit => (
            Some(Words::new("otherEngine", format!("This file holds rows dbee exported from {engine}; this connection is {}.", product(t.kind)))),
            Some(Words::new("useOtherConnection", format!("Import it into a {engine} connection."))),
        ),
        (Some(t), None, None) if !fit => {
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
        has_drops: read.has_drops,
        has_owners: read.has_owners,
        data_only: read.data_only,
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
        replaces: None,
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
    let schema = crate::cmd::p::opt_str(params, "schema")?.map(str::to_owned);
    let tables = super::tables_param(params, "tables")?;
    #[cfg(feature = "fakes")]
    if s.fakes.is_some() {
        return Err(super::comes_later());
    }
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
    let ask = match (id, &to) {
        (Some(id), Some(t)) if t.kind == DbKind::Postgres => tools::export_ask(s, id, false),
        _ => None,
    };
    let run_base = s.allowed_dirs.as_ref().and_then(|d| d.first().cloned()).unwrap_or_else(std::env::temp_dir);
    // An open SQLite database: what a replace with a SQLite dump would do to it.
    let sqlite = match (id, &to) {
        (Some(id), Some(t)) if t.kind == DbKind::Sqlite => {
            let file = s.state.connection(Which::Id(id)).and_then(|c| c.config.file.clone());
            let driver = crate::cmd::connection::driver_for(&s.drivers, DbKind::Sqlite).ok();
            file.zip(driver).map(|(file, driver)| (driver, file, s.allowed_dirs.clone()))
        }
        _ => None,
    };
    let job = s.spawn_job("database.inspectFile", async move {
        let file = path.clone();
        let read = tokio::task::spawn_blocking(move || inspect::inspect(&file)).await;
        let read = match read {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        };
        let (said, r) = match read {
            Ok(read) => {
                let said = match sqlite {
                    Some((driver, db, allowed)) if read.kind == Kind::SqliteSql && !read.data_only => {
                        super::sqlite_replace::inspect(driver, db, allowed, path.clone(), read.compressed).await
                    }
                    _ => None,
                };
                // Tables picked from an archive: what a replace of them would do, or why they
                // cannot be picked, as the import answers it.
                let finished = match &tables {
                    Some(t) => match super::import::pick(&path, read.kind, t).await {
                        Ok(picked) => Ok(finish(read, to, lister, ask, &path, schema, run_base, Some(&picked)).await),
                        Err(e) => Err(e),
                    },
                    None => Ok(finish(read, to, lister, ask, &path, schema, run_base, None).await),
                };
                (said, finished)
            }
            Err(os) => (None, Err(read_failed(path, os))),
        };
        let apply: crate::Apply = Box::new(move |_: &mut Session| {
            let facts = r?;
            let internal = |e: serde_json::Error| EngineError::Internal { id: "database.inspectFile".into(), msg: e.to_string() };
            let mut v = serde_json::to_value(&facts).map_err(internal)?;
            if let (Some(said), Some(o)) = (said, v.as_object_mut()) {
                o.insert("replaces".into(), serde_json::to_value(&said).map_err(internal)?);
            }
            Ok(v)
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
    schema: Option<String>,
    run_base: PathBuf,
    picked: Option<&dbee_dump::pick::Picked>,
) -> FileFacts {
    let conn = match lister {
        Some(open) => open.await.ok(),
        None => None,
    };
    let taken = match &conn {
        Some(conn) => conn.list_databases().await.unwrap_or_default(),
        None => Vec::new(),
    };
    // The schema a file of rows goes into by default is read before the path is set for the
    // catalog reads, which would make it `pg_catalog`.
    let mut schema = schema;
    let conn = match conn {
        Some(conn) if to.as_ref().is_some_and(|t| t.kind == DbKind::Postgres) => {
            if schema.is_none() {
                schema = first_column(conn.as_ref(), "SELECT pg_catalog.current_schema()").await.and_then(|c| c.into_iter().next());
            }
            super::replace::catalog_path(conn.as_ref()).await.ok().map(|()| conn)
        }
        other => other,
    };
    let rows_into_postgres =
        read.data_only && matches!(read.kind, Kind::PgSql | Kind::Sql) && to.as_ref().is_some_and(|t| t.kind == DbKind::Postgres);
    let into_postgres = to.as_ref().is_some_and(|t| t.kind == DbKind::Postgres);
    let whole_into_postgres = !read.data_only && read.kind == Kind::PgSql && into_postgres;
    let (tool, restore) = match ask {
        Some(mut ask) if read.kind == Kind::PgArchive => {
            let runs = super::import::restore_ask(&ask, read.archive_format);
            ask.need = Need::PgImport { archive: read.archive_format.unwrap_or(ArchiveFormat { major: 1, minor: 16 }) };
            let looked = tokio::task::spawn_blocking(move || {
                let found = search(&ask.env, ask.family);
                // The `pg_restore` a replace would run, as its job looks for it.
                let run_tool = tools::look(&found, &runs).tool;
                let mut state = tools::look(&found, &ask).state;
                // `pg_restore -f -` never connects: no TLS rule applies to it.
                if !state.sandboxed {
                    state.refusal = None;
                }
                state.formats = Vec::new();
                // A tool set is found by its pg_dump; the import runs the set's pg_restore.
                let restore = |path: &str| path.strip_suffix("pg_dump").map_or_else(|| path.to_owned(), |dir| format!("{dir}pg_restore"));
                if let Some(c) = state.chosen.as_mut() {
                    c.tool = "pg_restore".into();
                    c.path = restore(&c.path);
                }
                for f in &mut state.found {
                    f.tool = "pg_restore".into();
                    f.path = restore(&f.path);
                }
                (state, run_tool)
            })
            .await;
            looked.ok().map_or((None, None), |(state, restore)| (Some(state), restore))
        }
        _ => (None, None),
    };
    // pg_restore reads no gzipped archive.
    let archive_into_postgres = !read.data_only && !read.compressed && read.kind == Kind::PgArchive && into_postgres;
    let replaces = match (&conn, restore) {
        (Some(conn), _) if rows_into_postgres => replaces(conn.as_ref(), path, read.compressed, schema).await,
        (Some(conn), _) if whole_into_postgres => whole_replaces(conn.as_ref(), path, read.compressed).await,
        (Some(conn), Some(found)) if archive_into_postgres => archive_replaces(conn.as_ref(), path, &found, &run_base, picked).await,
        _ => None,
    };
    // The token covers the file as read now: a replace confirmed with it reads the file again.
    let replaces = match replaces {
        Some(r) => Some(super::replace::sealed(super::replace::stamped(r, path).await)),
        None => None,
    };
    if let Some(r) = &replaces {
        super::replace::keep(r);
    }
    let stem = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let max = to.as_ref().map_or(inspect::PG_NAME_BYTES, |t| name_bytes(t.kind));
    let suggested = inspect::suggested_name(read.database.as_deref(), read.made.as_deref(), stem.as_deref(), &taken, max);
    FileFacts { replaces, ..facts_of(&read, to.as_ref(), tool, Some(suggested)) }
}

/// What a replace with the file of rows at `path` would empty in `schema` (else the
/// connection's current schema), the triggers, rules and policies on those tables, and in
/// `refused` the foreign keys of other tables that refuse the replace; `None`
/// when the file or the catalog cannot be read (the replace itself then says why).
pub(super) async fn replaces(conn: &dyn Connection, path: &std::path::Path, compressed: bool, schema: Option<String>) -> Option<Replaces> {
    let file = path.to_owned();
    let named = tokio::task::spawn_blocking(move || dbee_dump::plan::rows_tables(&file, compressed)).await.ok()?.ok()?;
    let schema = match schema {
        Some(schema) => schema,
        None => first_column(conn, "SELECT pg_catalog.current_schema()").await?.into_iter().next()?,
    };
    let mut tables: Vec<String> = named.tables.into_iter().map(|(_, t)| t).collect();
    tables.truncate(dbee_dump::plan::ROWS_TABLES_MAX);
    let filled = super::replace::relations(conn, &schema, &tables).await.ok()?;
    let set = super::replace::emptied(conn, &filled).await.ok()?;
    let rows_of: Vec<String> = set.iter().map(super::replace::Rel::shown).collect();
    if set.is_empty() {
        return Some(Replaces { schema, tables, rows_of, ..Replaces::default() });
    }
    let code = users_code(conn, &set).await?;
    // The keys the replace refuses for, every one by name, as the replace itself reads them.
    let keys = super::replace::outside_keys(conn, &set).await.ok()?;
    Some(Replaces { schema, tables, rows_of, refused: (!keys.is_empty()).then_some(keys), ..code })
}

/// What a replace with the whole dump at `path` would drop and make again, which of it the
/// database has, the user's triggers, rules and policies on the tables it replaces, and the
/// objects outside the file that would make it refuse; `None` when the file or the catalog
/// cannot be read (the replace itself then says why).
pub(super) async fn whole_replaces(conn: &dyn Connection, path: &std::path::Path, compressed: bool) -> Option<Replaces> {
    let file = path.to_owned();
    let made = tokio::task::spawn_blocking(move || dbee_dump::plan::whole_objects(&file, compressed)).await.ok()?.ok()?;
    whole_replaces_of(conn, &made).await
}

/// [`whole_replaces`] of the archive at `path`, as `found`'s `pg_restore --clean --if-exists
/// --schema-only` writes it (in a run folder of its own under `run_base`); `None` also when the tool fails.
async fn archive_replaces(
    conn: &dyn Connection,
    path: &std::path::Path,
    found: &dbee_dump::tools::Found,
    run_base: &std::path::Path,
    picked: Option<&dbee_dump::pick::Picked>,
) -> Option<Replaces> {
    let run = dbee_dump::secrets::RunDir::create(run_base).ok()?;
    let r = super::import::restore_start(&run, found, path, &super::replace::whole::RESTORE_MADE, picked).ok()?;
    let (out, ended, shown) = (r.out, r.ended, r.shown);
    let read = tokio::task::spawn_blocking(move || dbee_dump::plan::whole_objects_in(out)).await.ok()?;
    if super::import::restore_failed(&ended, &shown).is_some() {
        return None;
    }
    whole_replaces_of(conn, &read.ok()?).await.map(|r| with_picked(r, picked))
}

/// `r` naming the tables `picked` restores, when tables are picked.
pub(super) fn with_picked(r: Replaces, picked: Option<&dbee_dump::pick::Picked>) -> Replaces {
    let picked = picked.map(|p| p.tables.iter().map(|(schema, name)| dbee_core::TableRef { schema: schema.clone(), name: name.clone() }).collect());
    Replaces { picked, ..r }
}

/// [`whole_replaces`] of what a whole dump makes, read before (`file`).
pub(super) async fn whole_replaces_of(conn: &dyn Connection, file: &dbee_dump::plan::WholeFile) -> Option<Replaces> {
    let max = dbee_dump::plan::WHOLE_OBJECTS_MAX;
    let objects = file.objects.get(..max.min(file.objects.len())).unwrap_or_default();
    let made = file.made.get(..max.min(file.made.len())).unwrap_or_default();
    let existed = super::replace::whole::existing(conn, made).await.ok()?;
    let refused = super::replace::whole::outside_dependents(conn, made).await.ok()?;
    let lost = super::replace::whole::lost(conn, made).await.ok()?;
    let set = super::replace::whole::tables_of(conn, made).await.ok()?;
    let gone = super::replace::whole::gone(conn, &set, &file.parts).await.ok()?;
    let rows_of: Vec<String> = set.iter().map(super::replace::Rel::shown).collect();
    let code = if set.is_empty() { Replaces::default() } else { users_code(conn, &set).await? };
    Some(Replaces {
        rows_of,
        objects: Some(objects.iter().map(|(s, n)| format!("{s}.{n}")).collect()),
        existed: Some(existed),
        refused: Some(refused),
        lost: Some(lost),
        gone: Some(gone.listed),
        gone_count: Some(gone.count),
        gone_hash: Some(gone.hash),
        ..code
    })
}

/// The user's triggers (not a key's own), rules and row-security policies on the relations of
/// `set`, each list with its whole count, in a [`Replaces`] otherwise empty.
async fn users_code(conn: &dyn Connection, set: &[super::replace::Rel]) -> Option<Replaces> {
    let oids = super::replace::oid_list(set).ok()?;
    let on = |from: &str, name: &str, rel: &str, extra: &str| {
        format!(
            "SELECT n.nspname::text || '.' || c.relname::text, x.{name}::text, count(*) OVER ()::text FROM {from} x \
             JOIN pg_catalog.pg_class c ON c.oid = x.{rel} JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE x.{rel} IN ({oids}){extra} ORDER BY 1, 2 LIMIT {REPLACES_LISTED}"
        )
    };
    let (triggers, trigger_count) = listed(conn, &on("pg_catalog.pg_trigger", "tgname", "tgrelid", " AND NOT x.tgisinternal")).await?;
    let (rules, rule_count) = listed(conn, &on("pg_catalog.pg_rewrite", "rulename", "ev_class", " AND x.rulename <> '_RETURN'")).await?;
    let (policies, policy_count) = listed(conn, &on("pg_catalog.pg_policy", "polname", "polrelid", "")).await?;
    Some(Replaces { triggers, trigger_count, rules, rule_count, policies, policy_count, ..Replaces::default() })
}

/// The `(table, name)` rows of `sql` and the count its third column holds.
async fn listed(conn: &dyn Connection, sql: &str) -> Option<(Vec<OnTable>, u64)> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.ok()?;
    let mut count = 0;
    let mut out = Vec::with_capacity(r.rows.len());
    for row in r.rows {
        let mut c = row.into_iter();
        let (table, name, n) = (c.next().flatten()?, c.next().flatten()?, c.next().flatten()?);
        count = n.parse().unwrap_or(0);
        out.push(OnTable { table, name });
    }
    Some((out, count))
}

async fn first_column(conn: &dyn Connection, sql: &str) -> Option<Vec<String>> {
    let r = conn.run_untyped(sql, QUERY_LIMITS).await.ok()?;
    Some(r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect())
}
