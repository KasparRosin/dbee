//! `cargo xtask run-isolated [--release] [--fakes] [--port N] [-- args]`: the app on a throwaway
//! home, for agents and tests (`docs/agents.md` §4).
//!
//! 1. Builds `dbee` (`cargo build -p dbee`, `--release` when asked, with the engine's fake M4
//!    commands when `--fakes` is given: `--features dbee/fakes`, armed by `test.fakeTransfer`).
//! 2. Recreates `target/isolated/<port>/home` with `.config/` and `.ssh/` (mode 0700). When the
//!    Docker test servers' `target/testdb/env.json` exists, `.ssh/id_ed25519` is their plain test
//!    key (mode 0600) and `.ssh/known_hosts` holds their sshd's host key line.
//! 3. Runs the binary from the repository root with `--control <port>` (default
//!    [`DEFAULT_PORT`]) and the arguments after `--`, and waits for it to exit (an agent starts
//!    it in the background and ends it with `app.quit`). A client reads the run's token file,
//!    [`token_file`]: `target/isolated/<port>/control-token` ([`TOKEN_VAR`] on the child).
//!
//! Only the child's environment changes ([`command`]): `HOME` and `USERPROFILE` are the
//! throwaway home, the XDG directories and `APPDATA`/`LOCALAPPDATA` lie inside it,
//! `SSH_AUTH_SOCK` and `DBEE_CONTROL_PORT` are removed, and `DBEE_SECRET_STORE=memory` and
//! `DBEE_CLIPBOARD=memory` are set. So the run never reads or writes the real home, `~/.ssh` or
//! the keyring, keeps every copy and cut in the app (text fields' too; `document.inspect` shows
//! the last as `clipboard`), and on Linux and macOS never reaches the SSH agent. On Windows the
//! OpenSSH agent pipe is still reachable: dbee finds it without `SSH_AUTH_SOCK`. [`SHOTS_VAR`] is
//! the one folder `ui.screenshot` writes in, [`shots_dir`]: `target/look`.
//!
//! [`ALLOW_VAR`] lists the only targets the run may connect to ([`allowed_targets`]): each test
//! server's port and the sshd's, on `127.0.0.1` and on `localhost`, and `127.0.0.1:1` for error
//! demos. Without a readable `env.json` it is `127.0.0.1:1` alone, and a warning says so. dbee
//! refuses every other target of a test, an open or a reconnect before any network I/O.
//! [`DIRS_VAR`] lists the only folders the run touches files in ([`allowed_dirs`]): the throwaway
//! home and `target/`. It binds a database file, an SSH key file, a CA file and a screenshot. While
//! it is set, dbee also keeps a connection's SQL from opening any other file (SQLite's `ATTACH` and
//! `VACUUM INTO`).
//!
//! [`TOOLS_VAR`] (`DBEE_TOOLS_PATH`) names the folders the run searches for the database tools: an
//! isolated run searches nowhere else, neither `PATH` nor the system's folders. A value the caller
//! set is kept as it is; unset, run-isolated sets it to the development image's tool folders that
//! hold their tool ([`tool_dirs`]).

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::testdb;

/// The control port without `--port`.
pub const DEFAULT_PORT: u16 = 7979;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub release: bool,
    /// Built with the `fakes` feature.
    pub fakes: bool,
    pub port: u16,
    /// The app's own arguments (after `--`).
    pub rest: Vec<String>,
}

pub fn parse_args(args: &[&str]) -> Result<Options, String> {
    let mut o = Options { release: false, fakes: false, port: DEFAULT_PORT, rest: Vec::new() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--release" => o.release = true,
            "--fakes" => o.fakes = true,
            "--port" => {
                let v = it.next().ok_or("--port needs a number")?;
                o.port = v.parse().ok().filter(|p| *p > 0).ok_or_else(|| format!("--port: `{v}` is not a port (1-65535)"))?;
            }
            "--" => {
                o.rest = it.map(|s| (*s).to_string()).collect();
                break;
            }
            other => {
                return Err(format!("run-isolated: unknown argument `{other}` (usage: run-isolated [--release] [--fakes] [--port N] [-- args])"));
            }
        }
    }
    Ok(o)
}

/// The child's variable with the allowed targets, `host:port,host:port` (read by dbee's
/// `main.rs`).
pub const ALLOW_VAR: &str = "DBEE_ALLOW_TARGETS";

/// The child's variable with the control channel's token file (read by dbee's `main.rs`).
pub const TOKEN_VAR: &str = "DBEE_CONTROL_TOKEN_FILE";

/// The token file of the run on `port`: `<repo>/target/isolated/<port>/control-token`.
pub fn token_file(root: &Path, port: u16) -> PathBuf {
    root.join("target").join("isolated").join(port.to_string()).join("control-token")
}

/// The child's variable with the folders it may touch files in, joined as the system joins paths
/// (read by dbee's `main.rs`).
pub const DIRS_VAR: &str = "DBEE_ALLOW_DIRS";

/// The child's variable with the one folder `ui.screenshot` writes in (read by dbee's `main.rs`).
pub const SHOTS_VAR: &str = "DBEE_SCREENSHOT_DIR";

/// Where an isolated run's screenshots go: `<repo>/target/look`.
pub fn shots_dir(root: &Path) -> PathBuf {
    root.join("target").join("look")
}

/// The folders an isolated run may touch files in: its throwaway `home` and `target/`.
pub fn allowed_dirs(root: &Path, home: &Path) -> Vec<PathBuf> {
    vec![home.to_path_buf(), root.join("target")]
}

/// The child's variable with the folders searched for the database tools (read by dbee's
/// `main.rs`).
pub const TOOLS_VAR: &str = "DBEE_TOOLS_PATH";

/// The development image's tool folders (CI installs the same), each with the tool
/// that shows it is there: Postgres 18's and 14's sets, MySQL's tarball and MariaDB's package.
const DEV_TOOL_DIRS: [(&str, &str); 4] = [
    ("/usr/lib/postgresql/18/bin", "pg_dump"),
    ("/usr/lib/postgresql/14/bin", "pg_dump"),
    ("/usr/local/mysql/bin", "mysqldump"),
    ("/usr/bin", "mariadb-dump"),
];

/// The folders run-isolated sets [`TOOLS_VAR`] to: none when the caller set it (`given`, kept as
/// it is), else each of the dev image's tool folders whose tool `is_file` finds.
pub fn tool_dirs(given: Option<&std::ffi::OsStr>, is_file: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    if given.is_some() {
        return Vec::new();
    }
    DEV_TOOL_DIRS
        .iter()
        .map(|(dir, tool)| (Path::new(dir), tool))
        .filter(|(dir, tool)| is_file(&dir.join(tool)))
        .map(|(dir, _)| dir.to_path_buf())
        .collect()
}

/// Port 1, where nothing listens: a connection error to show, always allowed.
const ERROR_DEMO: (&str, u16) = ("127.0.0.1", 1);

/// The targets an isolated run may connect to: every database server's port and
/// the sshd's, each on `127.0.0.1` and `localhost`, then [`ERROR_DEMO`]. Without the env file,
/// [`ERROR_DEMO`] alone.
pub fn allowed_targets(env: Option<&testdb::Env>) -> Vec<(String, u16)> {
    let mut list = Vec::new();
    if let Some(env) = env {
        for port in env.servers.iter().map(|s| s.port).chain(std::iter::once(env.sshd.port)) {
            for host in ["127.0.0.1", "localhost"] {
                list.push((host.to_string(), port));
            }
        }
    }
    list.push((ERROR_DEMO.0.to_string(), ERROR_DEMO.1));
    list
}

/// `targets` as [`ALLOW_VAR`] holds them.
pub fn allow_list(targets: &[(String, u16)]) -> String {
    targets.iter().map(|(h, p)| format!("{h}:{p}")).collect::<Vec<_>>().join(",")
}

/// `<repo>/target/isolated/<port>/home`.
pub fn home_dir(root: &Path, port: u16) -> PathBuf {
    root.join("target").join("isolated").join(port.to_string()).join("home")
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| format!("chmod {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), String> {
    Ok(())
}

/// Recreates the throwaway home for `port`; `testdb` is the test key file and the sshd's
/// `known_hosts` line. Returns the home.
pub fn prepare_home(root: &Path, port: u16, testdb: Option<(&Path, &str)>) -> Result<PathBuf, String> {
    let home = home_dir(root, port);
    match std::fs::remove_dir_all(&home) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", home.display())),
        _ => {}
    }
    let ssh = home.join(".ssh");
    for dir in [home.join(".config"), ssh.clone()] {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    set_mode(&ssh, 0o700)?;
    if let Some((key, known_hosts)) = testdb {
        let dest = ssh.join("id_ed25519");
        std::fs::copy(key, &dest).map_err(|e| format!("copy {}: {e}", key.display()))?;
        set_mode(&dest, 0o600)?;
        let hosts = ssh.join("known_hosts");
        std::fs::write(&hosts, format!("{known_hosts}\n")).map_err(|e| format!("{}: {e}", hosts.display()))?;
    }
    Ok(home)
}

/// Builds `dbee` (with the `fakes` feature when `fakes`) and returns the binary cargo reports.
pub fn build(root: &Path, release: bool, fakes: bool) -> Result<PathBuf, String> {
    let mut c = crate::cargo();
    c.current_dir(root).args(["build", "-p", "dbee", "--message-format=json-render-diagnostics"]);
    if release {
        c.arg("--release");
    }
    if fakes {
        c.args(["--features", "dbee/fakes"]);
    }
    let mut child = c.stdout(Stdio::piped()).spawn().map_err(|e| format!("cargo build: {e}"))?;
    let mut exe = None;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            if msg["reason"] == "compiler-artifact"
                && msg["target"]["name"] == "dbee"
                && let Some(path) = msg["executable"].as_str()
            {
                exe = Some(PathBuf::from(path));
            }
        }
    }
    let status = child.wait().map_err(|e| format!("cargo build: {e}"))?;
    if !status.success() {
        return Err(format!("cargo build -p dbee: exited with {status}"));
    }
    exe.ok_or_else(|| "cargo build -p dbee reported no dbee binary".to_string())
}

/// The app's command: the binary with `--control <port>` and `rest`, run from `root` with the
/// throwaway home's environment and the `allowed` targets (see the module docs).
/// `tools`, when not empty, become the child's [`TOOLS_VAR`]; empty leaves the caller's value.
pub fn command(root: &Path, port: u16, exe: &Path, rest: &[String], allowed: &[(String, u16)], tools: &[PathBuf]) -> Command {
    let home = home_dir(root, port);
    let mut c = Command::new(exe);
    c.current_dir(root)
        .arg("--control")
        .arg(port.to_string())
        .args(rest)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("XDG_STATE_HOME", home.join(".local").join("state"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("APPDATA", home.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", home.join("AppData").join("Local"))
        .env("DBEE_SECRET_STORE", "memory")
        .env("DBEE_CLIPBOARD", "memory")
        .env(ALLOW_VAR, allow_list(allowed))
        // A folder whose path holds the separator cannot be listed: then no folder is allowed.
        .env(DIRS_VAR, std::env::join_paths(allowed_dirs(root, &home)).unwrap_or_default())
        .env(SHOTS_VAR, shots_dir(root))
        .env(TOKEN_VAR, token_file(root, port))
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("DBEE_CONTROL_PORT");
    // A folder whose path holds the separator cannot be listed: then the variable is not set.
    if let Some(joined) = Some(tools).filter(|t| !t.is_empty()).and_then(|t| std::env::join_paths(t).ok()) {
        c.env(TOOLS_VAR, joined);
    }
    c
}

/// Where the run's tools come from, for the start line.
fn tools_note(given: Option<&std::ffi::OsStr>, tools: &[PathBuf]) -> String {
    match given {
        Some(v) => format!("{TOOLS_VAR} as given ({})", v.to_string_lossy()),
        None if tools.is_empty() => format!("nowhere ({TOOLS_VAR} unset and none of the dev image's tool folders found)"),
        None => format!("{} ({TOOLS_VAR} set by run-isolated)", tools.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")),
    }
}

pub fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    let o = parse_args(args)?;
    let exe = build(root, o.release, o.fakes)?;
    let env = testdb::read_env(&testdb::state_dir(root).join("env.json"));
    let testdb = env.as_ref().map(|e| (e.keys.plain.as_path(), e.sshd.known_hosts_line.as_str()));
    let home = prepare_home(root, o.port, testdb)?;
    let allowed = allowed_targets(env.as_ref());
    let given = std::env::var_os(TOOLS_VAR);
    let tools = tool_dirs(given.as_deref(), Path::is_file);
    if env.is_none() {
        eprintln!(
            "warning: {} is missing or unreadable, so this run may connect only to {}:{} (run `cargo xtask testdb up` for the test servers)",
            testdb::state_dir(root).join("env.json").display(),
            ERROR_DEMO.0,
            ERROR_DEMO.1
        );
    }
    eprintln!(
        "dbee on the throwaway home {} ({}), control channel on 127.0.0.1:{} with the token file {}, connections only to {}, files only in {}, screenshots in {}, database tools only from {}",
        home.display(),
        if testdb.is_some() { "with the test servers' SSH key and host" } else { "no test servers" },
        o.port,
        token_file(root, o.port).display(),
        allow_list(&allowed),
        allowed_dirs(root, &home).iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", "),
        shots_dir(root).display(),
        tools_note(given.as_deref(), &tools)
    );
    let status = command(root, o.port, &exe, &o.rest, &allowed, &tools).status().map_err(|e| format!("{}: {e}", exe.display()))?;
    if status.success() { Ok(()) } else { Err(format!("dbee exited with {status}")) }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    use super::*;

    fn env_of<'a>(c: &'a Command, key: &str) -> Option<Option<&'a OsStr>> {
        c.get_envs().find(|(k, _)| *k == OsStr::new(key)).map(|(_, v)| v)
    }

    fn test_env(ports: &[u16], my_ports: &[u16], sshd: u16) -> testdb::Env {
        let server = |name: String, kind: testdb::Kind, version: &str, port: u16| testdb::Server {
            name,
            kind,
            version: version.into(),
            port,
            service_port: kind.info().port,
            full_seed: true,
        };
        let pg = ports.iter().map(|&port| server(format!("pg{port}"), testdb::Kind::Postgres, "14.19", port));
        let my = my_ports.iter().map(|&port| server(format!("mysql{port}"), testdb::Kind::MySql, "8.0.46", port));
        testdb::Env {
            password: "pw".into(),
            servers: pg.chain(my).collect(),
            sshd: testdb::Sshd {
                port: sshd,
                user: "dbee".into(),
                password_user: "dbeepw".into(),
                known_hosts_line: "[127.0.0.1]:2222 ssh-ed25519 AAAA".into(),
            },
            keys: testdb::Keys { plain: "k".into(), encrypted: "e".into(), passphrase: "p".into(), rsa: "r".into() },
            ca_file: "ca".into(),
        }
    }

    #[test]
    fn allowed_targets_are_the_test_servers_on_both_host_spellings() {
        let list = allowed_targets(Some(&test_env(&[32780, 32776], &[32781], 32779)));
        for port in [32780, 32776, 32781, 32779] {
            for host in ["127.0.0.1", "localhost"] {
                assert!(list.contains(&(host.to_string(), port)), "{host}:{port} missing from {list:?}");
            }
        }
        assert!(list.contains(&("127.0.0.1".to_string(), 1)), "port 1 stays for error demos");
        assert_eq!(list.len(), 9, "{list:?}");
        assert!(!list.iter().any(|(_, p)| *p == 5432 || *p == 3306), "the database ports behind the tunnel are not local targets");
        assert_eq!(
            allow_list(&list),
            "127.0.0.1:32780,localhost:32780,127.0.0.1:32776,localhost:32776,127.0.0.1:32781,localhost:32781,127.0.0.1:32779,localhost:32779,127.0.0.1:1"
        );
    }

    #[test]
    fn allowed_targets_fail_closed_without_the_env_file() {
        assert_eq!(allowed_targets(None), vec![("127.0.0.1".to_string(), 1)]);
        let dir = std::env::temp_dir().join(format!("dbee-allow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.json");
        let garbage = dir.join("env.json");
        std::fs::write(&garbage, "{ not json").unwrap();
        for path in [&missing, &garbage] {
            assert_eq!(allowed_targets(testdb::read_env(path).as_ref()), vec![("127.0.0.1".to_string(), 1)], "{}", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolated_env_hides_real_home_and_agent() {
        let root = Path::new("/repo");
        let allowed = vec![("127.0.0.1".to_string(), 1)];
        let c = command(root, 7979, Path::new("/repo/target/debug/dbee"), &["--x".to_string()], &allowed, &[]);
        assert_eq!(env_of(&c, ALLOW_VAR), Some(Some(OsStr::new("127.0.0.1:1"))), "the child gets the allowed targets");
        assert_eq!(ALLOW_VAR, "DBEE_ALLOW_TARGETS");
        let home = root.join("target").join("isolated").join("7979").join("home");
        assert_eq!(home_dir(root, 7979), home);
        assert_eq!(env_of(&c, "HOME"), Some(Some(home.as_os_str())));
        assert_eq!(env_of(&c, "USERPROFILE"), Some(Some(home.as_os_str())));
        assert_eq!(env_of(&c, "XDG_CONFIG_HOME"), Some(Some(home.join(".config").as_os_str())));
        assert_eq!(env_of(&c, "SSH_AUTH_SOCK"), Some(None), "the agent socket is removed");
        assert_eq!(env_of(&c, "DBEE_SECRET_STORE"), Some(Some(OsStr::new("memory"))));
        assert_eq!(env_of(&c, "DBEE_CONTROL_PORT"), Some(None));
        let dirs = std::env::join_paths([home.clone(), root.join("target")]).unwrap();
        assert_eq!(env_of(&c, DIRS_VAR), Some(Some(dirs.as_os_str())), "files only in the throwaway home and target/");
        assert_eq!(DIRS_VAR, "DBEE_ALLOW_DIRS");
        assert_eq!(
            env_of(&c, SHOTS_VAR),
            Some(Some(root.join("target").join("look").as_os_str())),
            "screenshots in target/look, inside those folders"
        );
        assert_eq!(SHOTS_VAR, "DBEE_SCREENSHOT_DIR");
        let token = root.join("target").join("isolated").join("7979").join("control-token");
        assert_eq!(token_file(root, 7979), token);
        assert_eq!(env_of(&c, TOKEN_VAR), Some(Some(token.as_os_str())), "the token file lies beside the throwaway home");
        assert_eq!(TOKEN_VAR, "DBEE_CONTROL_TOKEN_FILE");
        let args: Vec<&OsStr> = c.get_args().collect();
        assert_eq!(args, vec![OsStr::new("--control"), OsStr::new("7979"), OsStr::new("--x")]);
        assert_eq!(c.get_current_dir(), Some(root));
    }

    #[test]
    fn isolated_runs_keep_the_clipboard_in_memory() {
        let c = command(Path::new("/repo"), 7979, Path::new("/repo/target/debug/dbee"), &[], &[], &[]);
        assert_eq!(env_of(&c, "DBEE_CLIPBOARD"), Some(Some(OsStr::new("memory"))), "a copy never reaches the system clipboard");
    }

    #[test]
    fn run_isolated_sets_tools_path_when_unset() {
        let all = tool_dirs(None, |_| true);
        let want: Vec<PathBuf> =
            ["/usr/lib/postgresql/18/bin", "/usr/lib/postgresql/14/bin", "/usr/local/mysql/bin", "/usr/bin"].iter().map(PathBuf::from).collect();
        assert_eq!(all, want, "every dev image tool folder, Postgres' newest set first");
        let c = command(Path::new("/repo"), 7979, Path::new("/repo/target/debug/dbee"), &[], &[], &all);
        let joined = std::env::join_paths(&want).unwrap();
        assert_eq!(env_of(&c, TOOLS_VAR), Some(Some(joined.as_os_str())), "the child gets them as DBEE_TOOLS_PATH");
        assert_eq!(TOOLS_VAR, "DBEE_TOOLS_PATH");
        // A folder counts only when its tool is there: MariaDB's /usr/bin by `mariadb-dump`.
        let only_pg18 = tool_dirs(None, |p| p == Path::new("/usr/lib/postgresql/18/bin/pg_dump"));
        assert_eq!(only_pg18, vec![PathBuf::from("/usr/lib/postgresql/18/bin")]);
        assert!(tool_dirs(None, |_| false).is_empty(), "no tool folder: the variable stays unset");
        // What an isolated run finds in the development image: Postgres 18.7 and
        // 14.25, MySQL 26.10 (its tarball in /usr/local/mysql) and MariaDB 13.0 (in /usr/bin).
        if Path::new("/usr/local/mysql/bin/mysqldump").is_file() {
            assert_eq!(tool_dirs(None, Path::is_file), want, "the dev image holds all four");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_tools_folder_holding_the_separator_sets_nothing() {
        let dirs = vec![PathBuf::from("/usr/lib/postgresql/18/bin"), PathBuf::from("/opt/a:b")];
        let c = command(Path::new("/repo"), 7979, Path::new("/repo/target/debug/dbee"), &[], &[], &dirs);
        assert_eq!(env_of(&c, TOOLS_VAR), None, "not an empty list, which would search nowhere");
    }

    #[test]
    fn run_isolated_keeps_a_given_tools_path() {
        for given in ["/opt/my-tools", ""] {
            let dirs = tool_dirs(Some(OsStr::new(given)), |_| true);
            assert!(dirs.is_empty(), "a value the caller set ({given:?}) is not replaced: {dirs:?}");
            let c = command(Path::new("/repo"), 7979, Path::new("/repo/target/debug/dbee"), &[], &[], &dirs);
            assert_eq!(env_of(&c, TOOLS_VAR), None, "the child inherits the caller's value untouched");
        }
    }

    #[test]
    fn args_take_release_port_and_the_rest() {
        let o = |a: &[&str]| parse_args(a);
        assert_eq!(o(&[]), Ok(Options { release: false, fakes: false, port: DEFAULT_PORT, rest: vec![] }));
        assert_eq!(o(&["--release", "--port", "8000"]), Ok(Options { release: true, fakes: false, port: 8000, rest: vec![] }));
        assert_eq!(o(&["--fakes", "--port", "7981"]), Ok(Options { release: false, fakes: true, port: 7981, rest: vec![] }));
        assert_eq!(
            o(&["--port", "8000", "--", "--version", "x"]),
            Ok(Options { release: false, fakes: false, port: 8000, rest: vec!["--version".into(), "x".into()] })
        );
        for bad in [&["--port"][..], &["--port", "x"], &["--port", "0"], &["--port", "99999"], &["--fast"]] {
            assert!(o(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_home_is_recreated_with_the_test_key_and_host() {
        let root = std::env::temp_dir().join(format!("dbee-isolated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let key = root.join("key");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&key, "PRIVATE KEY").unwrap();
        let stale = home_dir(&root, 7).join("stale");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "old run").unwrap();
        let home = prepare_home(&root, 7, Some((&key, "[127.0.0.1]:2222 ssh-ed25519 AAAA"))).unwrap();
        assert!(!stale.exists(), "the home starts empty");
        assert_eq!(std::fs::read_to_string(home.join(".ssh/id_ed25519")).unwrap(), "PRIVATE KEY");
        assert_eq!(std::fs::read_to_string(home.join(".ssh/known_hosts")).unwrap(), "[127.0.0.1]:2222 ssh-ed25519 AAAA\n");
        assert!(home.join(".config").is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&home.join(".ssh")), 0o700);
            assert_eq!(mode(&home.join(".ssh/id_ed25519")), 0o600);
        }
        // Without the test servers: an empty .ssh.
        let home = prepare_home(&root, 7, None).unwrap();
        assert!(home.join(".ssh").is_dir() && !home.join(".ssh/id_ed25519").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A port nothing listens on right now.
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// A connection to the run on `port` that has sent the token and checked the proof, or `None`
    /// while there is none yet.
    fn connect(root: &Path, port: u16) -> Option<(BufReader<TcpStream>, TcpStream)> {
        let text = std::fs::read_to_string(token_file(root, port)).ok()?;
        let (token, proof) = text.split_once('\n')?;
        let s = TcpStream::connect(("127.0.0.1", port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut w = s.try_clone().ok()?;
        w.write_all(format!("{token}\n").as_bytes()).ok()?;
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        let reply: serde_json::Value = serde_json::from_str(&line).ok()?;
        (reply["result"]["proof"].as_str() == Some(proof.trim_end())).then_some((r, w))
    }

    /// `ui.inspect`'s `frame`, or `None` while the app does not answer yet.
    fn inspect_frame(root: &Path, port: u16) -> Option<u64> {
        let (mut r, mut w) = connect(root, port)?;
        w.write_all(b"{\"id\":1,\"method\":\"ui.inspect\"}\n").ok()?;
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        serde_json::from_str::<serde_json::Value>(&line).ok()?["result"]["frame"].as_u64()
    }

    #[test]
    #[ignore = "timing; opens a window, run by hand: cargo test -p xtask -- --ignored --nocapture"]
    fn connection_screen_within_one_second() {
        let root = crate::root();
        let exe = build(&root, true, false).unwrap();
        let port = free_port();
        prepare_home(&root, port, None).unwrap();
        let mut cmd = command(&root, port, &exe, &[], &allowed_targets(None), &[]);
        let started = Instant::now();
        let mut child = cmd.spawn().unwrap();
        let took = loop {
            if inspect_frame(&root, port).is_some_and(|f| f >= 1) {
                break started.elapsed();
            }
            if started.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                panic!("no frame within 30 s");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        println!("connection screen drawn {took:?} after spawn (release build)");
        if let Some((_, mut w)) = connect(&root, port) {
            let _ = w.write_all(b"{\"method\":\"app.quit\"}\n");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(root.join("target").join("isolated").join(port.to_string()));
        assert!(took < Duration::from_secs(1), "{took:?}");
    }
}
