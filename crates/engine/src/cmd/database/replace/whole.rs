//! `database.import` with `into: "replace"` on PostgreSQL for a whole dump:
//! the objects the file makes replace the open database's objects of the same names, all or
//! nothing, in one transaction on dbee's own connection; everything the file does not make stays.
//!
//! Before anything changes, the file is read once for the objects its `CREATE` statements make
//! (each as its class, schema and name, a routine with its argument types; an index in its
//! table's schema; an identity column's sequence). That list is the whole of what the run may
//! touch: a statement that names anything else, as its subject or as an object it ties that to,
//! or whose subject is of another class or another routine's overload, is refused before it
//! runs, and so is `CASCADE`, a sequence value set on a sequence outside it and a large object. A schema is never dropped (it may hold objects the file does not make):
//! the file's `DROP SCHEMA` is left out and its `CREATE SCHEMA` made `IF NOT EXISTS`. Nor is an
//! extension: the file's `DROP EXTENSION` is left out, so the database's keeps its version and
//! members. An object
//! outside the file that depends on one the file replaces (a view, a rule, a foreign key, a
//! column default, a trigger, a policy, a routine with an SQL-standard body) is refused before
//! anything changes, each named: the file's `DROP`s would fail on it. So is a relation outside the
//! file that a `DROP` of one the file replaces would take along without a word (a partition, a
//! sequence owned by one of its columns, an index the file does not make). The file's own drops carry
//! no `CASCADE`, so the server refuses the same, inside the transaction, should the catalog
//! change between the check and the run. Ownership and grants are not set (Keep owners is off):
//! the objects made again belong to the importing account. Before the first DROP the transaction
//! locks the tables the file replaces, saying what it waits for, and compares what
//! `inspectFile` showed (`confirmed`). A `--clean` dump drops each partition's copy
//! of its parent's key (and an index attached to its parent's) on its own, which the server
//! refuses (42P16) and which the DROP of the partition takes along anyway: the catalog names those
//! parts (a constraint not the table's own and inherited, an attached index, of a table the file
//! makes under a parent the file makes), and the file's DROP of each is left out and named in
//! `replaced.leftOut`.
//!
//! A file made without `--clean` (it drops nothing) replaces the same way: dbee writes the drop
//! of each object the file's own statements make, as `pg_dump --clean --if-exists` writes it
//! (each `IF EXISTS`; a routine with its argument types; a trigger, rule or policy on its table;
//! a constraint the file adds and a column default it sets), and runs them in reverse file order
//! inside the transaction before the file's statements, each through the same filter as the
//! file's own. Nothing else is dropped: no `CASCADE`, no pattern. A file that makes an object
//! whose exact drop dbee does not write (an operator, a cast, a language …) is refused naming
//! its kind. A file that holds any `DROP` of its own is run as its maker wrote it: dbee adds none.
//!
//! An archive is written as SQL by `pg_restore --clean --if-exists -f -`, twice: the first output
//! (`--schema-only`) is read for the objects the archive makes, before anything changes; the second
//! runs inside the transaction, held to those objects, so that anything it names beyond them is
//! refused before it runs. A `pg_restore` that fails, is killed or is cancelled during either run leaves the database
//! as it was: what the second wrote is rolled back.

use dbee_driver::transfer::Progress;
use dbee_driver::{ApplyGate, Connection, Purpose, QUERY_LIMITS};
use dbee_dump::exec::{self, Exec, ReplaceFilter};
use dbee_dump::inspect::{Inspected, Kind};
use dbee_dump::pick::Picked;
use dbee_dump::plan::{WHOLE_OBJECTS_MAX, WholeFile, whole_objects, whole_objects_in};
use dbee_dump::secrets::RunDir;
use dbee_dump::tools::Found;
use dbee_sql::dumpfilter::postgres::Target as PgTarget;
use dbee_sql::dumpfilter::postgres::{Made, Part, TablePart};
use dbee_sql::dumpfilter::trailer::Maker;
use serde_json::json;

use super::{Replace, column, lit, refused, rows};
use crate::Json;
use crate::cmd::database::import::{self, exec_failed, piped_failed, restore_failed, restore_start};
use crate::cmd::database::inspect::read_failed;
use crate::cmd::database::{Dependent, Gone, LeftOut, Lost, MadeBy, REPLACES_LISTED, gone_words};
use crate::jobs::Stop;
use crate::transfers::side::SideConnect;
use crate::transfers::{Failed, cancelled, db_failed};

/// What `pg_restore` is asked for an archive replacing the open database: drops before the
/// objects it makes, each `IF EXISTS`.
pub(in crate::cmd::database) const RESTORE_CLEAN: [&str; 2] = ["--clean", "--if-exists"];

/// [`RESTORE_CLEAN`] without the rows, for reading what an archive makes: everything it makes is
/// made before its rows (its data only fills, sets and refreshes what it made), so the rows need
/// not be read for it.
pub(in crate::cmd::database) const RESTORE_MADE: [&str; 3] = ["--clean", "--if-exists", "--schema-only"];

/// Where a whole replace's SQL comes from; one per replace.
#[allow(clippy::large_enum_variant)]
enum Source {
    /// The file itself, complete by its maker's trailer.
    File(Maker),
    /// `pg_restore`'s output for the archive, of the tables picked when some are.
    Archive(RunDir, Found, Option<Picked>),
}

/// Replaces the open database's objects with those of the whole dump `facts` describes.
pub(super) async fn run(plan: &Replace, facts: &Inspected, side: SideConnect, stop: &Stop, progress: &Progress) -> Result<Json, Failed> {
    if plan.schema.is_some() {
        return Err(
            crate::cmd::bad("`schema` names where a file of rows goes; a whole dump replaces the objects it makes in their own schemas").into()
        );
    }
    let source = match facts.kind {
        Kind::PgArchive => {
            let picked = match &plan.tables {
                Some(tables) => Some(import::or_stopped(import::pick(&plan.path, facts.kind, tables), stop).await?),
                None => None,
            };
            let r = plan.restore.as_ref().ok_or_else(|| crate::cmd::bad("no open connection to search pg_restore for"))?;
            let (run, found) = import::restore_tool(r, facts, stop).await?;
            Source::Archive(run, found, picked)
        }
        _ => Source::File(whole_maker(facts)?),
    };
    let file = match &source {
        Source::File(_) => {
            let (path, compressed) = (plan.path.clone(), facts.compressed);
            let read = match tokio::task::spawn_blocking(move || whole_objects(&path, compressed)).await {
                Ok(r) => r,
                Err(e) => Err(e.to_string()),
            };
            read.map_err(|os| read_failed(plan.path.clone(), os))?
        }
        Source::Archive(run, found, picked) => archive_objects(plan, run, found, picked.as_ref(), stop).await?,
    };
    if !file.has_drops
        && let Some(kind) = &file.undroppable
    {
        let why = format!(
            "This file was made without --clean, so dbee writes the drop of each object it makes; it cannot write the exact drop of the file's {kind}"
        );
        return Err(refused(Vec::new(), "useCleanFile", why));
    }
    if file.made.len() > WHOLE_OBJECTS_MAX {
        return Err(crate::cmd::bad(format!("the file makes more than {WHOLE_OBJECTS_MAX} objects")).into());
    }
    let conn = side.open(Purpose::Transfer, stop).await.map_err(|e| db_failed(&e.into_db_error()))?;
    super::catalog_path(conn.as_ref()).await?;
    no_outside_dependents(conn.as_ref(), &file.made).await?;
    // The file's statements are checked once what the database would refuse by name is named.
    if matches!(source, Source::File(_)) {
        let made = file.made.clone();
        let check = move |path: &std::path::Path, quit: &std::sync::atomic::AtomicBool| {
            let target = PgTarget { keep_owners: false, file_has_drops: true, schemas: &[], settings: None, rows: None };
            let mut filter = Ahead(ReplaceFilter { target, made: &made, inherited: &[], left_out: Vec::new() });
            exec::first_refused(path, dbee_sql::Dialect::Postgres, &mut filter, quit)
        };
        let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
        import::refused_before(&plan.path, check, stop).await.map_err(|e| exec_failed(e, &plan.path, made_by))?;
    }
    if stop.is_set() {
        return Err(cancelled().into());
    }
    let picked = match &source {
        Source::Archive(_, _, picked) => picked.as_ref(),
        Source::File(_) => None,
    };
    let stamp = super::hold::stamp_until_stopped(&plan.path, stop).await?;
    let (existed, inherited, gone) = match locked(conn.as_ref(), plan, &file, picked, stamp.as_ref(), stop, progress).await {
        Ok(found) => found,
        Err(e) => {
            conn.close().await;
            return Err(e);
        }
    };
    let schemas = column(conn.as_ref(), "SELECT nspname FROM pg_catalog.pg_namespace").await?;
    let settings = column(conn.as_ref(), "SELECT name FROM pg_catalog.pg_settings").await?;
    let target = PgTarget { keep_owners: false, file_has_drops: true, schemas: &schemas, settings: Some(&settings), rows: None };
    let parts: Vec<Part> = inherited.iter().map(|(part, _)| part.clone()).collect();
    let mut filter = ReplaceFilter { target, made: &file.made, inherited: &parts, left_out: Vec::new() };
    let drops = if file.has_drops {
        Vec::new()
    } else {
        match own_drops(&file.drops, &mut filter) {
            Ok(d) => d,
            Err(e) => {
                conn.close().await;
                return Err(e);
            }
        }
    };
    let gate = ApplyGate::default();
    let (maker, restoring) = match &source {
        Source::File(maker) => (*maker, None),
        Source::Archive(run, found, picked) => match restore_start(run, found, &plan.path, &RESTORE_CLEAN, picked.as_ref()) {
            Ok(r) => (Maker::PgDump, Some(r)),
            Err(e) => {
                conn.close().await;
                return Err(e.into());
            }
        },
    };
    let (piped, tool) = match restoring {
        Some(r) => (Some(r.out), Some((r.canceller, r.ended, r.shown))),
        None => (None, None),
    };
    let ran = {
        let mut checked = super::hold::Unchanged { inner: &mut filter, before: stamp.as_ref(), path: &plan.path };
        let x = Exec { conn: conn.as_ref(), file: &plan.path, maker, filter: &mut checked, progress, gate: &gate };
        let mut running = std::pin::pin!(async move {
            match piped {
                Some(out) => exec::run_piped_begun(x, Box::new(out)).await,
                None => exec::run_begun(x, &drops, &[]).await,
            }
        });
        tokio::select! {
            biased;
            ran = &mut running => ran,
            () = stop.stopped() => {
                if let Some((c, _, _)) = &tool {
                    c.cancel();
                }
                if gate.cancel() && conn.canceller().cancel().await.is_err() {
                    log::info!("a cancel request was not delivered");
                }
                running.await
            }
        }
    };
    let done = match ran {
        Ok(done) => done,
        Err(e) => {
            // The executor's ROLLBACK may not have reached the server: ending the session rolls
            // back whatever it left open before the failure is reported.
            conn.close().await;
            if let Some((c, _, _)) = &tool {
                c.cancel();
            }
            // A cancel kills the tool, which then ends its output early or fails: that is the
            // cancel, not the tool failing.
            // A cancel that came once COMMIT was on its way did not stop it: the failure is the
            // COMMIT's own.
            if stop.is_set() && !gate.committing() {
                return Err(cancelled().into());
            }
            let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
            let (ended, shown) = tool.as_ref().map_or((None, ""), |(_, ended, shown)| (Some(&**ended), shown.as_str()));
            return Err(piped_failed(e, ended, shown, |e| exec_failed(e, &plan.path, made_by).into()));
        }
    };
    conn.close().await;
    let left_out: Vec<LeftOut> = filter
        .left_out
        .iter()
        .map(|part| {
            let taken_with = inherited.iter().find(|(p, _)| p == part).map(|(_, parent)| parent.clone()).unwrap_or_default();
            let (kind, object) = if part.table.is_empty() {
                ("index", format!("{}.{}", part.schema, part.name))
            } else {
                ("constraint", format!("{}.{}.{}", part.schema, part.table, part.name))
            };
            LeftOut { kind: kind.into(), object, taken_with }
        })
        .collect();
    let shown = |o: &(String, String)| format!("{}.{}", o.0, o.1);
    let (tool, picked) = match &source {
        Source::Archive(_, f, picked) => (
            json!(crate::cmd::database::ToolChosen {
                tool: "pg_restore".into(),
                path: f.path_of("pg_restore").display().to_string(),
                ..crate::cmd::database::tools::chosen_of(f)
            }),
            picked.as_ref().map_or(Json::Null, import::picked_json),
        ),
        Source::File(_) => (Json::Null, Json::Null),
    };
    Ok(json!({
        "into": "replace",
        "database": Json::Null,
        "path": plan.path,
        "statements": done.statements,
        "rows": done.rows,
        "warnings": [],
        "tool": tool,
        "replaced": {
            "objects": file.objects.iter().map(shown).collect::<Vec<_>>(),
            "existed": existed,
            "picked": picked,
            "leftOut": left_out,
            "gone": gone.listed,
            "goneCount": gone.count,
        },
    }))
}

/// [`ReplaceFilter`] as the check before the run sees it ([`exec::first_refused`]): the parts the
/// run leaves out are known only under its locks, so the file's DROP of a part is not judged here.
struct Ahead<'a>(ReplaceFilter<'a>);

impl exec::Filter for Ahead<'_> {
    fn statement(&mut self, st: &dbee_sql::splitter::Statement) -> dbee_sql::dumpfilter::Verdict {
        if dbee_sql::dumpfilter::postgres::dropped_part(st).is_some() {
            return dbee_sql::dumpfilter::Verdict::Pass;
        }
        exec::Filter::statement(&mut self.0, st)
    }
    fn line(&mut self, l: &dbee_sql::splitter::Line) -> dbee_sql::dumpfilter::Verdict {
        exec::Filter::line(&mut self.0, l)
    }
}

/// The drops dbee writes for a file made without `--clean` (`drops`, in file order), in reverse
/// order, each through `filter` as the file's own statements go: a drop it rewrites runs as
/// rewritten, one it leaves out (a schema's; a partition's part its table's DROP takes along) is
/// left out, and one it refuses refuses the replace before anything changes.
fn own_drops(drops: &[String], filter: &mut ReplaceFilter<'_>) -> Result<Vec<String>, Failed> {
    use dbee_dump::exec::Filter;
    use dbee_sql::dumpfilter::Verdict;
    let mut out = Vec::with_capacity(drops.len());
    for sql in drops.iter().rev() {
        let st = dbee_dump::plan::statements_of(sql).map_err(crate::cmd::bad)?.into_iter().next();
        let Some(st) = st else { continue };
        match filter.statement(&st) {
            Verdict::Pass => out.push(sql.clone()),
            Verdict::Rewrite { text, .. } => out.push(String::from_utf8_lossy(&text).into_owned()),
            Verdict::Drop { .. } => {}
            Verdict::Refuse { why } => {
                let why = format!("This file was made without --clean, and the drop dbee writes for one of its objects ({sql}) is refused: {why}");
                return Err(refused(Vec::new(), "useCleanFile", why));
            }
        }
    }
    Ok(out)
}

/// The objects the archive at `plan.path` makes, from a first run of `pg_restore` whose output is
/// only read: `toolFailed` when the tool fails or is killed, `cancelled` (the tool stopped) on a
/// cancel.
async fn archive_objects(plan: &Replace, run: &RunDir, found: &Found, picked: Option<&Picked>, stop: &Stop) -> Result<WholeFile, Failed> {
    let r = restore_start(run, found, &plan.path, &RESTORE_MADE, picked)?;
    let (out, canceller, ended, shown) = (r.out, r.canceller, r.ended, r.shown);
    let mut reading = tokio::task::spawn_blocking(move || whole_objects_in(out));
    let read = tokio::select! {
        read = &mut reading => read,
        () = stop.stopped() => {
            canceller.cancel();
            let _ = reading.await;
            return Err(cancelled().into());
        }
    };
    if let Some(failed) = restore_failed(&ended, &shown) {
        return Err(failed);
    }
    let read = match read {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    read.map_err(|os| Failed::from(read_failed(plan.path.clone(), os)))
}

/// Opens the replace's transaction on `conn` and locks, `ACCESS EXCLUSIVE`, the tables of the
/// database that the file's objects replace, before its first DROP; then checks again what
/// would refuse the replace, and compares what the user confirmed (`picked`: the tables picked
/// from an archive, which the confirmation names). The objects of `file` that the database has,
/// the parts of its tables whose own DROP the run leaves out ([`inherited`]), and what goes with
/// its tables that the file does not make again ([`gone`]).
async fn locked(
    conn: &dyn Connection,
    plan: &Replace,
    file: &WholeFile,
    picked: Option<&Picked>,
    stamp: Option<&super::hold::Stamped>,
    stop: &Stop,
    progress: &Progress,
) -> Result<(Vec<String>, Vec<(Part, String)>, GoneRead), Failed> {
    let made = &file.made;
    super::hold::begin(conn).await?;
    let mut steps = Vec::new();
    for r in relations_of(conn, made).await? {
        steps.push((format!("LOCK TABLE {} IN ACCESS EXCLUSIVE MODE", r.quoted()?), r.shown()));
    }
    super::hold::take(conn, &steps, stop, progress).await?;
    no_outside_dependents(conn, made).await?;
    let now = crate::cmd::database::inspect::whole_replaces_of(conn, file)
        .await
        .map(|r| super::hold::stamped_as(crate::cmd::database::inspect::with_picked(r, picked), stamp, &plan.path));
    super::hold::confirm(&plan.confirmed, now)?;
    let gone = gone(conn, &tables_of(conn, made).await?, &file.parts).await?;
    Ok((existing(conn, made).await?, inherited(conn, made).await?, gone))
}

/// The tables of the database that the file's relations replace, in schema and name order: what
/// `LOCK TABLE` takes. Views are left to their own `DROP`, which locks them: a `LOCK TABLE` on a
/// view checks its owner's rights on its base tables, and an owner that may only read them would
/// fail the replace.
async fn relations_of(conn: &dyn Connection, made: &[Made]) -> Result<Vec<super::Rel>, Failed> {
    let Some(list) = values(made)? else { return Ok(Vec::new()) };
    let sql = format!(
        "WITH f(s, n, k) AS (VALUES {list}) SELECT c.oid::text, n.nspname::text, c.relname::text, c.relkind::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN f ON f.s = n.nspname AND f.n = c.relname AND f.k = 'relation' \
         WHERE c.relkind IN ('r', 'p') ORDER BY 2, 3"
    );
    Ok(rows(conn, &sql).await?.into_iter().filter_map(super::rel_of).collect())
}

/// The most parts of partitions a replace leaves out of the file ([`inherited`]); past it, the
/// server's own refusal ends the replace with nothing changed.
const INHERITED_MAX: usize = 10_000;

/// The parts of the file's tables that the server refuses to drop alone and that the DROP of
/// their table takes along, each with the parent table it comes from (`schema.name`): a
/// constraint that is not the table's own (`conislocal` false) and comes from a parent
/// (`coninhcount` > 0), and an index attached to an index of a parent; the table and that parent
/// both relations the file makes. At most [`INHERITED_MAX`], in schema, table and name order.
async fn inherited(conn: &dyn Connection, made: &[Made]) -> Result<Vec<(Part, String)>, Failed> {
    let Some(list) = values(made)? else { return Ok(Vec::new()) };
    let sql = format!(
        "WITH f(s, n, k) AS (VALUES {list}), r AS (SELECT c.oid FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN f ON f.s = n.nspname AND f.n = c.relname AND f.k = 'relation' \
           WHERE c.relkind IN ('r', 'p')) \
         SELECT n.nspname::text, c.relname::text, o.conname::text, min(pn.nspname::text || '.' || pc.relname::text) FROM pg_catalog.pg_constraint o \
           JOIN pg_catalog.pg_class c ON c.oid = o.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
           JOIN pg_catalog.pg_inherits h ON h.inhrelid = c.oid JOIN pg_catalog.pg_class pc ON pc.oid = h.inhparent \
           JOIN pg_catalog.pg_namespace pn ON pn.oid = pc.relnamespace \
           WHERE NOT o.conislocal AND o.coninhcount > 0 AND c.oid IN (SELECT oid FROM r) AND pc.oid IN (SELECT oid FROM r) \
           GROUP BY 1, 2, 3 \
         UNION ALL SELECT n.nspname::text, '', i.relname::text, min(pn.nspname::text || '.' || pt.relname::text) FROM pg_catalog.pg_index x \
           JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid JOIN pg_catalog.pg_namespace n ON n.oid = i.relnamespace \
           JOIN pg_catalog.pg_inherits h ON h.inhrelid = i.oid JOIN pg_catalog.pg_index px ON px.indexrelid = h.inhparent \
           JOIN pg_catalog.pg_class pt ON pt.oid = px.indrelid JOIN pg_catalog.pg_namespace pn ON pn.oid = pt.relnamespace \
           WHERE x.indrelid IN (SELECT oid FROM r) AND px.indrelid IN (SELECT oid FROM r) \
           GROUP BY 1, 2, 3 \
         ORDER BY 1, 2, 3 LIMIT {INHERITED_MAX}"
    );
    Ok(rows(conn, &sql)
        .await?
        .into_iter()
        .filter_map(|row| {
            let mut c = row.into_iter();
            let (schema, table, name, parent) = (c.next()?, c.next()?, c.next()?, c.next()?);
            Some((Part { schema, table, name }, parent))
        })
        .collect())
}

/// What [`gone`] read: the first REPLACES_LISTED, how many there are, and a hash of all of them.
#[derive(Default)]
pub(in crate::cmd::database) struct GoneRead {
    pub listed: Vec<Gone>,
    pub count: u64,
    pub hash: String,
}

/// The rows [`gone`] reads of the catalog at a time, in order, each page from the key the last
/// one ended at.
const GONE_PAGE: usize = 10_000;

/// The most rows [`gone`] reads of the catalog in all; past it the replace is refused before
/// anything changes.
pub(in crate::cmd::database) const GONE_READ_MAX: u64 = 1_000_000;

/// What the database has on the tables of `set` (those the file replaces) that the DROP of each
/// takes along and that the file does not make again (`parts`): its triggers (not a key's own,
/// nor a partition's copy of its parent's), rules, row-security policies, constraints (a check,
/// key, unique, exclusion or foreign key of its own; not NOT NULL, which goes with its column,
/// nor a partition's copy of its parent's), the table's and its columns' comments, the row-security flags and a replica identity other than the default; each
/// with the statement that makes it again, where the catalog can write one. The first
/// REPLACES_LISTED, in schema, table, kind and name order, and how many there are, all of them
/// counted: the catalog is read in pages of [`GONE_PAGE`] and what the file makes again is left
/// out of each page. More than [`GONE_READ_MAX`] rows refuse the replace.
pub(in crate::cmd::database) async fn gone(conn: &dyn Connection, set: &[super::Rel], parts: &[TablePart]) -> Result<GoneRead, Failed> {
    if set.is_empty() {
        return Ok(GoneRead::default());
    }
    let oids = super::oid_list(set)?;
    let base = format!(
        "WITH t AS (SELECT c.oid, n.nspname::text AS s, c.relname::text AS n, c.relrowsecurity, c.relforcerowsecurity, \
           c.relreplident, pg_catalog.format('%I.%I', n.nspname, c.relname) AS q FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid IN ({oids})) \
         SELECT k, s, n, name, again FROM ( \
         SELECT 'trigger'::text AS k, t.s AS s, t.n AS n, g.tgname::text AS name, pg_catalog.pg_get_triggerdef(g.oid) || ';' AS again FROM t \
           JOIN pg_catalog.pg_trigger g ON g.tgrelid = t.oid AND NOT g.tgisinternal AND g.tgparentid = 0::pg_catalog.oid \
         UNION ALL SELECT 'rule', t.s, t.n, w.rulename::text, pg_catalog.pg_get_ruledef(w.oid) FROM t \
           JOIN pg_catalog.pg_rewrite w ON w.ev_class = t.oid AND w.rulename <> '_RETURN' \
         UNION ALL SELECT 'policy', t.s, t.n, p.polname::text, pg_catalog.format('CREATE POLICY %I ON %s AS %s FOR %s TO %s%s%s;', p.polname, t.q, \
             CASE WHEN p.polpermissive THEN 'PERMISSIVE' ELSE 'RESTRICTIVE' END, \
             CASE p.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' ELSE 'ALL' END, \
             (SELECT pg_catalog.string_agg(CASE WHEN x = 0::pg_catalog.oid THEN 'PUBLIC' ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(x)) END, ', ') \
               FROM pg_catalog.unnest(p.polroles) x), \
             coalesce(' USING (' || pg_catalog.pg_get_expr(p.polqual, p.polrelid) || ')', ''), \
             coalesce(' WITH CHECK (' || pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid) || ')', '')) FROM t \
           JOIN pg_catalog.pg_policy p ON p.polrelid = t.oid \
         UNION ALL SELECT 'constraint', t.s, t.n, o.conname::text, \
             pg_catalog.format('ALTER TABLE %s ADD CONSTRAINT %I %s;', t.q, o.conname, pg_catalog.pg_get_constraintdef(o.oid)) FROM t \
           JOIN pg_catalog.pg_constraint o ON o.conrelid = t.oid AND o.contype IN ('c', 'f', 'p', 'u', 'x') AND o.conislocal \
             AND o.conparentid = 0::pg_catalog.oid \
         UNION ALL SELECT 'comment', t.s, t.n, '', pg_catalog.format('COMMENT ON TABLE %s IS %L;', t.q, d.description) FROM t \
           JOIN pg_catalog.pg_description d ON d.objoid = t.oid AND d.classoid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objsubid = 0 \
         UNION ALL SELECT 'column comment', t.s, t.n, a.attname::text, pg_catalog.format('COMMENT ON COLUMN %s.%I IS %L;', t.q, a.attname, d.description) FROM t \
           JOIN pg_catalog.pg_description d ON d.objoid = t.oid AND d.classoid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objsubid > 0 \
           JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.objsubid AND NOT a.attisdropped \
         UNION ALL SELECT 'row security', t.s, t.n, '', pg_catalog.format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY;', t.q) FROM t WHERE t.relrowsecurity \
         UNION ALL SELECT 'forced row security', t.s, t.n, '', pg_catalog.format('ALTER TABLE %s FORCE ROW LEVEL SECURITY;', t.q) FROM t WHERE t.relforcerowsecurity \
         UNION ALL SELECT 'replica identity', t.s, t.n, '', CASE t.relreplident WHEN 'f' THEN pg_catalog.format('ALTER TABLE %s REPLICA IDENTITY FULL;', t.q) \
             WHEN 'n' THEN pg_catalog.format('ALTER TABLE %s REPLICA IDENTITY NOTHING;', t.q) \
             ELSE (SELECT pg_catalog.format('ALTER TABLE %s REPLICA IDENTITY USING INDEX %I;', t.q, i.relname) FROM pg_catalog.pg_index x \
               JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid WHERE x.indrelid = t.oid AND x.indisreplident LIMIT 1) END \
           FROM t WHERE t.relreplident <> 'd') q"
    );
    let again: std::collections::HashSet<(&str, &str, &str, &str)> =
        parts.iter().map(|p| (p.kind, p.schema.as_str(), p.table.as_str(), p.name.as_str())).collect();
    let mut out = Vec::new();
    let mut count = 0u64;
    let mut read = 0u64;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut after: Option<[String; 4]> = None;
    loop {
        let from = match &after {
            Some([k, s, n, name]) => format!(" WHERE (q.s, q.n, q.k, q.name) > ({}, {}, {}, {})", lit(s)?, lit(n)?, lit(k)?, lit(name)?),
            None => String::new(),
        };
        let sql = format!("{base}{from} ORDER BY s, n, k, name LIMIT {GONE_PAGE}");
        let page = conn.run_untyped(&sql, QUERY_LIMITS).await.map_err(|e| Failed::from(db_failed(&e)))?;
        // A page the driver cut short (by its bytes) goes on from its last row.
        let (len, whole) = (page.rows.len(), page.complete);
        read = read.saturating_add(len as u64);
        if read > GONE_READ_MAX {
            let why = format!(
                "The tables the file replaces carry more than {GONE_READ_MAX} triggers, rules, policies and comments, more than dbee checks before a replace"
            );
            return Err(refused(Vec::new(), "importIntoNew", why));
        }
        for row in page.rows {
            let mut c = row.into_iter().map(Option::unwrap_or_default);
            let (Some(kind), Some(schema), Some(table), Some(name), Some(make)) = (c.next(), c.next(), c.next(), c.next(), c.next()) else {
                continue;
            };
            let made_again = again.contains(&(kind.as_str(), schema.as_str(), table.as_str(), name.as_str()));
            after = Some([kind.clone(), schema.clone(), table.clone(), name.clone()]);
            if made_again {
                continue;
            }
            count += 1;
            for field in [&kind, &schema, &table, &name, &make] {
                for b in field.bytes().chain([0u8]) {
                    hash ^= u64::from(b);
                    hash = hash.wrapping_mul(0x0100_0000_01b3);
                }
            }
            if out.len() < REPLACES_LISTED {
                let words = gone_words(&kind, &schema, &table, &name);
                out.push(Gone {
                    kind,
                    table: format!("{schema}.{table}"),
                    name: (!name.is_empty()).then_some(name),
                    make_again: (!make.is_empty()).then_some(make),
                    message: words,
                });
            }
        }
        if len == 0 && !whole {
            let why = "One of the triggers, rules, policies, constraints or comments of the tables the file replaces is larger than dbee reads at once, so dbee cannot say what the replace takes along".to_owned();
            return Err(refused(Vec::new(), "importIntoNew", why));
        }
        if len == 0 || (whole && len < GONE_PAGE) {
            break;
        }
    }
    Ok(GoneRead { listed: out, count, hash: format!("{hash:016x}") })
}

/// The trailer a whole PostgreSQL dump must end with, or why it cannot replace the database.
fn whole_maker(facts: &Inspected) -> Result<Maker, Failed> {
    if facts.kind != Kind::PgSql {
        return Err(crate::cmd::bad("only a PostgreSQL dump or a file of rows replaces into an open PostgreSQL database").into());
    }
    match facts.maker().filter(|_| facts.complete == Some(true)) {
        Some(maker) => Ok(maker),
        None => {
            let made_by = facts.tool.as_ref().map(|(tool, version)| MadeBy { tool: tool.clone(), version: version.clone() }).unwrap_or_default();
            Err(crate::cmd::database::DatabaseError::DumpIncomplete { made_by }
                .into_error("The file ends early: it has no end mark, so it was cut; nothing was imported.")
                .into())
        }
    }
}

/// The tables (plain and partitioned) of the database that the file's objects replace, in schema
/// and name order.
pub(in crate::cmd::database) async fn tables_of(conn: &dyn Connection, made: &[Made]) -> Result<Vec<super::Rel>, Failed> {
    let Some(list) = values(made)? else { return Ok(Vec::new()) };
    let sql = format!(
        "WITH f(s, n, k) AS (VALUES {list}) SELECT c.oid::text, n.nspname::text, c.relname::text, c.relkind::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN f ON f.s = n.nspname AND f.n = c.relname AND f.k = 'relation' \
         WHERE c.relkind IN ('r', 'p') ORDER BY 2, 3"
    );
    Ok(rows(conn, &sql).await?.into_iter().filter_map(super::rel_of).collect())
}

/// The objects of `made` that live in a schema as a `VALUES` list of `(schema, name, class)`
/// literals; `None` when there are none.
fn values(made: &[Made]) -> Result<Option<String>, Failed> {
    let mut out = Vec::with_capacity(made.len());
    for m in made.iter().filter(|m| m.in_schema()) {
        out.push(format!("({}, {}, {})", lit(&m.schema)?, lit(&m.name)?, lit(&m.class)?));
    }
    Ok((!out.is_empty()).then(|| out.join(", ")))
}

/// The objects of the database that the file's objects replace: those of the same schema, name
/// and class (a relation and its row type; a routine of the name, whatever its arguments; a type,
/// a collation, a conversion, a text search object, an operator or operator class or family, a
/// statistics object).
const SAME_NAMED: &str = "SELECT 'pg_catalog.pg_class'::pg_catalog.regclass::pg_catalog.oid AS classid, c.oid AS objid FROM pg_catalog.pg_class c \
       JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN f ON f.s = n.nspname AND f.n = c.relname AND f.k = 'relation' \
     UNION ALL SELECT 'pg_catalog.pg_type'::pg_catalog.regclass::pg_catalog.oid, c.reltype FROM pg_catalog.pg_class c \
       JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN f ON f.s = n.nspname AND f.n = c.relname AND f.k = 'relation' WHERE c.reltype <> 0::pg_catalog.oid \
     UNION ALL SELECT 'pg_catalog.pg_proc'::pg_catalog.regclass::pg_catalog.oid, p.oid FROM pg_catalog.pg_proc p \
       JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace JOIN f ON f.s = n.nspname AND f.n = p.proname AND f.k = 'routine' \
     UNION ALL SELECT 'pg_catalog.pg_type'::pg_catalog.regclass::pg_catalog.oid, t.oid FROM pg_catalog.pg_type t \
       JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace JOIN f ON f.s = n.nspname AND f.n = t.typname AND f.k = 'type' \
     UNION ALL SELECT 'pg_catalog.pg_collation'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_collation x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.collnamespace JOIN f ON f.s = n.nspname AND f.n = x.collname AND f.k = 'collation' \
     UNION ALL SELECT 'pg_catalog.pg_conversion'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_conversion x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.connamespace JOIN f ON f.s = n.nspname AND f.n = x.conname AND f.k = 'conversion' \
     UNION ALL SELECT 'pg_catalog.pg_ts_config'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_ts_config x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.cfgnamespace JOIN f ON f.s = n.nspname AND f.n = x.cfgname AND f.k = 'text search configuration' \
     UNION ALL SELECT 'pg_catalog.pg_ts_dict'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_ts_dict x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.dictnamespace JOIN f ON f.s = n.nspname AND f.n = x.dictname AND f.k = 'text search dictionary' \
     UNION ALL SELECT 'pg_catalog.pg_ts_parser'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_ts_parser x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.prsnamespace JOIN f ON f.s = n.nspname AND f.n = x.prsname AND f.k = 'text search parser' \
     UNION ALL SELECT 'pg_catalog.pg_ts_template'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_ts_template x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.tmplnamespace JOIN f ON f.s = n.nspname AND f.n = x.tmplname AND f.k = 'text search template' \
     UNION ALL SELECT 'pg_catalog.pg_operator'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_operator x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.oprnamespace JOIN f ON f.s = n.nspname AND f.n = x.oprname AND f.k = 'operator' \
     UNION ALL SELECT 'pg_catalog.pg_opclass'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_opclass x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.opcnamespace JOIN f ON f.s = n.nspname AND f.n = x.opcname AND f.k = 'operator class' \
     UNION ALL SELECT 'pg_catalog.pg_opfamily'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_opfamily x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.opfnamespace JOIN f ON f.s = n.nspname AND f.n = x.opfname AND f.k = 'operator family' \
     UNION ALL SELECT 'pg_catalog.pg_statistic_ext'::pg_catalog.regclass::pg_catalog.oid, x.oid FROM pg_catalog.pg_statistic_ext x \
       JOIN pg_catalog.pg_namespace n ON n.oid = x.stxnamespace JOIN f ON f.s = n.nspname AND f.n = x.stxname AND f.k = 'statistics'";

/// The file's objects that the database has now, as `schema.name` (a routine too, as `objects`
/// names it), each once, in order. A routine counts only when the database has it with the
/// argument types the file makes it with: another overload of its name stays and is not it.
pub(in crate::cmd::database) async fn existing(conn: &dyn Connection, made: &[Made]) -> Result<Vec<String>, Failed> {
    let Some(list) = values(made)? else { return Ok(Vec::new()) };
    // `pg_identify_object` gives a routine no name (its arguments are part of it): routines are
    // compared below, by their argument types.
    let sql = format!(
        "WITH f(s, n, k) AS (VALUES {list}), o AS ({SAME_NAMED}) \
         SELECT DISTINCT i.schema || '.' || i.name FROM o, pg_catalog.pg_identify_object(o.classid, o.objid, 0) i \
         WHERE i.schema IS NOT NULL AND i.name IS NOT NULL ORDER BY 1"
    );
    let mut out = column(conn, &sql).await?;
    for (schema, name) in routines_there(conn, made).await? {
        let shown = format!("{schema}.{name}");
        if !out.contains(&shown) {
            out.push(shown);
        }
    }
    out.sort();
    Ok(out)
}

/// The routines of `made` that the database has with the same argument types, as `(schema,
/// name)`. The catalog's types are written as a dump writes them: a type of `pg_catalog` alone,
/// any other with its schema; compared in lower case, as the file's are read. A routine of the
/// file whose arguments could not be read counts when any routine of its name is there.
async fn routines_there(conn: &dyn Connection, made: &[Made]) -> Result<Vec<(String, String)>, Failed> {
    let routines: Vec<&Made> = made.iter().filter(|m| m.class == "routine" && m.in_schema()).collect();
    if routines.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = Vec::with_capacity(routines.len());
    for m in &routines {
        names.push(format!("({}, {})", lit(&m.schema)?, lit(&m.name)?));
    }
    let shown = "CASE WHEN tn.nspname = 'pg_catalog' OR pg_catalog.format_type(a.t, NULL) LIKE '%.%' THEN pg_catalog.format_type(a.t, NULL) \
                 ELSE pg_catalog.quote_ident(tn.nspname) || '.' || pg_catalog.format_type(a.t, NULL) END";
    let sql = format!(
        "WITH f(s, n) AS (VALUES {}) \
         SELECT DISTINCT n.nspname::text, p.proname::text, coalesce((SELECT pg_catalog.string_agg({shown}, ', ' ORDER BY a.ord) \
           FROM pg_catalog.unnest(CASE WHEN p.prokind = 'p' AND p.proallargtypes IS NOT NULL THEN p.proallargtypes ELSE p.proargtypes::pg_catalog.oid[] END) \
             WITH ORDINALITY a(t, ord) JOIN pg_catalog.pg_type ty ON ty.oid = a.t JOIN pg_catalog.pg_namespace tn ON tn.oid = ty.typnamespace), '') \
         FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace JOIN f ON f.s = n.nspname AND f.n = p.proname",
        names.join(", ")
    );
    let there = rows(conn, &sql).await?;
    let mut out = Vec::new();
    for m in routines {
        let found = there.iter().any(|row| {
            let mut c = row.iter();
            let (Some(schema), Some(name), Some(args)) = (c.next(), c.next(), c.next()) else { return false };
            *schema == m.schema && *name == m.name && m.args.as_deref().is_none_or(|a| a == args.to_lowercase())
        });
        if found {
            out.push((m.schema.clone(), m.name.clone()));
        }
    }
    Ok(out)
}

/// Refuses when an object outside the file depends on one the file replaces: each is named,
/// with what it depends on.
async fn no_outside_dependents(conn: &dyn Connection, made: &[Made]) -> Result<(), Failed> {
    let found = outside_dependents(conn, made).await?;
    let Some(one) = found.first() else { return Ok(()) };
    let shown = one.schema.as_ref().map_or_else(|| one.name.clone(), |s| format!("{s}.{}", one.name));
    let misplaced = one.kind == "index" && made.iter().any(|m| m.on.is_some() && Some(&m.schema) == one.schema.as_ref() && m.name == one.name);
    if matches!(one.kind.as_str(), "partition" | "inheriting table")
        && made.iter().any(|m| m.class == "relation" && Some(&m.schema) == one.schema.as_ref() && m.name == one.name)
    {
        let how = if one.kind == "partition" { "a partition" } else { "an inheriting child" };
        let why = format!(
            "The table {shown} is {how} of {} in the database, which the file does not make: the replace would take it and its rows out of {}",
            one.depends_on, one.depends_on
        );
        return Err(refused(found, "detachFirst", why));
    }
    let why = if one.kind == "extension" {
        format!("The extension {shown} holds {}, which the file replaces: a replace never drops what an extension holds", one.depends_on)
    } else if misplaced {
        let why = format!(
            "The index {shown} is on {} in the database, and the file makes an index of that name on another table: rename or drop that index first",
            one.depends_on
        );
        return Err(refused(found, "renameIndex", why));
    } else {
        format!(
            "The {} {shown} depends on {}, which the file replaces, and is not in the file: export it with the rest, or drop it first",
            one.kind, one.depends_on
        )
    };
    Err(refused(found, "exportDependents", why))
}

/// The objects outside the file that depend on one the file replaces, at most 100, each with
/// what it depends on. What a `DROP` without `CASCADE` of the replaced objects removes is read
/// first: the objects the file replaces and, at any depth, everything that depends on one of
/// them automatically or internally (`pg_depend` types `a`, `i`, `P`, `S`; not a column's
/// dependency on its own table, such as a partition key's). Of that, only parts of
/// what the file makes may go: anything reached through an internal dependency (a table's TOAST
/// table, its row and array types, a key's index, an identity's sequence, a view's rule), and a
/// constraint, column default, trigger, policy or rule of a table that goes; an index,
/// statistics object, sequence or partition index only when the file makes it (a partition's
/// index also when the file makes its table). Everything else it would take along is named,
/// whatever its class (a partition in another schema, an owned sequence, an index or statistics
/// object the file does not make, a publication's hold on a table, a class dbee does not know).
/// Then what depends on any of it normally (a view, a rule, a foreign key, a column default, a
/// trigger, a policy, a routine with an SQL-standard body): the `DROP` would fail on it; a
/// constraint, default, trigger, policy or rule counts as its table's (a view as itself), and one
/// whose table goes is not named. Then an object the file replaces that belongs to an extension:
/// named as the extension.
pub(in crate::cmd::database) async fn outside_dependents(conn: &dyn Connection, made: &[Made]) -> Result<Vec<Dependent>, Failed> {
    let Some(list) = values(made)? else { return Ok(Vec::new()) };
    let mut found = elsewhere(conn, made).await?;
    let class = |name: &str| format!("'pg_catalog.{name}'::pg_catalog.regclass::pg_catalog.oid");
    let (rewrite, attrdef, constraint, trigger, policy, pgclass, pgtype) = (
        class("pg_rewrite"),
        class("pg_attrdef"),
        class("pg_constraint"),
        class("pg_trigger"),
        class("pg_policy"),
        class("pg_class"),
        class("pg_type"),
    );
    // What the DROPs remove: `c`, each row with the replaced object it comes from and whether it
    // was reached through an internal dependency on the way.
    let gone = format!(
        "WITH RECURSIVE f(s, n, k) AS (VALUES {list}), o AS ({SAME_NAMED}), \
         c(classid, objid, rootclass, rootid, edge, inside, depth) AS ( \
           SELECT o.classid, o.objid, o.classid, o.objid, 'n'::\"char\", false, 0 FROM o \
           UNION SELECT d.classid, d.objid, c.rootclass, c.rootid, d.deptype, c.inside OR d.deptype = 'i', c.depth + 1 FROM pg_catalog.pg_depend d \
             JOIN c ON c.classid = d.refclassid AND c.objid = d.refobjid WHERE d.deptype IN ('a', 'i', 'P', 'S') AND c.depth < 8 \
             AND NOT (d.classid = d.refclassid AND d.objid = d.refobjid))"
    );
    let taken = format!(
        "{gone} \
         SELECT DISTINCT i.type, coalesce(i.schema, ''), coalesce(i.name, i.identity), r.identity \
         FROM c, pg_catalog.pg_identify_object(c.classid, c.objid, 0) i, pg_catalog.pg_identify_object(c.rootclass, c.rootid, 0) r \
         WHERE c.depth > 0 \
           AND NOT EXISTS (SELECT 1 FROM o WHERE o.classid = c.classid AND o.objid = c.objid) \
           AND NOT EXISTS (SELECT 1 FROM c x WHERE x.classid = c.classid AND x.objid = c.objid AND x.inside) \
           AND c.classid NOT IN ({constraint}, {attrdef}, {trigger}, {policy}, {rewrite}) \
           AND NOT (c.classid = {pgclass} AND c.edge IN ('P', 'S') AND EXISTS (SELECT 1 FROM pg_catalog.pg_index x \
             JOIN o ON o.classid = {pgclass} AND o.objid = x.indrelid WHERE x.indexrelid = c.objid)) \
         ORDER BY 2, 3, 1, 4 LIMIT {REPLACES_LISTED}"
    );
    if found.len() < REPLACES_LISTED {
        found.extend(dependents(rows(conn, &taken).await?));
    }
    if found.len() < REPLACES_LISTED {
        let normal = format!(
            "{gone}, \
             g AS (SELECT DISTINCT classid, objid, rootclass, rootid FROM c), \
             d AS (SELECT g.rootclass, g.rootid, \
                 CASE d.classid \
                   WHEN {rewrite} THEN (SELECT r.ev_class FROM pg_catalog.pg_rewrite r WHERE r.oid = d.objid) \
                   WHEN {attrdef} THEN (SELECT a.adrelid FROM pg_catalog.pg_attrdef a WHERE a.oid = d.objid) \
                   WHEN {constraint} THEN (SELECT CASE WHEN c.conrelid <> 0::pg_catalog.oid THEN c.conrelid ELSE c.contypid END FROM pg_catalog.pg_constraint c WHERE c.oid = d.objid) \
                   WHEN {trigger} THEN (SELECT t.tgrelid FROM pg_catalog.pg_trigger t WHERE t.oid = d.objid) \
                   WHEN {policy} THEN (SELECT p.polrelid FROM pg_catalog.pg_policy p WHERE p.oid = d.objid) \
                   ELSE d.objid END AS owner, \
                 CASE \
                   WHEN d.classid IN ({rewrite}, {attrdef}, {trigger}, {policy}) THEN {pgclass} \
                   WHEN d.classid = {constraint} THEN (SELECT CASE WHEN c.conrelid <> 0::pg_catalog.oid THEN {pgclass} ELSE {pgtype} END FROM pg_catalog.pg_constraint c WHERE c.oid = d.objid) \
                   ELSE d.classid END AS ownerclass \
               FROM pg_catalog.pg_depend d JOIN g ON g.classid = d.refclassid AND g.objid = d.refobjid WHERE d.deptype = 'n') \
             SELECT DISTINCT i.type, coalesce(i.schema, ''), coalesce(i.name, i.identity), r.identity \
             FROM d, pg_catalog.pg_identify_object(d.ownerclass, d.owner, 0) i, pg_catalog.pg_identify_object(d.rootclass, d.rootid, 0) r \
             WHERE NOT EXISTS (SELECT 1 FROM c WHERE c.classid = d.ownerclass AND c.objid = d.owner) \
             ORDER BY 2, 3, 1, 4 LIMIT {REPLACES_LISTED}"
        );
        found.extend(dependents(rows(conn, &normal).await?));
    }
    if found.len() < REPLACES_LISTED {
        let members = format!(
            "WITH f(s, n, k) AS (VALUES {list}), o AS ({SAME_NAMED}) \
             SELECT DISTINCT 'extension', '', e.extname::text, i.identity FROM o \
             JOIN pg_catalog.pg_depend d ON d.classid = o.classid AND d.objid = o.objid AND d.deptype = 'e' \
             JOIN pg_catalog.pg_extension e ON e.oid = d.refobjid, pg_catalog.pg_identify_object(o.classid, o.objid, 0) i \
             ORDER BY 3, 4 LIMIT {REPLACES_LISTED}"
        );
        found.extend(dependents(rows(conn, &members).await?));
    }
    found.truncate(REPLACES_LISTED);
    Ok(found)
}

/// The relations of the database named as one the file makes that the replace would take from
/// a table the file does not make: a table that is a partition (`partition`) or an inheriting
/// child (`inheriting table`) of one, with that parent as `dependsOn`, whose rows it would take
/// out of the parent; and an index on another relation than the file makes it on (an index of a
/// table the file does not make, a constraint's index, an index of a materialized view), with
/// that relation as `dependsOn`, which the file's drop of its own index would take. At most
/// REPLACES_LISTED.
async fn elsewhere(conn: &dyn Connection, made: &[Made]) -> Result<Vec<Dependent>, Failed> {
    let mut found = Vec::new();
    if let Some(list) = values(made)? {
        // A table of the file that is a partition or child of a table the file does not make.
        let sql = format!(
            "WITH f(s, n, k) AS (VALUES {list}) \
             SELECT DISTINCT CASE WHEN c.relispartition THEN 'partition' ELSE 'inheriting table' END, n.nspname::pg_catalog.text, \
               c.relname::pg_catalog.text, pn.nspname::pg_catalog.text || '.' || p.relname::pg_catalog.text \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN f ON f.s = n.nspname AND f.n = c.relname AND f.k = 'relation' \
             JOIN pg_catalog.pg_inherits i ON i.inhrelid = c.oid JOIN pg_catalog.pg_class p ON p.oid = i.inhparent \
             JOIN pg_catalog.pg_namespace pn ON pn.oid = p.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'f') AND NOT EXISTS (SELECT 1 FROM f g WHERE g.s = pn.nspname AND g.n = p.relname AND g.k = 'relation') \
             ORDER BY 2, 3, 4 LIMIT {REPLACES_LISTED}"
        );
        found = dependents(rows(conn, &sql).await?);
    }
    let mut out = Vec::new();
    for m in made.iter().filter(|m| m.class == "relation" && m.in_schema()) {
        if let Some(on) = &m.on {
            out.push(format!("({}, {}, {})", lit(&m.schema)?, lit(&m.name)?, lit(on)?));
        }
    }
    if out.is_empty() || found.len() >= REPLACES_LISTED {
        return Ok(found);
    }
    let sql = format!(
        "WITH f(s, n, t) AS (VALUES {}) \
         SELECT DISTINCT 'index', n.nspname::pg_catalog.text, c.relname::pg_catalog.text, tn.nspname::pg_catalog.text || '.' || t.relname::pg_catalog.text \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN f ON f.s = n.nspname AND f.n = c.relname \
         JOIN pg_catalog.pg_index x ON x.indexrelid = c.oid JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
         JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
         WHERE tn.nspname <> f.s OR t.relname <> f.t \
         ORDER BY 2, 3, 4 LIMIT {REPLACES_LISTED}",
        out.join(", ")
    );
    found.extend(dependents(rows(conn, &sql).await?));
    found.truncate(REPLACES_LISTED);
    Ok(found)
}

/// The owners and rights of the database's objects that the file's objects replace, which a
/// replace does not set again (Keep owners is off): each object whose owner is not the importing
/// account, that has grants beyond its owner's (a grant on one of a table's columns among them,
/// as `<role> <privilege> (<column>)`), or that lacks a right the server gives PUBLIC by default
/// on a new object of its kind (EXECUTE on a routine, USAGE on a type), which the replace gives
/// back; at most REPLACES_LISTED; a routine is named with its argument types (`sc.f(integer)`).
pub(in crate::cmd::database) async fn lost(conn: &dyn Connection, made: &[Made]) -> Result<Vec<Lost>, Failed> {
    let Some(list) = values(made)? else { return Ok(Vec::new()) };
    let class = |name: &str| format!("'pg_catalog.{name}'::pg_catalog.regclass::pg_catalog.oid");
    let role = "CASE WHEN a.grantee = 0::pg_catalog.oid THEN 'PUBLIC' ELSE a.grantee::pg_catalog.regrole::text END";
    let sql = format!(
        "WITH f(s, n, k) AS (VALUES {list}), o AS ({SAME_NAMED}), \
         x AS (SELECT o.classid, o.objid, c.relowner AS owner, c.relacl AS acl, NULL::\"char\" AS dk FROM o JOIN pg_catalog.pg_class c ON o.classid = {pgclass} AND c.oid = o.objid \
           UNION ALL SELECT o.classid, o.objid, p.proowner, p.proacl, 'f' FROM o JOIN pg_catalog.pg_proc p ON o.classid = {pgproc} AND p.oid = o.objid \
           UNION ALL SELECT o.classid, o.objid, t.typowner, t.typacl, 'T' FROM o JOIN pg_catalog.pg_type t ON o.classid = {pgtype} AND t.oid = o.objid AND t.typrelid = 0::pg_catalog.oid), \
         y AS (SELECT x.classid, x.objid, x.owner, \
           x.owner <> (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = current_user) AS other, \
           coalesce((SELECT pg_catalog.string_agg(g, ', ' ORDER BY g) FROM ( \
               SELECT {role} || ' ' || a.privilege_type AS g FROM pg_catalog.aclexplode(x.acl) a WHERE a.grantee <> x.owner \
               UNION ALL SELECT {role} || ' ' || a.privilege_type || ' (' || t.attname::text || ')' \
                 FROM pg_catalog.pg_attribute t, pg_catalog.aclexplode(t.attacl) a \
                 WHERE x.classid = {pgclass} AND t.attrelid = x.objid AND t.attnum > 0 AND NOT t.attisdropped AND a.grantee <> x.owner) q), '') AS grants, \
           coalesce((SELECT pg_catalog.string_agg('PUBLIC ' || d.privilege_type, ', ' ORDER BY d.privilege_type) \
             FROM pg_catalog.aclexplode(pg_catalog.acldefault(x.dk, x.owner)) d \
             WHERE x.dk IS NOT NULL AND x.acl IS NOT NULL AND d.grantee = 0::pg_catalog.oid \
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.aclexplode(x.acl) a WHERE a.grantee = 0::pg_catalog.oid AND a.privilege_type = d.privilege_type)), '') AS back \
           FROM x) \
         SELECT i.type, coalesce(i.schema || '.' || i.name, i.identity), y.owner::pg_catalog.regrole::text, y.grants, y.back, y.other::text \
         FROM y, pg_catalog.pg_identify_object(y.classid, y.objid, 0) i \
         WHERE i.schema IS NOT NULL AND (y.other OR y.grants <> '' OR y.back <> '') \
         ORDER BY 2, 1 LIMIT {REPLACES_LISTED}",
        pgclass = class("pg_class"),
        pgproc = class("pg_proc"),
        pgtype = class("pg_type"),
    );
    Ok(rows(conn, &sql)
        .await?
        .into_iter()
        .filter_map(|row| {
            let mut c = row.into_iter();
            let (kind, object, owner, grants, back, other) = (c.next()?, c.next()?, c.next()?, c.next()?, c.next()?, c.next()?);
            let list = |v: &str| v.split(", ").filter(|g| !g.is_empty()).map(str::to_owned).collect::<Vec<_>>();
            let (grants, gives_back) = (list(&grants), list(&back));
            let other = other == "true";
            let message = lost_words(&kind, &object, &owner, other, &grants, &gives_back);
            // The importing account's own object keeps its owner: only an owner it loses is named.
            let owner = if other { owner } else { String::new() };
            Some(Lost { kind, object, owner, grants, gives_back, message })
        })
        .collect())
}

/// What a replace does to `object`'s owner and rights, in words.
fn lost_words(kind: &str, object: &str, owner: &str, other_owner: bool, grants: &[String], gives_back: &[String]) -> String {
    let mut said = Vec::new();
    if other_owner {
        said.push(format!("it is made again owned by the importing account, not {owner}"));
    }
    if !grants.is_empty() {
        said.push(format!("its grants ({}) are not made again", grants.join(", ")));
    }
    if !gives_back.is_empty() {
        said.push(format!(
            "the replace gives {} back: that right was revoked, and the {kind} is made again with the server's default rights",
            gives_back.join(", ")
        ));
    }
    format!("The replace makes {object} again: {}.", said.join("; "))
}

/// `(kind, schema, name, depends on)` rows as the objects a refusal names.
fn dependents(rows: Vec<Vec<String>>) -> Vec<Dependent> {
    rows.into_iter()
        .filter_map(|row| {
            let mut c = row.into_iter();
            let (kind, schema, name, depends_on) = (c.next()?, c.next()?, c.next()?, c.next()?);
            Some(Dependent { kind, schema: (!schema.is_empty()).then_some(schema), name, depends_on, change: None })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use dbee_core::{Catalog, ResultSet};
    use dbee_driver::{ApplyError, ApplyGate, BoxFuture, Cancel, Connection, DbError, DbFuture, Limits, ServerInfo, TransactionState};
    use dbee_sql::Dialect;

    use crate::turns::tests::Quick;

    /// A connection whose every query answers a page the driver cut before its first row, as it
    /// cuts a row larger than a page's bytes.
    #[derive(Default)]
    struct CutPage(Quick);

    impl Connection for CutPage {
        fn info(&self) -> &ServerInfo {
            self.0.info()
        }
        fn dialect(&self) -> Dialect {
            Dialect::Postgres
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn canceller(&self) -> std::sync::Arc<dyn Cancel> {
            self.0.canceller()
        }
        fn run<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet> {
            self.run_untyped(sql, limits)
        }
        fn run_untyped<'a>(&'a self, _: &'a str, _: Limits) -> DbFuture<'a, ResultSet> {
            Box::pin(async { Ok(ResultSet { complete: false, ..ResultSet::default() }) })
        }
        fn scalar_u64<'a>(&'a self, _: &'a str) -> DbFuture<'a, u64> {
            Box::pin(async { Err(DbError::Other("not in this test".into())) })
        }
        fn load_catalog(&self) -> DbFuture<'_, Catalog> {
            Box::pin(async { Ok(Catalog::default()) })
        }
        fn apply<'a>(&'a self, _: &'a [String], _: &'a ApplyGate) -> BoxFuture<'a, Result<u64, ApplyError>> {
            Box::pin(async { Err(ApplyError { index: 0, error: DbError::Other("not in this test".into()) }) })
        }
        fn transaction(&self) -> BoxFuture<'_, TransactionState> {
            Box::pin(async { TransactionState::Idle })
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    /// A page cut before its first row (one catalog row larger than a page) refuses the replace;
    /// it never reads as the end of what goes with the tables.
    #[test]
    fn a_page_cut_before_its_first_row_refuses_the_replace() {
        let set = [super::super::Rel { oid: "16384".into(), schema: "sc".into(), name: "t".into(), kind: "r".into() }];
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let read = rt.block_on(super::gone(&CutPage::default(), &set, &[]));
        let Err(e) = read else { panic!("a cut page was read as the end") };
        let e = &e.0.0;
        assert_eq!(e.code(), "replaceRefused", "{e}");
        assert_eq!(e.data()["whatToDo"]["code"], "importIntoNew", "{e} {}", e.data());
    }
}
