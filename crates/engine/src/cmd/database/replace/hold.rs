//! What every replace on PostgreSQL does before it changes anything, inside its own transaction:
//! it takes the locks of what it replaces, saying in its progress what it waits for, so that
//! another session's writes can neither run beside the replace nor commit after it; and it reads
//! again what the user confirmed (`inspectFile`'s `replaces`), refusing when it is not the same.
//!
//! Each lock is first tried for a moment (`lock_timeout`); when another session holds it, the
//! progress names what the import waits for (`waiting for another session to release sc.t`) and
//! the import waits without a limit, until that session ends or the user cancels.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
    let read = tokio::task::spawn_blocking(move || hashed(&path, &AtomicBool::new(false)));
    read.await.ok().flatten().map(|s| s.stamp)
}

/// A file's stamp ([`stamp`]) with what the system said of the file as its bytes began to be
/// read ([`Seen`]).
#[derive(Clone, Debug)]
pub(in crate::cmd::database) struct Stamped {
    pub stamp: FileStamp,
    seen: Seen,
}

/// What every write to a file moves and a user cannot put back, read from its handle: on Unix
/// its device, inode, length, and its modification and change times to the nanosecond (a write
/// sets the change time to the clock, and no call sets it back); elsewhere its length and
/// modification time to the nanosecond.
type Seen = [i128; 7];

fn seen_of(meta: &std::fs::Metadata) -> Seen {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        [
            i128::from(meta.dev()),
            i128::from(meta.ino()),
            i128::from(meta.size()),
            i128::from(meta.mtime()),
            i128::from(meta.mtime_nsec()),
            i128::from(meta.ctime()),
            i128::from(meta.ctime_nsec()),
        ]
    }
    #[cfg(not(unix))]
    {
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(-1, |d| i128::try_from(d.as_nanos()).unwrap_or(-1));
        [0, 0, i128::from(meta.len()), modified, 0, 0, 0]
    }
}

/// [`stamp`], read before the replace takes its first lock: a cancel ends it at once, and the
/// reading stops at its next piece. Under the locks, [`stamped_as`] compares what the system
/// says of the file then with what it said as the reading began ([`Seen`]).
pub(super) async fn stamp_until_stopped(path: &std::path::Path, stop: &Stop) -> Result<Option<Stamped>, Failed> {
    let quit = Arc::new(AtomicBool::new(false));
    let (path, reader_quit) = (path.to_owned(), Arc::clone(&quit));
    let read = tokio::task::spawn_blocking(move || hashed(&path, &reader_quit));
    tokio::select! {
        read = read => Ok(read.ok().flatten()),
        () = stop.stopped() => {
            quit.store(true, Ordering::Relaxed);
            Err(cancelled().into())
        }
    }
}

/// The length and modification time of the file at `path`, `None` when it cannot be read.
fn length_and_time(f: &std::fs::File) -> Option<(u64, Option<u64>)> {
    let meta = f.metadata().ok()?;
    let modified =
        meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    Some((meta.len(), modified))
}

/// The stamp of the file at `path`, with what the system said of the file before its first byte
/// was read; `None` when it cannot be read or `quit` is set meanwhile.
fn hashed(path: &std::path::Path, quit: &AtomicBool) -> Option<Stamped> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let seen = seen_of(&f.metadata().ok()?);
    let (_, modified) = length_and_time(&f)?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut length: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if quit.load(Ordering::Relaxed) {
            return None;
        }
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
    Some(Stamped { stamp: FileStamp { length, modified, hash: format!("{h:016x}") }, seen })
}

/// `r` with the stamp of the file at `path` ([`stamp`]).
pub(in crate::cmd::database) async fn stamped(r: Replaces, path: &std::path::Path) -> Replaces {
    Replaces { file: stamp(path).await, ..r }
}

/// `r` with `before`, the stamp read before the locks ([`stamp_until_stopped`]), when the system
/// says of the file at `path` what it said as that reading began ([`Seen`]: no write since);
/// else with its length and modification time as they are now and no hash, which no token
/// gives.
pub(super) fn stamped_as(r: Replaces, before: Option<&Stamped>, path: &std::path::Path) -> Replaces {
    let now = std::fs::File::open(path).ok().and_then(|f| {
        let seen = seen_of(&f.metadata().ok()?);
        Some((length_and_time(&f)?, seen))
    });
    let file = match (before, now) {
        (Some(b), Some((_, seen))) if b.seen == seen => Some(b.stamp.clone()),
        (_, Some(((length, modified), _))) => Some(FileStamp { length, modified, hash: String::new() }),
        (_, None) => None,
    };
    Replaces { file, ..r }
}

/// `inner` with one more question before `COMMIT`: whether the system still says of the file at
/// `path` what it said as its stamp's hash began ([`Seen`]). A write while the run read it (or
/// while `pg_restore` read it) moves its change time: the run rolls back.
pub(super) struct Unchanged<'a> {
    pub inner: &'a mut dyn dbee_dump::exec::Filter,
    pub before: Option<&'a Stamped>,
    pub path: &'a std::path::Path,
}

impl dbee_dump::exec::Filter for Unchanged<'_> {
    fn statement(&mut self, st: &dbee_sql::splitter::Statement) -> dbee_sql::dumpfilter::Verdict {
        self.inner.statement(st)
    }
    fn line(&mut self, l: &dbee_sql::splitter::Line) -> dbee_sql::dumpfilter::Verdict {
        self.inner.line(l)
    }
    fn before_commit(&mut self) -> Vec<(u64, Vec<u8>)> {
        self.inner.before_commit()
    }
    fn session(&mut self, sql_mode: &str, charsets: &[&str]) -> Result<(), String> {
        self.inner.session(sql_mode, charsets)
    }
    fn file_unchanged(&mut self) -> bool {
        let Some(before) = self.before else { return false };
        let now = std::fs::File::open(self.path).ok().and_then(|f| f.metadata().ok()).map(|m| seen_of(&m));
        self.inner.file_unchanged() && now == Some(before.seen)
    }
}

/// Refuses unless `now` (what the replace reads in its transaction, `None` when it could not be
/// read) gives the token the user confirmed; the refusal names what differs when dbee still has
/// the inspection that gave the token.
pub(super) fn confirm(token: &str, now: Option<Replaces>) -> Result<(), Failed> {
    // No token: a caller that did not inspect; nothing to compare.
    if token.is_empty() {
        return Ok(());
    }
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
        "The file was touched or rewritten since it was inspected, so the replace would not run what was confirmed: inspect the file again and confirm what it shows"
    } else {
        "The database changed since the file was inspected, so the replace would not do what was confirmed: inspect the file again and confirm what it shows"
    };
    let why = why.to_owned();
    Err(super::refused(objects, "changedSinceInspected", why))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stamp a replace reads before its locks ends at a cancel, long before a large file is
    /// read whole; under the locks only the length and time are compared, and a file whose length
    /// changed gives no hash.
    #[tokio::test]
    async fn a_cancel_ends_the_stamp_of_a_large_file_at_once() {
        let dir = std::env::temp_dir().join(format!("dbee-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("large.sql");
        std::fs::File::create(&path).unwrap().set_len(1 << 30).unwrap();
        let stop = Arc::new(Stop::default());
        let stopper = Arc::clone(&stop);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            stopper.stop();
        });
        let started = std::time::Instant::now();
        let ended = stamp_until_stopped(&path, &stop).await;
        assert!(ended.is_err(), "not cancelled: {:?}", ended.ok());
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "{:?}", started.elapsed());

        let small = dir.join("small.sql");
        std::fs::write(&small, "x").unwrap();
        let before = stamp_until_stopped(&small, &Stop::default()).await.ok().flatten().unwrap();
        let same = stamped_as(Replaces::default(), Some(&before), &small).file.unwrap();
        assert_eq!(same, before.stamp);
        // The same length, its modification time given back: the write is seen all the same.
        let modified = std::fs::metadata(&small).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&small, "z").unwrap();
        std::fs::File::options().write(true).open(&small).unwrap().set_modified(modified).unwrap();
        let rewritten = stamped_as(Replaces::default(), Some(&before), &small).file.unwrap();
        assert_eq!((rewritten.length, rewritten.hash.as_str()), (1, ""));
        std::fs::write(&small, "xy").unwrap();
        let changed = stamped_as(Replaces::default(), Some(&before), &small).file.unwrap();
        assert_eq!((changed.length, changed.hash.as_str()), (2, ""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
