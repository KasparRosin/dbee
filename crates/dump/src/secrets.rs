//! The per-run folder and the password files.
//!
//! The password never goes on a command line, into a tool's environment or into a log: it goes in a
//! file in a run folder named `dbee-<pid>-<16 hex>`, removed when the run ends ([`RunDir`]'s
//! `Drop`) and, after a crash, by the next run's sweep ([`RunDir::sweep_others`]). Where the folder
//! is made ([`run_base`]) and who else may read it differ by system:
//!
//! - Linux, macOS and FreeBSD: in the OS temp folder. The folder is 0700 and each file 0600,
//!   whatever the umask, so only the user (and root) can read them.
//! - Windows: in `%LOCALAPPDATA%\dbee\run` (the temp folder when `LOCALAPPDATA` is not set, as
//!   for some service accounts). dbee sets no access list: the folder takes the one Windows gives
//!   the user's profile, which lets in the user, SYSTEM and the administrators. Never run on
//!   Windows so far: untested.
//!
//! - Postgres: `PGPASSFILE=<folder>/pgpass`, one line `*:*:*:*:<password>` with `\` and `:`
//!   escaped.
//! - MySQL and MariaDB: `--defaults-file=<folder>/my.cnf` as the first argument, `[client]` and
//!   `password="…"` with MySQL's option-file escapes, and
//!   `MYSQL_TEST_LOGIN_FILE=<folder>/empty`, so `~/.mylogin.cnf` cannot weigh in. Never
//!   `MYSQL_PWD`: it makes the MariaDB 13 client turn certificate verification off
//!   (it calls such a login passwordless; an option file keeps verification on).
//!
//! Each folder holds a `lock` file its process keeps locked while the folder is in use. The sweep
//! removes a folder only when it is a real folder (not a link), named exactly by the pattern,
//! holding only these files and `pg_restore`'s lists of picked tables (regular files, not links),
//! its lock is free (its process is gone, whatever its pid was reused for), and it is at least ten
//! seconds old (a younger one's process may not have locked it yet: it does so right after making
//! it). On Unix it must also be this user's and closed to others; Windows has no such check.

use std::fs::File;
use std::path::{Path, PathBuf};

/// The lock file each run folder holds, locked by its process while the folder is in use.
const LOCK: &str = "lock";
/// The Postgres password file.
const PGPASS: &str = "pgpass";
/// The MySQL/MariaDB option file with the password.
const MY_CNF: &str = "my.cnf";
/// The empty login-path file (`MYSQL_TEST_LOGIN_FILE`).
const EMPTY: &str = "empty";
/// The TLS bridge's one-run CA certificate (never its key).
const BRIDGE_CA: &str = "bridge-ca.pem";
/// Every fixed name a run folder may hold; besides them, lists of picked tables ([`is_list_name`]).
const OWN_FILES: [&str; 5] = [LOCK, PGPASS, MY_CNF, EMPTY, BRIDGE_CA];
/// The most files a run folder the sweep removes may hold.
const FILES_MAX: usize = 16;

/// The folders' name prefix.
const PREFIX: &str = "dbee-";
/// The most bytes of a password written to a file: MySQL reads an option file's line into 4 KiB.
pub const PASSWORD_MAX: usize = 1024;
/// The most entries of the temp folder the sweep looks at.
const SWEEP_SCAN_MAX: usize = 10_000;
/// A run folder whose lock is free, or not made yet, is swept only once it is this old: a younger
/// one's process may be between making it and locking it, which takes milliseconds. Short, so a
/// dead run's password file does not wait long for the next run's sweep.
const UNLOCKED_AGE: std::time::Duration = std::time::Duration::from_secs(10);

/// Why a password file could not be made.
#[derive(Debug)]
pub enum SecretError {
    /// The password holds what the file cannot carry: a line break or NUL (pgpass), NUL (my.cnf).
    Unfit,
    /// The password is longer than [`PASSWORD_MAX`] bytes.
    TooLong,
    Io(std::io::Error),
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretError::Unfit => f.write_str("the password holds a line break or a NUL character, which the tool's password file cannot carry"),
            SecretError::TooLong => write!(f, "the password is longer than {PASSWORD_MAX} bytes, more than the tool's password file can carry"),
            SecretError::Io(e) => write!(f, "the run's private folder could not be written: {e}"),
        }
    }
}

impl std::error::Error for SecretError {}

impl From<std::io::Error> for SecretError {
    fn from(e: std::io::Error) -> Self {
        SecretError::Io(e)
    }
}

/// The pgpass line for `password`, newline included: every host, port, database and user, with
/// `\` and `:` escaped (libpq's rule).
pub fn pgpass_line(password: &str) -> Result<String, SecretError> {
    fit(password, &['\n', '\r', '\0'])?;
    let mut line = String::from("*:*:*:*:");
    for c in password.chars() {
        if matches!(c, '\\' | ':') {
            line.push('\\');
        }
        line.push(c);
    }
    line.push('\n');
    Ok(line)
}

/// The option file for `password`: `[client]` (read by `mysqldump` and `mariadb-dump`) and
/// `password="…"` with MySQL's escapes (`\\`, `\"`, `\n`, `\r`, `\t`, `\b`).
pub fn my_cnf_text(password: &str) -> Result<String, SecretError> {
    fit(password, &['\0'])?;
    let mut text = String::from("[client]\npassword=\"");
    for c in password.chars() {
        match c {
            '\\' => text.push_str("\\\\"),
            '"' => text.push_str("\\\""),
            '\n' => text.push_str("\\n"),
            '\r' => text.push_str("\\r"),
            '\t' => text.push_str("\\t"),
            '\u{8}' => text.push_str("\\b"),
            c => text.push(c),
        }
    }
    text.push_str("\"\n");
    Ok(text)
}

fn fit(password: &str, refused: &[char]) -> Result<(), SecretError> {
    if password.len() > PASSWORD_MAX {
        return Err(SecretError::TooLong);
    }
    if password.contains(refused) {
        return Err(SecretError::Unfit);
    }
    Ok(())
}

/// A run's private folder; removed on drop.
#[derive(Debug)]
pub struct RunDir {
    path: PathBuf,
    /// Held locked while the folder lives; `None` only during drop.
    lock: Option<File>,
}

/// How many names are tried before giving up (a name taken is only ever a collision or someone
/// else's folder).
const CREATE_TRIES: usize = 8;

impl RunDir {
    /// A new folder `dbee-<pid>-<16 hex>` in `base` (the OS temp folder; tests use one under
    /// `target/`), mode 0700, with its lock held. `base` must exist; nothing in it is followed.
    pub fn create(base: &Path) -> Result<RunDir, SecretError> {
        let mut last = None;
        for _ in 0..CREATE_TRIES {
            let path = base.join(format!("{PREFIX}{}-{:016x}", std::process::id(), random_u64()));
            match private_dir(&path) {
                Ok(()) => {
                    // Made the folder: it is removed on every way out from here.
                    let mut dir = RunDir { path, lock: None };
                    let lock = new_private_file(&dir.path.join(LOCK))?;
                    lock.lock()?;
                    dir.lock = Some(lock);
                    return Ok(dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e.into()),
            }
        }
        Err(last.map_or(SecretError::Io(std::io::Error::other("no free name")), SecretError::Io))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the pgpass file (0600) and gives its path, for `PGPASSFILE`.
    pub fn pgpass(&self, password: &str) -> Result<PathBuf, SecretError> {
        self.write(PGPASS, pgpass_line(password)?.as_bytes())
    }

    /// Writes the option file (0600) and gives its path, for `--defaults-file`.
    pub fn my_cnf(&self, password: &str) -> Result<PathBuf, SecretError> {
        self.write(MY_CNF, my_cnf_text(password)?.as_bytes())
    }

    /// Writes the empty login-path file (0600) and gives its path, for `MYSQL_TEST_LOGIN_FILE`.
    pub fn empty_login_file(&self) -> Result<PathBuf, SecretError> {
        self.write(EMPTY, b"")
    }

    /// Where the bridge's CA certificate goes ([`RunDir::write_bridge_ca`]).
    pub fn bridge_ca(&self) -> PathBuf {
        self.path.join(BRIDGE_CA)
    }

    /// Writes the TLS bridge's one-run CA certificate (0600; never its key) and gives its path,
    /// [`RunDir::bridge_ca`], for the tool's `--ssl-ca`.
    pub fn write_bridge_ca(&self, pem: &str) -> Result<PathBuf, SecretError> {
        self.write(BRIDGE_CA, pem.as_bytes())
    }

    /// A path in the folder that is never made: libpq's certificate parameters point here when
    /// unused, so no file of the user's is read.
    pub fn unused(&self, name: &str) -> PathBuf {
        self.path.join(format!("unused-{name}"))
    }

    /// The `--use-list` file `pg_restore` reads for a pick of tables: a new file `name`, 0600.
    /// `name` is `picked-<n>.list` ([`is_list_name`]), which the sweep knows; any other is refused.
    pub fn write_list(&self, name: &str, text: &str) -> Result<PathBuf, SecretError> {
        if !is_list_name(name) {
            return Err(SecretError::Io(std::io::Error::other(format!("`{name}` is not a name of a list of picked tables"))));
        }
        self.write(name, text.as_bytes())
    }

    /// A new file `name` (never one already there), 0600, holding `bytes`.
    fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, SecretError> {
        let path = self.path.join(name);
        let mut file = new_private_file(&path)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        Ok(path)
    }

    /// Removes the run folders other dbee processes left beside this one (see the module's
    /// doc); gives how many it removed. Errors leave a folder in place.
    pub fn sweep_others(&self) -> usize {
        let Some(base) = self.path.parent() else { return 0 };
        let Ok(own) = std::fs::symlink_metadata(&self.path) else { return 0 };
        let Ok(entries) = std::fs::read_dir(base) else { return 0 };
        let mut removed = 0;
        for entry in entries.take(SWEEP_SCAN_MAX).flatten() {
            let path = entry.path();
            if path == self.path || !entry.file_name().to_str().is_some_and(is_run_name) {
                continue;
            }
            if sweep_one(&path, &own) {
                removed += 1;
            }
        }
        removed
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        // Windows cannot remove an open file: the lock goes first.
        drop(self.lock.take());
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The folder run folders are made in: the OS temp folder; on Windows `%LOCALAPPDATA%\dbee\run`,
/// made when missing, since `%TEMP%` may be a folder other users can read (`C:\Temp`) and dbee
/// sets no access list. Without an absolute `LOCALAPPDATA`, the temp folder. A folder that cannot
/// be made fails the run's [`RunDir::create`].
pub fn run_base() -> PathBuf {
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).filter(|p| p.is_absolute()) {
        let base = local.join("dbee").join("run");
        let _ = std::fs::create_dir_all(&base);
        return base;
    }
    std::env::temp_dir()
}

/// `picked-<n>.list`, `n` up to 20 digits: a list of picked tables ([`RunDir::write_list`]).
fn is_list_name(name: &str) -> bool {
    name.strip_prefix("picked-")
        .and_then(|rest| rest.strip_suffix(".list"))
        .is_some_and(|n| (1..=20).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `dbee-<pid>-<16 lowercase hex>`, the pid all digits.
fn is_run_name(name: &str) -> bool {
    let Some((pid, hex)) = name.strip_prefix(PREFIX).and_then(|r| r.split_once('-')) else { return false };
    (1..=10).contains(&pid.len())
        && pid.bytes().all(|b| b.is_ascii_digit())
        && hex.len() == 16
        && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Removes `path` when it is a dead run folder of the user who owns `own`; `true` when it did.
fn sweep_one(path: &Path, own: &std::fs::Metadata) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
    if !meta.file_type().is_dir() || !same_owner_private(&meta, own) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(path) else { return false };
    let mut names = Vec::new();
    for entry in entries.take(FILES_MAX + 1) {
        let Ok(entry) = entry else { return false };
        let Some(name) = entry.file_name().to_str().filter(|n| OWN_FILES.contains(n) || is_list_name(n)).map(str::to_owned) else {
            return false;
        };
        // `DirEntry::file_type` does not follow links.
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            return false;
        }
        names.push(name);
    }
    if names.len() > FILES_MAX {
        return false;
    }
    // A folder made a moment ago may have its lock file and not yet its lock: its process made the
    // file and is about to lock it, or died between the two. Either way only an old one goes.
    let old = meta.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age > UNLOCKED_AGE);
    if !old {
        return false;
    }
    // Held while removing, so its process cannot be mid-way; a free lock means it is gone.
    let _held = if names.iter().any(|n| n == LOCK) {
        let Ok(lock) = File::open(path.join(LOCK)) else { return false };
        if lock.try_lock().is_err() {
            return false;
        }
        Some(lock)
    } else {
        None
    };
    for name in &names {
        if std::fs::remove_file(path.join(name)).is_err() {
            return false;
        }
    }
    std::fs::remove_dir(path).is_ok()
}

/// The folder belongs to `own`'s user and nobody else may enter it (Unix); on Windows the run
/// folders' base is the user's own ([`run_base`]), and nothing is checked.
#[cfg(unix)]
fn same_owner_private(meta: &std::fs::Metadata, own: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == own.uid() && meta.mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn same_owner_private(_meta: &std::fs::Metadata, _own: &std::fs::Metadata) -> bool {
    true
}

/// Makes the folder `path` (not its parents), 0700 whatever the umask.
fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder.create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    builder.create(path)
}

/// A new file at `path` (an existing one, or a link, is an error), 0600.
fn new_private_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// 64 bits from std's randomly keyed hasher, distinct per call. The name need not be secret (the
/// folder is made new, 0700, and never followed); it only has to be hard to take first.
pub(crate) fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(NEXT.fetch_add(1, Ordering::Relaxed));
    h.write_u32(std::process::id());
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default());
    h.finish()
}

/// The folder unit tests make their run folders in: `target/dump-run/`, never the OS temp folder.
#[cfg(test)]
pub(crate) fn test_base() -> PathBuf {
    let base = dbee_testkit::repo_root().join("target").join("dump-run");
    let _ = std::fs::create_dir_all(&base);
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgpass_escapes_colon_and_backslash() {
        assert_eq!(pgpass_line("pw").unwrap(), "*:*:*:*:pw\n");
        assert_eq!(pgpass_line(r"a:b\c").unwrap(), "*:*:*:*:a\\:b\\\\c\n");
        assert_eq!(pgpass_line(r"\:").unwrap(), "*:*:*:*:\\\\\\:\n");
        assert_eq!(pgpass_line("é ' \" #*").unwrap(), "*:*:*:*:é ' \" #*\n");
        for bad in ["a\nb", "a\rb", "a\0b"] {
            assert!(matches!(pgpass_line(bad), Err(SecretError::Unfit)), "{bad:?}");
        }
        assert!(matches!(pgpass_line(&"x".repeat(PASSWORD_MAX + 1)), Err(SecretError::TooLong)));
        assert!(pgpass_line(&"x".repeat(PASSWORD_MAX)).is_ok());
    }

    #[test]
    fn my_cnf_escapes_quote_and_backslash() {
        assert_eq!(my_cnf_text("pw").unwrap(), "[client]\npassword=\"pw\"\n");
        assert_eq!(my_cnf_text(r#"a"b\c"#).unwrap(), "[client]\npassword=\"a\\\"b\\\\c\"\n");
        assert_eq!(my_cnf_text("l1\nl2\r\t\u{8}").unwrap(), "[client]\npassword=\"l1\\nl2\\r\\t\\b\"\n");
        assert_eq!(my_cnf_text(" # ' ").unwrap(), "[client]\npassword=\" # ' \"\n");
        assert!(matches!(my_cnf_text("a\0b"), Err(SecretError::Unfit)));
        assert!(matches!(my_cnf_text(&"x".repeat(PASSWORD_MAX + 1)), Err(SecretError::TooLong)));
    }

    /// A dead run folder holding `pg_restore`'s lists of picked tables (`picked-<n>.list`) goes at
    /// the next run's sweep, as one without; a file of another name keeps a folder, and no other
    /// name is written.
    #[cfg(unix)]
    #[test]
    fn a_dead_run_folder_with_picked_lists_is_swept() {
        let base = test_base().join(dbee_testkit::unique("sweep-lists"));
        std::fs::create_dir_all(&base).unwrap();
        let dead = |name: &str, files: &[&str]| {
            let dir = base.join(name);
            private_dir(&dir).unwrap();
            for f in files {
                std::fs::write(dir.join(f), "x").unwrap();
            }
            File::open(&dir).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
            dir
        };
        let swept = dead("dbee-4000020-0123456789abcdef", &[LOCK, PGPASS, "picked-3.list", "picked-12.list"]);
        let kept = dead("dbee-4000021-0123456789abcdef", &[LOCK, "picked-x.list"]);
        let run = RunDir::create(&base).unwrap();
        assert_eq!(run.sweep_others(), 1);
        assert!(!swept.exists() && kept.exists());
        assert!(run.write_list("picked-7.list", "x").is_ok());
        assert!(run.write_list("notes.txt", "x").is_err());
        drop(run);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Run folders are made in the OS temp folder on Linux, macOS and FreeBSD.
    #[cfg(not(windows))]
    #[test]
    fn run_folders_are_made_in_the_temp_folder() {
        assert_eq!(run_base(), std::env::temp_dir());
    }
}
