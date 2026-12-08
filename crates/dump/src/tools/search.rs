//! The search: folders in order, the candidates in them, each run once with
//! `--version`.
//!
//! Safety, as this starts programs found on disk:
//! - only absolute folders are searched (a relative `PATH` entry such as `.` follows whatever
//!   folder dbee runs in), and a relative pick is ignored;
//! - on Linux, macOS and FreeBSD a candidate another user could have replaced (writable by
//!   others, or in a folder they could change; in the system's folders dbee looks in by itself,
//!   also another account's: [`not_trusted`]) is listed but never run; on Windows, where dbee
//!   reads no access lists, only the pick and the installers' folders are searched ([`sources`]);
//! - a candidate is run only with `--version` (an import client also once for its help, and a
//!   MariaDB dump tool for its help when a run would give it `--ssl-fp`), with no
//!   environment but `LC_ALL=C` (and Windows's `SystemRoot`), its own folder as the working
//!   folder, no stdin and stderr dropped;
//! - at most [`MAX_CANDIDATES`] tools are run (and the client beside each), each run for at most
//!   [`PROBE_LIMIT`], and only the first [`LINE_MAX`] bytes of the first line are read (of a help,
//!   [`HELP_MAX`]); what they print is hostile text ([`super::parse_version_line`]).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, Instant};

use super::{Os, Reported, ToolEnv, ToolFamily, parse_version_line};

/// The most candidates one search runs.
pub const MAX_CANDIDATES: usize = 32;

/// How long one candidate may take to print its version line.
pub const PROBE_LIMIT: Duration = Duration::from_secs(5);

/// The longest first line read, in bytes; a longer one is no version.
pub(crate) const LINE_MAX: usize = 256;

/// The most entries of one folder read when a folder pattern has a `*` (Homebrew's `opt` holds a
/// link per formula), and the most of them that may match.
const GLOB_SCAN: usize = 8192;
const GLOB_MATCHES: usize = 64;

/// A Postgres set is one folder holding both. Its `psql` is looked for beside them
/// ([`Found::client`]); an export never needs it.
const PG_SET: [&str; 2] = ["pg_dump", "pg_restore"];

/// The most bytes of a client's help read.
const HELP_MAX: u64 = 256 * 1024;

/// Where a folder pattern is read from.
#[derive(Clone, Copy)]
enum Base {
    /// [`ToolEnv::root`].
    Root,
    /// [`ToolEnv::program_files`].
    ProgramFiles,
}

/// One folder pattern of the OS table: `/`-separated, at most one `*`, in one part.
type Place = (Base, &'static str);

/// The OS folders per system and family, in search order. Only Linux's are
/// tested on a real machine; macOS's, Windows's and FreeBSD's come from each vendor's and
/// packager's documentation and are **untested** on those systems.
fn places(os: Os, family: ToolFamily) -> &'static [Place] {
    use Base::{ProgramFiles, Root};
    use ToolFamily::{Mariadb, Mysql, Postgres};
    match (os, family) {
        (Os::Linux, Postgres) => &[(Root, "usr/lib/postgresql/*/bin"), (Root, "usr/pgsql-*/bin"), (Root, "usr/libexec/postgresql*")],
        (Os::Linux, Mysql) => &[(Root, "usr/local/mysql/bin"), (Root, "usr/bin")],
        (Os::Linux, Mariadb) => &[(Root, "usr/bin"), (Root, "usr/local/mysql/bin")],
        (Os::Macos, Postgres) => &[
            (Root, "opt/homebrew/opt/postgresql@*/bin"),
            (Root, "usr/local/opt/postgresql@*/bin"),
            (Root, "Applications/Postgres.app/Contents/Versions/*/bin"),
            (Root, "Library/PostgreSQL/*/bin"),
        ],
        (Os::Macos, Mysql) => &[(Root, "opt/homebrew/opt/mysql*/bin"), (Root, "opt/homebrew/opt/mysql-client*/bin"), (Root, "usr/local/mysql/bin")],
        (Os::Macos, Mariadb) => &[(Root, "opt/homebrew/opt/mariadb*/bin")],
        (Os::Windows, Postgres) => &[(ProgramFiles, "PostgreSQL/*/bin")],
        (Os::Windows, Mysql) => &[(ProgramFiles, "MySQL/MySQL Server */bin")],
        (Os::Windows, Mariadb) => &[(ProgramFiles, "MariaDB */bin")],
        (Os::Freebsd, _) => &[(Root, "usr/local/bin")],
        (Os::Other, _) => &[],
    }
}

/// The names a family's tools go by. Both names are looked at for MySQL and MariaDB, so a tool of
/// the other family is listed with why it does not fit.
fn names(family: ToolFamily) -> &'static [&'static str] {
    match family {
        ToolFamily::Postgres => &["pg_dump"],
        ToolFamily::Mysql => &["mysqldump", "mariadb-dump"],
        ToolFamily::Mariadb => &["mariadb-dump", "mysqldump"],
    }
}

fn suffix(os: Os) -> &'static str {
    if os == Os::Windows { ".exe" } else { "" }
}

/// A tool the search found and ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Its name without `.exe`: `pg_dump` for a Postgres set, `mysqldump`, `mariadb-dump`.
    pub tool: String,
    /// The folder it was found in, as named there (a Postgres set's folder).
    pub folder: PathBuf,
    /// What its version line says; `None` when it gave none in time, or none dbee reads.
    pub reported: Option<Reported>,
    /// It was still running when its `--version` passed [`ToolEnv::probe_limit`]: a slow or a
    /// loaded machine, so the find says so and is not kept, and the next search asks again.
    pub no_answer: bool,
    /// The user's pick.
    pub picked: bool,
    /// Why another user could have replaced it (`/opt/x/bin is writable by others`): such a
    /// tool is listed but never run, so [`Found::reported`] is `None`.
    pub not_trusted: Option<String>,
    /// [`Found::tool`]'s real file, links resolved, as the search checked it.
    real: PathBuf,
    /// A Postgres set's `pg_restore`, links resolved, as the search checked it.
    restore: Option<PathBuf>,
    /// The client that runs a plain dump, found beside the tool.
    client: Option<Client>,
    suffix: &'static str,
    /// Whether its help lists `--ssl-fp`, once asked ([`Found::lists_ssl_fp`]).
    ssl_fp: OnceLock<bool>,
}

/// The client that runs a plain dump into a database, found beside a dump tool (`psql` beside
/// `pg_dump`, `mysql` beside `mysqldump`, `mariadb` beside `mariadb-dump`): checked as the tool
/// is, then run once with `--version` and once for its help.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    /// Its name without `.exe`: `psql`, `mysql`, `mariadb`.
    pub tool: String,
    /// Its path as named in the dump tool's folder.
    pub path: PathBuf,
    /// What its version line says; `None` when it gave none in time or none dbee reads, or was
    /// not run.
    pub reported: Option<Reported>,
    /// Its `--version` passed [`ToolEnv::probe_limit`].
    pub no_answer: bool,
    /// Why another user could have replaced it, as [`Found::not_trusted`]: such a client is never
    /// run, so [`Client::reported`] is `None`.
    pub not_trusted: Option<String>,
    /// Its help lists every switch an import gives it to turn its own commands off, by the family
    /// its version line names: psql's `\restrict`, mysql's `--commands` and `--system-command`,
    /// mariadb's `--sandbox`.
    pub has_switch: bool,
    /// Its help lists `--ssl-fp` (MariaDB's clients that can be told which certificate to accept).
    pub has_ssl_fp: bool,
    /// Its real file, links resolved, as the search checked it.
    real: PathBuf,
}

impl Client {
    /// The program an import starts: the real file the search checked, as [`Found::program`] is
    /// for the dump tool.
    pub fn program(&self) -> &Path {
        &self.real
    }
}

impl Found {
    /// The path of `tool` in this folder: [`Found::tool`] itself, or a Postgres set's other tool
    /// (`pg_restore`).
    pub fn path_of(&self, tool: &str) -> PathBuf {
        self.folder.join(format!("{tool}{}", self.suffix))
    }

    /// The program a run starts: the real file of [`Found::tool`] that the search checked (in an
    /// isolated run, that it lies in the run's folders), so a link re-pointed since cannot change
    /// what runs.
    pub fn program(&self) -> &Path {
        &self.real
    }

    /// The `pg_restore` a run starts, of a Postgres set: its real file as the search checked it,
    /// as [`Found::program`] is for the set's `pg_dump`. `None` for any other tool.
    pub fn restore_program(&self) -> Option<&Path> {
        self.restore.as_deref()
    }

    /// The client found beside the tool, whether it may run or not ([`Client::misfit`]); `None`
    /// when there is none.
    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    /// Whether the tool's help (`--no-defaults --help`) lists `--ssl-fp`: asked once, within
    /// `limit`, as its version was, and kept with this find (its clones too). A tool that was not
    /// run for its version is not run for this either.
    pub fn lists_ssl_fp(&self, limit: Duration) -> bool {
        *self.ssl_fp.get_or_init(|| {
            self.reported.is_some()
                && ask(&self.real, &self.folder, limit, &["--no-defaults", "--help"], |out| Some(lists(&help(out)?, &[SSL_FP]))).0 == Some(true)
        })
    }
}

/// The option a MariaDB program is told the certificate's fingerprint with.
const SSL_FP: &str = "--ssl-fp";

/// A search's result.
#[derive(Clone, Debug, Default)]
pub struct Search {
    /// Every candidate run, in search order.
    pub found: Vec<Found>,
    /// A Flatpak build: nothing was searched.
    pub sandboxed: bool,
}

/// The first tool `search` found of `family` at exactly `major`: what a test named for one major
/// runs, never another major that `choose` would take.
pub fn found_major(search: &Search, family: ToolFamily, major: u32) -> Option<Found> {
    search.found.iter().find(|f| f.reported.as_ref().is_some_and(|r| r.family == family && r.version.major == major)).cloned()
}

/// A folder to look in, with the names to look for there.
struct Source {
    folder: PathBuf,
    /// One name (a pick names its tool), else the family's [`names`].
    only: Option<String>,
    picked: bool,
    /// One of the system's folders ([`places`]), looked in without the user naming it: the owners
    /// of a tool there are checked ([`not_trusted`]).
    unasked: bool,
}

/// Lists `family`'s tools in the search order ([`sources`]: the pick, `DBEE_TOOLS_PATH`, `PATH`,
/// the OS folders; on Windows the pick and the OS folders), running each candidate once for its
/// version. Debian's `pg_wrapper` is passed over
/// unrun: it answers with the newest installed version, not its own. A file reached twice (by two
/// folders, or by links) is run once. Beside each tool its import client is looked for and checked
/// the same way ([`Found::client`]).
pub fn search(env: &ToolEnv, family: ToolFamily) -> Search {
    if env.flatpak {
        return Search { found: Vec::new(), sandboxed: true };
    }
    let suffix = suffix(env.os);
    let mut found = Vec::new();
    let mut seen_folders = HashSet::new();
    let mut seen_files = HashSet::new();
    for source in sources(env, family) {
        let Ok(canonical) = std::fs::canonicalize(&source.folder) else { continue };
        if source.only.is_none() && !seen_folders.insert(canonical) {
            continue;
        }
        let names: Vec<String> = match &source.only {
            Some(name) => vec![name.clone()],
            None => names(family).iter().map(|n| (*n).to_owned()).collect(),
        };
        for name in names {
            if found.len() >= MAX_CANDIDATES {
                return Search { found, sandboxed: false };
            }
            let file = source.folder.join(format!("{name}{suffix}"));
            let Some(real) = runnable(&file) else { continue };
            if !confined_in(env, &real) {
                continue;
            }
            let mut reals = vec![real.clone()];
            let mut restore = None;
            if family == ToolFamily::Postgres {
                let file = source.folder.join(format!("{}{suffix}", PG_SET[1]));
                match runnable(&file).filter(|r| confined_in(env, r)) {
                    Some(r) => {
                        reals.push(r.clone());
                        restore = Some(r);
                    }
                    None => continue,
                }
            }
            if !seen_files.insert(real.clone()) {
                continue;
            }
            // A program another user could have replaced is never run, not even for its version.
            let me = owner_checked(source.unasked);
            let mut not_trusted = reals.iter().find_map(|r| not_trusted(r, me));
            if family != ToolFamily::Postgres && not_trusted.is_none() {
                not_trusted = plugins_not_trusted(&real, me);
            }
            let (reported, no_answer) = if not_trusted.is_some() { (None, false) } else { probe(&real, &source.folder, env.probe_limit) };
            let client = client_name(&name).and_then(|c| client_beside(env, family, &source, &c));
            found.push(Found {
                tool: name,
                folder: source.folder.clone(),
                reported,
                no_answer,
                picked: source.picked,
                not_trusted,
                real,
                restore,
                client,
                suffix,
                ssl_fp: OnceLock::new(),
            });
        }
    }
    Search { found, sandboxed: false }
}

/// The client looked for beside the dump tool `tool`: `psql` beside `pg_dump`, `mysql` beside
/// `mysqldump`, `mariadb` beside `mariadb-dump`; a pick's own ending is kept (`mysql-8.4` beside
/// `mysqldump-8.4`).
fn client_name(tool: &str) -> Option<String> {
    if tool == PG_SET[0] {
        return Some("psql".to_owned());
    }
    tool.strip_prefix("mariadb-dump")
        .map(|rest| format!("mariadb{rest}"))
        .or_else(|| tool.strip_prefix("mysqldump").map(|rest| format!("mysql{rest}")))
}

/// The client `name` in `source`'s folder of a `family` search, when it is there: checked as the
/// dump tool is (in an isolated run's folders, [`not_trusted`], nor its MySQL-family plugins), then
/// asked for its version and, when it gave one, for its help ([`switches`]).
fn client_beside(env: &ToolEnv, family: ToolFamily, source: &Source, name: &str) -> Option<Client> {
    let folder = source.folder.as_path();
    let path = folder.join(format!("{name}{}", suffix(env.os)));
    let real = runnable(&path).filter(|r| confined_in(env, r))?;
    let me = owner_checked(source.unasked);
    let mut not_trusted = not_trusted(&real, me);
    if family != ToolFamily::Postgres && not_trusted.is_none() {
        not_trusted = plugins_not_trusted(&real, me);
    }
    let (reported, no_answer) = if not_trusted.is_some() { (None, false) } else { probe(&real, folder, env.probe_limit) };
    // One run of its help: the switches, and MariaDB's `--ssl-fp`.
    let (has_switch, has_ssl_fp) = reported
        .as_ref()
        .and_then(|r| {
            let (args, options) = switches(r.family);
            let mariadb = r.family == ToolFamily::Mariadb;
            ask(&real, folder, env.probe_limit, args, move |out| {
                let help = help(out)?;
                Some((lists(&help, options), mariadb && lists(&help, &[SSL_FP])))
            })
            .0
        })
        .unwrap_or((false, false));
    Some(Client { tool: name.to_owned(), path, reported, no_answer, not_trusted, has_switch, has_ssl_fp, real })
}

/// How a client of `family` is asked for its help, and the switches it must list: those an import
/// gives it to turn its own commands off. A MySQL-family client reads no option file for it.
fn switches(family: ToolFamily) -> (&'static [&'static str], &'static [&'static str]) {
    match family {
        ToolFamily::Postgres => (&["--help=commands"], &["\\restrict"]),
        ToolFamily::Mysql => (&["--no-defaults", "--help"], &["--commands", "--system-command"]),
        ToolFamily::Mariadb => (&["--no-defaults", "--help"], &["--sandbox"]),
    }
}

/// The first [`HELP_MAX`] bytes of the help `out`, as text.
fn help(out: impl Read) -> Option<String> {
    let mut text = Vec::new();
    out.take(HELP_MAX).read_to_end(&mut text).ok()?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

/// Whether the help `text` lists each of `options`: as one of a line's first two words, alone,
/// before a `,`, or followed by `=` or `[` (`--sandbox`, `-S, --socket=name`,
/// `\restrict RESTRICT_KEY`), never in a description.
fn lists(text: &str, options: &[&str]) -> bool {
    let named = |word: &str, option: &str| {
        let word = word.trim_end_matches(',');
        word == option || word.strip_prefix(option).is_some_and(|rest| rest.starts_with(['=', '[']))
    };
    options.iter().all(|&o| text.lines().any(|line| line.split_whitespace().take(2).any(|w| named(w, o))))
}

/// Whether the real file `real` lies in one of an isolated run's folders ([`ToolEnv::confined`]).
fn confined_in(env: &ToolEnv, real: &Path) -> bool {
    env.confined.as_ref().is_none_or(|dirs| dirs.iter().any(|d| real.starts_with(d)))
}

/// The folders in search order, absolute ones only: the pick, `DBEE_TOOLS_PATH`, `PATH`, the OS
/// folders.
///
/// On Windows only the pick and the installers' own folders under `%ProgramFiles%` are searched.
/// dbee reads no access lists there, so it cannot tell who may change a folder on `PATH` or in
/// `DBEE_TOOLS_PATH` (a folder made under `C:\` lets every signed-in user change it); the
/// installers' folders take the rights of `%ProgramFiles%`, where only administrators write, and
/// the pick is the user's own choice. Nothing is checked about any of them ([`not_trusted`]).
fn sources(env: &ToolEnv, family: ToolFamily) -> Vec<Source> {
    let suffix = suffix(env.os);
    let mut out = Vec::new();
    for (_, pick) in env.picks.iter().filter(|(f, _)| *f == family).filter(|(_, p)| p.is_absolute()) {
        let Some(folder) = pick.parent() else { continue };
        let only = match family {
            // A Postgres pick names its set's folder.
            ToolFamily::Postgres => Some(PG_SET[0].to_owned()),
            _ => pick.file_name().and_then(|n| n.to_str()).map(|n| n.strip_suffix(suffix).unwrap_or(n).to_owned()),
        };
        if only.is_some() {
            out.push(Source { folder: folder.to_path_buf(), only, picked: true, unasked: false });
        }
    }
    let listed: &[PathBuf] = if env.os == Os::Windows { &[] } else { &env.tools_path };
    let path: &[PathBuf] = if env.os == Os::Windows { &[] } else { &env.path };
    let listed = listed.iter().chain(path).filter(|f| f.is_absolute()).cloned();
    let os_folders = places(env.os, family).iter().flat_map(|(base, pattern)| {
        let base = match base {
            Base::Root => Some(env.root.as_path()),
            Base::ProgramFiles => env.program_files.as_deref(),
        };
        base.filter(|b| b.is_absolute()).map(|b| expand(b, pattern)).unwrap_or_default()
    });
    out.extend(listed.map(|folder| Source { folder, only: None, picked: false, unasked: false }));
    out.extend(os_folders.map(|folder| Source { folder, only: None, picked: false, unasked: true }));
    out
}

/// The folders `pattern` names under `base`: its one `*` part matched against the first
/// [`GLOB_SCAN`] entries of its folder, at most [`GLOB_MATCHES`] of them, in name order.
fn expand(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let parts: Vec<&str> = pattern.split('/').collect();
    let join = |from: &Path, parts: &[&str]| parts.iter().fold(from.to_path_buf(), |p, part| p.join(part));
    let Some(star) = parts.iter().position(|p| p.contains('*')) else {
        return vec![join(base, &parts)];
    };
    let (Some(head), Some(glob), Some(tail)) = (parts.get(..star), parts.get(star), parts.get(star.saturating_add(1)..)) else {
        return Vec::new();
    };
    let Some((before, after)) = glob.split_once('*') else { return Vec::new() };
    let parent = join(base, head);
    let Ok(entries) = std::fs::read_dir(&parent) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .take(GLOB_SCAN)
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.len() >= before.len().saturating_add(after.len()) && n.starts_with(before) && n.ends_with(after))
        .take(GLOB_MATCHES)
        .collect();
    names.sort();
    names.into_iter().map(|n| join(&parent.join(n), tail)).collect()
}

/// The resolved path of `file` when it is a regular file this user may run, and not Debian's
/// `pg_wrapper`.
fn runnable(file: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(file).ok()?;
    if !meta.is_file() || !executable(&meta) {
        return None;
    }
    let real = std::fs::canonicalize(file).ok()?;
    if real.file_name().is_some_and(|n| n == "pg_wrapper") {
        return None;
    }
    Some(real)
}

/// Why another user could have replaced the program at `real` (its path with links resolved),
/// or `None`: on Unix, when the file is writable by others, or the folder holding it is (with
/// the sticky bit or without: a sticky folder still lets others put a file under a name not yet
/// taken), or a folder above it is writable by others without the sticky bit (anyone could then
/// rename the folders below); and, when `me` is given ([`owner_checked`]), when the file or a
/// folder above it belongs to an account other than root and `me`. A file or folder whose
/// metadata cannot be read counts as writable.
///
/// The owners of a tool the user picked, put on `PATH` or named in `DBEE_TOOLS_PATH` are not
/// checked: the user runs it by name already. Group-writable files and folders are not checked: a private group (each user's
/// own, as Ubuntu gives home folders 0775) cannot be told from a shared one without the group
/// database, and a shared Homebrew is group-writable by design. A member of such a group can still
/// replace the program.
///
/// On Windows nothing is checked here: [`sources`] searches only folders whose writers it need not
/// judge.
#[cfg(unix)]
fn not_trusted(real: &Path, me: Option<u32>) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    const STICKY: u32 = 0o1000;
    if let Some(why) = only_this(real, me) {
        return Some(why);
    }
    for (depth, folder) in real.ancestors().skip(1).enumerate() {
        let meta = match std::fs::metadata(folder) {
            Ok(meta) => meta,
            Err(e) => return Some(format!("{} could not be checked: {e}", folder.display())),
        };
        if let Some(why) = owned_by_another(folder, &meta, me) {
            return Some(why);
        }
        if meta.mode() & OTHERS_WRITE != 0 && !(depth > 0 && meta.mode() & STICKY != 0) {
            return Some(format!("{} is writable by others", folder.display()));
        }
    }
    None
}

/// The user a tool's owners are checked against: the one running dbee, for a tool found in one of
/// the system's folders (`unasked`), which the user never named; else `None`, not checked.
#[cfg(unix)]
fn owner_checked(unasked: bool) -> Option<u32> {
    unasked.then(|| rustix::process::geteuid().as_raw())
}

/// The mode bit that lets every user write.
#[cfg(unix)]
const OTHERS_WRITE: u32 = 0o002;

/// Why `path`, whose metadata is `meta`, is another account's: an owner other than root and `me`.
#[cfg(unix)]
fn owned_by_another(path: &Path, meta: &std::fs::Metadata, me: Option<u32>) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let (owner, me) = (meta.uid(), me?);
    (owner != 0 && owner != me).then(|| {
        format!("{} belongs to user id {owner}, not to you or root: to run this tool, choose its folder yourself", path.display())
    })
}

/// Why another user could have changed the client plugins a MySQL-family tool at `real` loads
/// from `<its folder>/../lib/plugin` (the folder `--plugin-dir` names, and the tool's own default):
/// the folder or what is above it, as [`not_trusted`] checks a tool's, or one of its first
/// [`MAX_PLUGINS`] files. No such folder: `None`.
fn plugins_not_trusted(real: &Path, me: Option<u32>) -> Option<String> {
    let dir = real.parent()?.parent()?.join("lib").join("plugin");
    let dir = std::fs::canonicalize(&dir).ok().filter(|d| d.is_dir())?;
    if let Some(why) = not_trusted(&dir, me) {
        return Some(why);
    }
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => return Some(format!("{} could not be checked: {e}", dir.display())),
    };
    entries.take(MAX_PLUGINS).flatten().find_map(|entry| only_this(&entry.path(), me))
}

/// The most files of a plugin folder [`plugins_not_trusted`] checks.
const MAX_PLUGINS: usize = 4096;

/// Why others could change the file at `path` itself (its mode, and its owner when `me` is
/// given), or `None`.
#[cfg(unix)]
fn only_this(path: &Path, me: Option<u32>) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => owned_by_another(path, &meta, me)
            .or_else(|| (meta.mode() & OTHERS_WRITE != 0).then(|| format!("{} is writable by others", path.display()))),
        Err(e) => Some(format!("{} could not be checked: {e}", path.display())),
    }
}

#[cfg(not(unix))]
fn only_this(_path: &Path, _me: Option<u32>) -> Option<String> {
    None
}

#[cfg(not(unix))]
fn not_trusted(_real: &Path, _me: Option<u32>) -> Option<String> {
    None
}

#[cfg(not(unix))]
fn owner_checked(_unasked: bool) -> Option<u32> {
    None
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_meta: &std::fs::Metadata) -> bool {
    true
}

/// Runs `file --version` within `limit` and reads its first line, and whether it passed the
/// limit.
fn probe(file: &Path, folder: &Path, limit: Duration) -> (Option<Reported>, bool) {
    let (line, late) = ask(file, folder, limit, &["--version"], first_line);
    (line.and_then(|l| parse_version_line(&l)), late)
}

/// Runs `file` with `args` within `limit` and gives its output to `read`: what `read` made of it,
/// and whether it passed the limit. A program that does not answer in time is killed; one whose
/// output is held open by a child of its own leaves only the reading thread waiting, never the
/// caller.
fn ask<T: Send + 'static>(
    file: &Path,
    folder: &Path,
    limit: Duration,
    args: &[&str],
    read: impl FnOnce(std::process::ChildStdout) -> Option<T> + Send + 'static,
) -> (Option<T>, bool) {
    let mut command = Command::new(file);
    command.args(args).env_clear().env("LC_ALL", "C").current_dir(folder).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    // Windows programs need `SystemRoot` to start at all (untested here).
    if let Some(root) = std::env::var_os("SystemRoot").filter(|_| cfg!(windows)) {
        command.env("SystemRoot", root);
    }
    let started = Instant::now();
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            // A file open for writing cannot be started (`ETXTBSY`): one its installer is writing,
            // or one whose write handle a process started at that moment inherited until it
            // starts its own program.
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return (None, false),
        }
    };
    let limit = limit.saturating_sub(started.elapsed());
    let mut late = false;
    let answer = child.stdout.take().and_then(|stdout| {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("dbee-tool-version".into()).spawn(move || tx.send(read(stdout))).ok()?;
        match rx.recv_timeout(limit) {
            Ok(answer) => answer,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                late = true;
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        }
    });
    let _ = child.kill();
    let _ = child.wait();
    (answer, late)
}

/// The first line of `out`, when it ends within [`LINE_MAX`] bytes (or the output ends there).
fn first_line(out: impl Read) -> Option<String> {
    let mut buf = Vec::new();
    BufReader::new(out.take(LINE_MAX.saturating_add(1) as u64)).read_until(b'\n', &mut buf).ok()?;
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    if buf.len() > LINE_MAX {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A tool file still open for writing cannot be started (`ETXTBSY`): the probe tries again
    /// until it is closed, within the limit.
    #[cfg(unix)]
    #[test]
    fn a_tool_open_for_writing_for_a_moment_is_probed_once_closed() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = dbee_testkit::repo_root().join("target").join("dump-tools").join(dbee_testkit::unique("busy"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pg_dump");
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o755).open(&path).unwrap();
        f.write_all(b"#!/bin/sh\necho 'pg_dump (PostgreSQL) 14.25'\n").unwrap();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(f);
        });
        let (reported, late) = probe(&path, &dir, Duration::from_secs(10));
        closer.join().unwrap();
        assert_eq!(reported.map(|r| (r.version.major, r.version.minor)), Some((14, 25)));
        assert!(!late);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_line_keeps_at_most_256_bytes() {
        assert_eq!(first_line(&b"pg_dump (PostgreSQL) 18.7\nmore"[..]).as_deref(), Some("pg_dump (PostgreSQL) 18.7"));
        assert_eq!(first_line(&b"no newline"[..]).as_deref(), Some("no newline"));
        assert_eq!(first_line(&[b'x'; 256][..]).map(|l| l.len()), Some(256));
        assert_eq!(first_line(&[b'x'; 257][..]), None);
        assert_eq!(first_line(&b""[..]).as_deref(), Some(""));
    }

    proptest! {
        #[test]
        fn first_line_survives_any_bytes(bytes in prop::collection::vec(any::<u8>(), 0..1024)) {
            let _ = first_line(&bytes[..]);
        }
    }
}
