//! Everything tool discovery reads from the machine, in one
//! value: tests and isolated runs hand in their own.

use std::io::Read;
use std::path::{Path, PathBuf};

use super::ToolFamily;

/// The system whose folders are searched ([`ToolEnv::os`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
    Windows,
    Freebsd,
    /// Any other: only the pick, `DBEE_TOOLS_PATH` and `PATH` are searched.
    Other,
}

impl Os {
    /// The system this build runs on.
    pub fn current() -> Os {
        if cfg!(target_os = "linux") {
            Os::Linux
        } else if cfg!(target_os = "macos") {
            Os::Macos
        } else if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "freebsd") {
            Os::Freebsd
        } else {
            Os::Other
        }
    }
}

/// `/etc/os-release`'s `ID` and `VERSION_ID` (`ubuntu`, `26.04`), for the install hint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OsRelease {
    pub id: String,
    pub version_id: String,
}

/// The most bytes of `os-release` read.
const OS_RELEASE_MAX: u64 = 64 * 1024;

/// The most characters of an `os-release` value kept.
const OS_RELEASE_VALUE_MAX: usize = 64;

impl OsRelease {
    /// `ID` and `VERSION_ID` of an `os-release` text; `None` without an `ID`.
    pub fn parse(text: &str) -> Option<OsRelease> {
        let value = |key: &str| {
            text.lines().filter_map(|l| l.trim().split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| {
                let v = v.trim();
                let v = v.strip_prefix(['"', '\'']).and_then(|v| v.strip_suffix(['"', '\''])).unwrap_or(v);
                v.chars().take(OS_RELEASE_VALUE_MAX).collect::<String>()
            })
        };
        Some(OsRelease { id: value("ID").filter(|id| !id.is_empty())?, version_id: value("VERSION_ID").unwrap_or_default() })
    }

    /// `<root>/etc/os-release`, else `<root>/usr/lib/os-release`, its first 64 KiB.
    fn read(root: &Path) -> Option<OsRelease> {
        ["etc/os-release", "usr/lib/os-release"].iter().find_map(|f| {
            let mut text = String::new();
            std::fs::File::open(root.join(f)).ok()?.take(OS_RELEASE_MAX).read_to_string(&mut text).ok()?;
            OsRelease::parse(&text)
        })
    }
}

/// What tool discovery reads from the machine.
#[derive(Clone, Debug)]
pub struct ToolEnv {
    pub os: Os,
    /// The folder the OS folders of [`Os::Linux`], [`Os::Macos`] and [`Os::Freebsd`] are read
    /// under: `/`, or a test's tree.
    pub root: PathBuf,
    /// `%ProgramFiles%`, under which Windows's folders are read.
    pub program_files: Option<PathBuf>,
    /// `PATH`'s folders, in order.
    pub path: Vec<PathBuf>,
    /// `DBEE_TOOLS_PATH`'s folders (`dbee-engine`'s `Session::tool_dirs`), searched before `PATH`.
    pub tools_path: Vec<PathBuf>,
    /// The tool the user picked per family (CHOOSE TOOL…, `database.setTool`), searched first.
    pub picks: Vec<(ToolFamily, PathBuf)>,
    /// A Flatpak build (`FLATPAK_ID`): the sandbox hides the host's tools, so nothing is searched.
    pub flatpak: bool,
    pub os_release: Option<OsRelease>,
    /// An isolated run's folders (resolved): a candidate whose file, links followed, lies outside
    /// all of them is not run. `None`: no limit.
    pub confined: Option<Vec<PathBuf>>,
    /// How long a candidate's `--version` may take ([`PROBE_LIMIT`](super::PROBE_LIMIT)).
    pub probe_limit: std::time::Duration,
}

impl ToolEnv {
    /// An environment that reads nothing of this machine: `os`'s folders under `root`, and no
    /// `PATH`, picks, `DBEE_TOOLS_PATH` or `%ProgramFiles%`.
    pub fn new(os: Os, root: PathBuf) -> Self {
        ToolEnv {
            os,
            root,
            program_files: None,
            path: Vec::new(),
            tools_path: Vec::new(),
            picks: Vec::new(),
            flatpak: false,
            os_release: None,
            confined: None,
            probe_limit: super::PROBE_LIMIT,
        }
    }

    /// An isolated run's: only the user's picks and `DBEE_TOOLS_PATH`'s folders, never `PATH` or
    /// the OS folders, and of those only programs whose real file (links followed) lies in one of
    /// them or of the run's `allowed` folders: no program outside the folders the run names is
    /// started, not even for its version. What is only read stays this machine's: a Flatpak build
    /// still searches nothing, and the install hint is still for this system.
    pub fn listed_only(tools_path: Vec<PathBuf>, picks: Vec<(ToolFamily, PathBuf)>, allowed: &[PathBuf]) -> Self {
        let os = Os::current();
        let confined = tools_path.iter().chain(allowed).filter_map(|d| std::fs::canonicalize(d).ok()).collect();
        ToolEnv { tools_path, picks, flatpak: in_flatpak(), os_release: os_release(os), confined: Some(confined), ..ToolEnv::new(os, PathBuf::new()) }
    }

    /// This process's machine: its system, `PATH`, `FLATPAK_ID`, `%ProgramFiles%` and
    /// `os-release`, with the session's `DBEE_TOOLS_PATH` folders and the user's picks.
    pub fn of_this_machine(tools_path: Vec<PathBuf>, picks: Vec<(ToolFamily, PathBuf)>) -> Self {
        let os = Os::current();
        let root = PathBuf::from("/");
        let path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        let program_files = if os == Os::Windows { std::env::var_os("ProgramFiles").map(PathBuf::from) } else { None };
        ToolEnv {
            os,
            root,
            program_files,
            path,
            tools_path,
            picks,
            flatpak: in_flatpak(),
            os_release: os_release(os),
            confined: None,
            probe_limit: super::PROBE_LIMIT,
        }
    }
}

/// A Flatpak build (`FLATPAK_ID` set).
fn in_flatpak() -> bool {
    std::env::var_os("FLATPAK_ID").is_some_and(|id| !id.is_empty())
}

/// This machine's `os-release`, on the systems that have one.
fn os_release(os: Os) -> Option<OsRelease> {
    if matches!(os, Os::Linux | Os::Freebsd) { OsRelease::read(Path::new("/")) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_release_reads_id_and_version() {
        let text = "PRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"26.04\"\nID=ubuntu\n";
        assert_eq!(OsRelease::parse(text), Some(OsRelease { id: "ubuntu".into(), version_id: "26.04".into() }));
        assert_eq!(OsRelease::parse("ID='debian'"), Some(OsRelease { id: "debian".into(), version_id: String::new() }));
        assert_eq!(OsRelease::parse("VERSION_ID=1\nID="), None);
        assert_eq!(OsRelease::parse(&format!("ID={}", "x".repeat(1000))).map(|r| r.id.len()), Some(OS_RELEASE_VALUE_MAX));
    }
}
