//! What every replace on PostgreSQL does before it changes anything, inside its own transaction:
//! it takes the locks of what it replaces, saying in its progress what it waits for, so that
//! another session's writes can neither run beside the replace nor commit after it; and it reads
//! again what the user confirmed (`inspectFile`'s `replaces`), refusing when it is not the same.
//!
//! Each lock is first tried for a moment (`lock_timeout`); when another session holds it, the
//! progress names what the import waits for (`waiting for another session to release sc.t`) and
//! the import waits without a limit, until that session ends or the user cancels.

use dbee_driver::transfer::Progress;
use dbee_driver::{Connection, DbError};

use crate::cmd::database::{Dependent, FileStamp, OnTable, REPLACES_LISTED, Replaces};
use crate::jobs::Stop;
use crate::transfers::{Failed, cancelled, db_failed};

/// How long a lock is tried before the progress says the import waits for it.
const TRY_LOCK: &str = "SET LOCAL lock_timeout = '100ms'";

/// The words of the progress's object while the import waits for `what`.
pub(super) fn waiting_for(what: &str) -> String {
    format!("waiting for another session to release {what}")
}

/// Opens dbee's transaction on `conn` (its session told to notice a lost client, where the
/// server knows how).
pub(super) async fn begin(conn: &dyn Connection) -> Result<(), Failed> {
    // 14 and newer; an older server refuses the name, outside any transaction.
    let _ = conn.import_statement(b"SET client_connection_check_interval = 1000").await;
    run(conn, "BEGIN").await
}

/// Runs each of `steps` (`(statement, what it locks as the user reads it)`) in the open
/// transaction, waiting for another session's lock as the module says; a cancel ends the wait.
pub(super) async fn take(conn: &dyn Connection, steps: &[(String, String)], stop: &Stop, progress: &Progress) -> Result<(), Failed> {
    run(conn, TRY_LOCK).await?;
    for (sql, what) in steps {
        if stop.is_set() {
            return Err(cancelled().into());
        }
        run(conn, "SAVEPOINT dbee_lock").await?;
        match cancellable(conn, sql, stop).await {
            Ok(()) => {}
            Err(DbError::Server(e)) if e.code == "55P03" && !stop.is_set() => {
                run(conn, "ROLLBACK TO SAVEPOINT dbee_lock").await?;
                run(conn, "SET LOCAL lock_timeout = 0").await?;
                progress.set_object(Some(waiting_for(what)));
                let waited = cancellable(conn, sql, stop).await;
                progress.set_object(None);
                waited.map_err(|e| failed(&e, stop))?;
                run(conn, TRY_LOCK).await?;
            }
            Err(e) => return Err(failed(&e, stop)),
        }
        run(conn, "RELEASE SAVEPOINT dbee_lock").await?;
    }
    // The file's own statements wait as long as another session holds what they need: the user
    // sees the import and cancels it.
    run(conn, "SET LOCAL lock_timeout = 0").await
}

/// `sql` on `conn`, cancelled on the server when `stop` is set while it runs.
async fn cancellable(conn: &dyn Connection, sql: &str, stop: &Stop) -> Result<(), DbError> {
    let mut running = std::pin::pin!(conn.import_statement(sql.as_bytes()));
    let r = tokio::select! {
        biased;
        r = &mut running => r,
        () = stop.stopped() => {
            if conn.canceller().cancel().await.is_err() {
                log::info!("a cancel request was not delivered");
            }
            running.await
        }
    };
    r.map(|_| ())
}

fn failed(e: &DbError, stop: &Stop) -> Failed {
    if stop.is_set() { cancelled().into() } else { db_failed(e).into() }
}

async fn run(conn: &dyn Connection, sql: &str) -> Result<(), Failed> {
    conn.import_statement(sql.as_bytes()).await.map(|_| ()).map_err(|e| db_failed(&e).into())
}

/// The most inspections a session keeps to say what differs when a confirmed replace finds the
/// database changed.
const KEPT_INSPECTIONS: usize = 8;

/// The last inspections' `replaces`, by token, newest last.
static KEPT: std::sync::Mutex<Vec<Replaces>> = std::sync::Mutex::new(Vec::new());

/// `r` with its token: a hash of everything else it says (FNV-1a, 64 bits, as hex), so that the
/// same database and file give the same token and any change of what it lists another.
pub(in crate::cmd::database) fn sealed(mut r: Replaces) -> Replaces {
    r.token = String::new();
    let text = serde_json::to_string(&r).unwrap_or_default();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    r.token = format!("{h:016x}");
    r
}

/// Keeps `r` among the last inspections.
pub(in crate::cmd::database) fn keep(r: &Replaces) {
    let mut kept = KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    kept.retain(|k| k.token != r.token);
    if kept.len() >= KEPT_INSPECTIONS {
        kept.remove(0);
    }
    kept.push(r.clone());
}

/// The inspection that gave `token`, if it is among the last ones.
fn kept(token: &str) -> Option<Replaces> {
    KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|k| k.token == token).cloned()
}

/// What differs between what the user confirmed (`was`) and what the database holds now
/// (`now`): each relation, trigger, rule, policy, object and refusal one of them lists and the
/// other not, with `change` `new` (only now) or `gone` (only then); at most REPLACES_LISTED.
fn differs(was: &Replaces, now: &Replaces) -> Vec<Dependent> {
    let mut out = Vec::new();
    let mut lists = |kind: &str, a: Vec<(Option<String>, String, String)>, b: Vec<(Option<String>, String, String)>| {
        for (change, from, to) in [("new", &b, &a), ("gone", &a, &b)] {
            for item in from.iter().filter(|i| !to.contains(i)) {
                out.push(Dependent {
                    kind: kind.into(),
                    schema: item.0.clone(),
                    name: item.1.clone(),
                    depends_on: item.2.clone(),
                    change: Some(change.into()),
                });
            }
        }
    };
    let split = |shown: &str| match shown.split_once('.') {
        Some((s, n)) => (Some(s.to_owned()), n.to_owned(), String::new()),
        None => (None, shown.to_owned(), String::new()),
    };
    let names = |v: &[String]| v.iter().map(|x| split(x.as_str())).collect::<Vec<_>>();
    let on =
        |v: &[OnTable]| v.iter().map(|o| (o.table.split_once('.').map(|(s, _)| s.to_owned()), o.name.clone(), o.table.clone())).collect::<Vec<_>>();
    lists("table", names(&was.rows_of), names(&now.rows_of));
    lists("trigger", on(&was.triggers), on(&now.triggers));
    lists("rule", on(&was.rules), on(&now.rules));
    lists("policy", on(&was.policies), on(&now.policies));
    lists("object", names(was.objects.as_deref().unwrap_or(&[])), names(now.objects.as_deref().unwrap_or(&[])));
    lists("existing object", names(was.existed.as_deref().unwrap_or(&[])), names(now.existed.as_deref().unwrap_or(&[])));
    let refused =
        |v: &Option<Vec<Dependent>>| v.iter().flatten().map(|d| (d.schema.clone(), d.name.clone(), d.depends_on.clone())).collect::<Vec<_>>();
    lists("refused", refused(&was.refused), refused(&now.refused));
    let lost = |v: &Option<Vec<super::super::Lost>>| {
        v.iter().flatten().map(|l| (split(&l.object).0, split(&l.object).1, format!("{} {}", l.owner, l.grants.join(", ")))).collect::<Vec<_>>()
    };
    lists("owner or grants", lost(&was.lost), lost(&now.lost));
    let gone = |v: &Option<Vec<super::super::Gone>>| {
        v.iter()
            .flatten()
            .map(|g| (split(&g.table).0, format!("{} {}", g.kind, g.name.as_deref().unwrap_or("")).trim_end().to_owned(), g.table.clone()))
            .collect::<Vec<_>>()
    };
    lists("gone with its table", gone(&was.gone), gone(&now.gone));
    out.truncate(REPLACES_LISTED);
    out
}

/// The file at `path` as it is now: its length, modification time and a hash of its bytes
/// (FNV-1a, 64 bits, as hex), read in pieces; `None` when it cannot be read.
pub(in crate::cmd::database) async fn stamp(path: &std::path::Path) -> Option<FileStamp> {
    let path = path.to_owned();
    let read = tokio::task::spawn_blocking(move || -> Option<FileStamp> {
        use std::io::Read;
        let mut f = std::fs::File::open(&path).ok()?;
        let modified = f
            .metadata()
            .ok()?
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut length: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            for b in buf.get(..n)? {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            length = length.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        }
        Some(FileStamp { length, modified, hash: format!("{h:016x}") })
    });
    read.await.ok().flatten()
}

/// `r` with the stamp of the file at `path` ([`stamp`]).
pub(in crate::cmd::database) async fn stamped(r: Replaces, path: &std::path::Path) -> Replaces {
    Replaces { file: stamp(path).await, ..r }
}

/// Refuses unless `now` (what the replace reads in its transaction, `None` when it could not be
/// read) gives the token the user confirmed; the refusal names what differs when dbee still has
/// the inspection that gave the token.
pub(super) fn confirm(token: &str, now: Option<Replaces>) -> Result<(), Failed> {
    let now = now.map(sealed);
    if now.as_ref().is_some_and(|n| n.token == token) {
        return Ok(());
    }
    let was = kept(token);
    let objects = match (&was, &now) {
        (Some(was), Some(now)) => differs(was, now),
        _ => Vec::new(),
    };
    let why = if matches!((&was, &now), (Some(was), Some(now)) if was.file != now.file) {
        "The file changed on disk since it was inspected, so the replace would not run what was confirmed: inspect the file again and confirm what it shows"
    } else {
        "The database changed since the file was inspected, so the replace would not do what was confirmed: inspect the file again and confirm what it shows"
    };
    let why = why.to_owned();
    Err(super::refused(objects, "changedSinceInspected", why))
}
