//! `cargo xtask testdb up|down|status`: the Docker test servers for driver tests.
//!
//! Compose project `dbee-testdb` (`xtask/testdb/compose.yml`), all published on random `127.0.0.1`
//! ports: the database servers of [`SERVICES`] and an SSH server (`sshd`). [`SERVICES`] is the one
//! list of the database servers: the compose file takes each one's image from it, the certificate
//! its names and the sshd the list it forwards to (all through `compose.env`), `up` checks each one
//! against it, and
//! `env.json` lists them as `up` found them. What differs between database types is in
//! [`Kind::info`].
//!
//! `up` writes `<repo>/target/testdb/env.json` (always under the repo's
//! `target/`, whatever `CARGO_TARGET_DIR` says), which `dbee-testkit` reads; the shape is in
//! [`Env::to_json`]. It also writes `compose.env` there, the variables every `docker compose` call
//! passes with `--env-file`, so `exec`, `port` and `cp` parse the compose file the same way `up` did.
//!
//! `up` is idempotent: running containers and existing credentials are reused, so the seed runs
//! once. The containers are shared by every checkout and worktree on the machine, each with its own
//! `target/testdb`: when they exist, `up` takes their credentials from them and leaves them alone
//! unless run in the checkout that made them ([`plan_up`]), and `down` runs only there. New
//! credentials (no earlier `compose.env` or `env.json`, and no containers) start from a clean project.
//!
//! Last, `up` warns when a kind's dump tool on `PATH` is missing or older than the newest server of
//! that kind ([`tool_warning`]); the warning changes nothing it did.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// The compose project; nothing else on the machine is touched.
pub const PROJECT: &str = "dbee-testdb";

/// `up --wait` gives the seeds (a million rows and a 20 MB cell) this long.
const WAIT_TIMEOUT_SECS: u32 = 900;

/// A database server of the compose project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Service {
    /// The compose service, also its host name inside the project's network.
    pub name: &'static str,
    pub kind: Kind,
    /// The image it runs.
    pub image: &'static str,
    /// What its version starts with: `14` for `14.19`, `8.0` for `8.0.46`.
    pub release: &'static str,
    /// It holds the full seed: a million rows in `shop.big_rows` and the 20 MB row of `shop.big_cell`
    /// (`seed-mysql.sql` gives the others less, telling them by their host name).
    pub full_seed: bool,
}

/// Every database server, in the order `env.json` lists them. Adding one of a known kind is a row
/// here and its block in the compose file.
pub const SERVICES: [Service; 7] = [
    Service { name: "pg14", kind: Kind::Postgres, image: "postgres:14-alpine", release: "14", full_seed: true },
    // The newest Postgres major on Docker Hub when this was written: postgres:19-alpine did not exist
    // yet on 2026-10-19.
    Service { name: "pgnew", kind: Kind::Postgres, image: "postgres:18-alpine", release: "18", full_seed: true },
    // Built for amd64 only.
    Service { name: "mysql57", kind: Kind::MySql, image: "mysql:5.7", release: "5.7", full_seed: false },
    Service { name: "mysql80", kind: Kind::MySql, image: "mysql:8.0", release: "8.0", full_seed: true },
    // The newest MySQL release on Docker Hub when this was written: on 2026-10-28 mysql:26.10 was
    // `latest` and `innovation` (26.10.0); 9.7 was `lts`.
    Service { name: "mysqlnew", kind: Kind::MySql, image: "mysql:26.10", release: "26.10", full_seed: false },
    Service { name: "mariadb1011", kind: Kind::MariaDb, image: "mariadb:10.11", release: "10.11", full_seed: false },
    // The newest MariaDB release on Docker Hub when this was written: on 2026-10-28 mariadb:13.0 was
    // `latest` (13.0.2); 13.1 existed only as -rc, and 12.3 was `lts`.
    Service { name: "mariadbnew", kind: Kind::MariaDb, image: "mariadb:13.0", release: "13.0", full_seed: true },
];

/// A database server's type, by the id dbee saves it under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Postgres,
    MySql,
    MariaDb,
}

/// What `up` needs to know of a database type.
pub struct KindInfo {
    pub id: &'static str,
    /// What `status` calls it.
    pub product: &'static str,
    /// The port its servers listen on inside the network (the compose file's block for the kind
    /// publishes it).
    pub port: u16,
    /// Its client inside a server's container.
    pub client: Client,
    /// Prints the server's version: `14.19`, `8.0.46`.
    pub version_sql: &'static str,
    /// The client and its arguments for a TLS connection with the CA checked, when `up` checks one
    /// (Postgres's TLS is checked by `dbee-testkit`'s smoke test).
    pub tls: Option<&'static [&'static str]>,
    /// Its export tool on the machine the tests run on, whose version `up` checks ([`tool_warning`]).
    pub dump_tool: &'static str,
}

/// A database client inside a server's container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    /// `psql` as `postgres` on database `dbee`.
    Psql,
    /// The `mysql` client or one taking the same arguments (`mariadb`), as `root`.
    MySql(&'static str),
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Postgres, Kind::MySql, Kind::MariaDb];

    /// The one `match` on a kind.
    pub fn info(self) -> &'static KindInfo {
        match self {
            Kind::Postgres => &KindInfo {
                id: "postgres",
                product: "Postgres",
                port: 5432,
                client: Client::Psql,
                version_sql: "SELECT split_part(current_setting('server_version'), ' ', 1)",
                tls: None,
                dump_tool: "pg_dump",
            },
            Kind::MySql => &KindInfo {
                id: "mysql",
                product: "MySQL",
                port: 3306,
                client: Client::MySql("mysql"),
                version_sql: "SELECT SUBSTRING_INDEX(VERSION(), '-', 1)",
                tls: Some(&["mysql", "--ssl-mode=VERIFY_CA"]),
                dump_tool: "mysqldump",
            },
            Kind::MariaDb => &KindInfo {
                id: "mariadb",
                product: "MariaDB",
                port: 3306,
                client: Client::MySql("mariadb"),
                version_sql: "SELECT SUBSTRING_INDEX(VERSION(), '-', 1)",
                tls: Some(&["mariadb", "--ssl", "--ssl-verify-server-cert"]),
                dump_tool: "mariadb-dump",
            },
        }
    }

    pub fn id(self) -> &'static str {
        self.info().id
    }

    pub fn from_id(id: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.id() == id)
    }
}

/// The compose file's variables besides the images ([`image_var`]).
const VAR_PASSWORD: &str = "DBEE_TEST_PASSWORD";
const VAR_PASSPHRASE: &str = "DBEE_TEST_PASSPHRASE";
/// The database services' names, comma-separated, for the servers' certificate.
const VAR_HOSTS: &str = "DBEE_TEST_HOSTS";
/// The database services as the sshd reaches them, `name:port` comma-separated: all it forwards to.
const VAR_FORWARDS: &str = "DBEE_TEST_FORWARDS";

/// The variable the compose file takes `service`'s image from: `DBEE_IMAGE_PG14`.
fn image_var(service: &str) -> String {
    format!("DBEE_IMAGE_{}", service.to_ascii_uppercase())
}

/// [`VAR_HOSTS`]'s value.
fn hosts() -> String {
    SERVICES.iter().map(|s| s.name).collect::<Vec<_>>().join(",")
}

/// [`VAR_FORWARDS`]'s value.
fn forwards() -> String {
    SERVICES.iter().map(|s| format!("{}:{}", s.name, s.kind.info().port)).collect::<Vec<_>>().join(",")
}

/// The `PermitOpen=` list of the sshd's `/proc/1/cmdline`, comma-separated as [`forwards`] writes
/// it. sshd sets its own process title, one line that goes on after the list (`[listener] …`), so
/// the list is the `host:port` words after `PermitOpen=`.
fn permit_open(cmdline: &str) -> Option<String> {
    let (_, rest) = cmdline.split_once("PermitOpen=")?;
    let words: Vec<&str> = rest.split(|c: char| c == '\0' || c.is_whitespace()).take_while(|w| w.contains(':') && !w.starts_with('[')).collect();
    Some(words.join(","))
}

/// Each service's image variable and image.
fn images() -> Vec<(String, String)> {
    SERVICES.iter().map(|s| (image_var(s.name), s.image.to_owned())).collect()
}

/// A database server as `up` found it. `version` is what the server prints (`14.19`, `8.0.46`,
/// `10.11.19`); `port` is on `127.0.0.1`, `service_port` inside the network, where the sshd
/// reaches it as `name:service_port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    pub kind: Kind,
    pub version: String,
    pub port: u16,
    pub service_port: u16,
    pub full_seed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sshd {
    pub port: u16,
    pub user: String,
    pub password_user: String,
    pub known_hosts_line: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    pub plain: PathBuf,
    pub encrypted: PathBuf,
    pub passphrase: String,
    pub rsa: PathBuf,
}

/// The contents of `env.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    pub password: String,
    pub servers: Vec<Server>,
    pub sshd: Sshd,
    pub keys: Keys,
    pub ca_file: PathBuf,
}

impl Env {
    /// The binding shape read by `dbee-testkit`.
    pub fn to_json(&self) -> Value {
        let path = |p: &Path| Value::String(p.to_string_lossy().into_owned());
        let server = |s: &Server| {
            json!({
                "name": s.name,
                "kind": s.kind.id(),
                "version": s.version,
                "port": s.port,
                "servicePort": s.service_port,
                "fullSeed": s.full_seed,
            })
        };
        json!({
            "password": self.password,
            "servers": self.servers.iter().map(server).collect::<Vec<_>>(),
            "sshd": {
                "port": self.sshd.port,
                "user": self.sshd.user,
                "passwordUser": self.sshd.password_user,
                "knownHostsLine": self.sshd.known_hosts_line,
            },
            "keys": {
                "plain": path(&self.keys.plain),
                "encrypted": path(&self.keys.encrypted),
                "passphrase": self.keys.passphrase,
                "rsa": path(&self.keys.rsa),
            },
            "caFile": path(&self.ca_file),
        })
    }

    pub fn from_json(v: &Value) -> Option<Env> {
        let text = |v: &Value, k: &str| v.get(k)?.as_str().map(str::to_owned);
        let port = |v: &Value, k: &str| u16::try_from(v.get(k)?.as_u64()?).ok();
        let mut servers = Vec::new();
        for s in v.get("servers")?.as_array()? {
            servers.push(Server {
                name: text(s, "name")?,
                kind: Kind::from_id(&text(s, "kind")?)?,
                version: text(s, "version")?,
                port: port(s, "port")?,
                service_port: port(s, "servicePort")?,
                full_seed: s.get("fullSeed")?.as_bool()?,
            });
        }
        let sshd = v.get("sshd")?;
        let keys = v.get("keys")?;
        Some(Env {
            password: text(v, "password")?,
            servers,
            sshd: Sshd {
                port: port(sshd, "port")?,
                user: text(sshd, "user")?,
                password_user: text(sshd, "passwordUser")?,
                known_hosts_line: text(sshd, "knownHostsLine")?,
            },
            keys: Keys {
                plain: text(keys, "plain")?.into(),
                encrypted: text(keys, "encrypted")?.into(),
                passphrase: text(keys, "passphrase")?,
                rsa: text(keys, "rsa")?.into(),
            },
            ca_file: text(v, "caFile")?.into(),
        })
    }
}

/// Write `env` to `path` (directories created, mode 0600 on unix: it holds the password).
pub fn write_env(path: &Path, env: &Env) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&env.to_json()).map_err(|e| format!("env.json: {e}"))?;
    write_private(path, &format!("{text}\n"))
}

pub fn read_env(path: &Path) -> Option<Env> {
    let text = std::fs::read_to_string(path).ok()?;
    Env::from_json(&serde_json::from_str(&text).ok()?)
}

/// The values the compose file interpolates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ComposeVars {
    password: String,
    passphrase: String,
    /// [`VAR_HOSTS`].
    hosts: String,
    /// [`VAR_FORWARDS`].
    forwards: String,
    /// Each service's [`image_var`] and image, in [`SERVICES`] order.
    images: Vec<(String, String)>,
}

impl ComposeVars {
    /// The variables for [`SERVICES`] with these credentials.
    fn new(password: String, passphrase: String) -> ComposeVars {
        ComposeVars { password, passphrase, hosts: hosts(), forwards: forwards(), images: images() }
    }

    fn render(&self) -> String {
        let mut text = "# Written by `cargo xtask testdb up`; passed to every docker compose call with --env-file.\n".to_owned();
        for (var, value) in
            [(VAR_PASSWORD, &self.password), (VAR_PASSPHRASE, &self.passphrase), (VAR_HOSTS, &self.hosts), (VAR_FORWARDS, &self.forwards)]
        {
            text.push_str(&format!("{var}={value}\n"));
        }
        for (var, image) in &self.images {
            text.push_str(&format!("{var}={image}\n"));
        }
        text
    }

    /// The file's values; `None` when one of [`SERVICES`]' variables is missing or empty.
    fn parse(text: &str) -> Option<ComposeVars> {
        let get =
            |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        let mut images = Vec::new();
        for s in &SERVICES {
            let var = image_var(s.name);
            let image = get(&var)?;
            images.push((var, image));
        }
        Some(ComposeVars {
            password: get(VAR_PASSWORD)?,
            passphrase: get(VAR_PASSPHRASE)?,
            hosts: get(VAR_HOSTS)?,
            forwards: get(VAR_FORWARDS)?,
            images,
        })
    }

    /// The images, names and forwards these variables give are the ones [`SERVICES`] has.
    fn current(&self) -> bool {
        self.hosts == hosts() && self.forwards == forwards() && self.images == images()
    }
}

/// `<repo>/target/testdb`.
pub fn state_dir(root: &Path) -> PathBuf {
    root.join("target").join("testdb")
}

fn env_path(root: &Path) -> PathBuf {
    state_dir(root).join("env.json")
}

fn compose_env_path(root: &Path) -> PathBuf {
    state_dir(root).join("compose.env")
}

fn keys_dir(root: &Path) -> PathBuf {
    state_dir(root).join("keys")
}

fn compose_file(root: &Path) -> PathBuf {
    root.join("xtask").join("testdb").join("compose.yml")
}

/// `cargo xtask testdb <args>`.
pub fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    match args {
        ["up"] => up(root).map(|env| print_env(root, &env)),
        ["down"] => down(root),
        ["status"] => status(root),
        _ => Err("usage: cargo xtask testdb up|down|status".into()),
    }
}

/// `docker info` answers.
pub fn docker_available() -> bool {
    Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `docker compose -p dbee-testdb -f <compose.yml> --env-file <compose.env>`. Before the first `up`
/// there is no env file, and one written before a variable existed lacks it; placeholders for what
/// the file does not set then let `down` and `status` parse the compose file.
///
/// Builds attach no provenance or SBOM attestations, which would give every rebuild of the tools
/// image a new id, so `up --build` would recreate `init` and `sshd`. The variable does this for
/// any Compose; the compose file's `provenance`/`sbom` keys are refused by older ones (GitHub's).
fn compose(root: &Path) -> Command {
    compose_with(root, &compose_file(root))
}

/// [`compose`] with another checkout's compose file `file` (the one the running servers were made
/// from, [`plan_up`]); the env file is still this checkout's.
fn compose_with(root: &Path, file: &Path) -> Command {
    let mut c = Command::new("docker");
    c.current_dir(root).stdin(Stdio::null()).env("BUILDX_NO_DEFAULT_ATTESTATIONS", "1");
    c.arg("compose").args(["-p", PROJECT, "-f"]).arg(file);
    let env_file = compose_env_path(root);
    let in_file = std::fs::read_to_string(&env_file).ok();
    if in_file.is_some() {
        c.arg("--env-file").arg(env_file);
    }
    let mut placeholders = vec![
        (VAR_PASSWORD.to_owned(), "unset".to_owned()),
        (VAR_PASSPHRASE.to_owned(), "unset".to_owned()),
        (VAR_HOSTS.to_owned(), hosts()),
        (VAR_FORWARDS.to_owned(), forwards()),
    ];
    placeholders.extend(images());
    for (var, placeholder) in placeholders {
        if in_file.as_deref().is_some_and(|text| sets(text, &var)) {
            c.env_remove(&var);
        } else {
            c.env(&var, placeholder);
        }
    }
    c
}

/// `text`, an env file, has a line `var=…`.
fn sets(text: &str, var: &str) -> bool {
    text.lines().any(|l| l.strip_prefix(var).is_some_and(|rest| rest.starts_with('=')))
}

/// Run with inherited output.
fn run_shown(mut cmd: Command, what: &str) -> Result<(), String> {
    eprintln!("$ {what}");
    let status = cmd.status().map_err(|e| format!("{what}: failed to spawn: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{what}: exited with {status}")) }
}

/// Run and return stdout.
fn run_captured(mut cmd: Command, what: &str) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("{what}: failed to spawn: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{what}: exited with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// 24 hex characters from std's randomly keyed hasher.
fn secret() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    let mut out = String::with_capacity(32);
    while out.len() < 24 {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_usize(out.len());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out.truncate(24);
    out
}

/// The port in `docker compose port` output (`127.0.0.1:49153`).
fn parse_port(out: &str) -> Option<u16> {
    let line = out.lines().map(str::trim).find(|l| !l.is_empty())?;
    line.rsplit(':').next()?.parse().ok().filter(|p| *p != 0)
}

/// A `known_hosts` line for the host key `pubkey` (`ssh-ed25519 AAAA… comment`) on a local port.
fn known_hosts_line(port: u16, pubkey: &str) -> Option<String> {
    let mut fields = pubkey.split_whitespace();
    let (kind, key) = (fields.next()?, fields.next()?);
    Some(format!("[127.0.0.1]:{port} {kind} {key}"))
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    set_private(&tmp)?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(unix)]
fn set_private(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("chmod {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn set_private(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Credentials to reuse: `compose.env` (what the containers were created with), else `env.json`
/// when it lists every service at its release.
fn existing_vars(root: &Path) -> Option<ComposeVars> {
    let from_file = std::fs::read_to_string(compose_env_path(root)).ok().and_then(|t| ComposeVars::parse(&t));
    let vars = from_file.or_else(|| {
        let env = read_env(&env_path(root))?;
        let listed = |s: &Service| env.servers.iter().any(|e| e.name == s.name && e.version.starts_with(&format!("{}.", s.release)));
        SERVICES.iter().all(listed).then(|| ComposeVars::new(env.password, env.keys.passphrase))
    })?;
    // Another image or another set of services needs fresh data directories and certificates.
    vars.current().then_some(vars)
}

/// A container of the project, as `docker inspect` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    /// Its compose service (`com.docker.compose.service`).
    service: String,
    /// The compose file it was created from (`com.docker.compose.project.config_files`).
    config_file: PathBuf,
    image: String,
    /// Its environment, `NAME=value` lines.
    env: Vec<String>,
    /// `running`, `exited`, …
    state: String,
    /// Its health check's status, when it has one.
    health: Option<String>,
    exit_code: i64,
}

/// The containers `docker ps` listed (`ids`) as `docker inspect` reports them (`v`), and each
/// listed one it does not report readably, as `<id> (<name>)`.
fn found_from_inspect(ids: &[&str], v: &Value) -> (Vec<Found>, Vec<String>) {
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let one = |c: &Value| {
        let (config, state) = (c.get("Config")?, c.get("State")?);
        let labels = config.get("Labels")?;
        Some(Found {
            service: text(labels, "com.docker.compose.service")?,
            config_file: text(labels, "com.docker.compose.project.config_files")?.into(),
            image: text(config, "Image")?,
            env: config
                .get("Env")
                .and_then(Value::as_array)
                .map(|e| e.iter().filter_map(|l| l.as_str().map(str::to_owned)).collect())
                .unwrap_or_default(),
            state: text(state, "Status")?,
            health: state.get("Health").and_then(|h| text(h, "Status")),
            exit_code: state.get("ExitCode").and_then(Value::as_i64).unwrap_or(-1),
        })
    };
    let reported = v.as_array().map(Vec::as_slice).unwrap_or_default();
    let (mut found, mut unreadable) = (Vec::new(), Vec::new());
    for id in ids {
        let entry = reported.iter().find(|c| text(c, "Id").is_some_and(|full| full.starts_with(id)));
        match entry.and_then(one) {
            Some(f) => found.push(f),
            None => unreadable.push(match entry.and_then(|c| text(c, "Name")) {
                Some(name) => format!("{id} ({})", name.trim_start_matches('/')),
                None => (*id).to_owned(),
            }),
        }
    }
    (found, unreadable)
}

/// Refuses when Docker listed containers it did not report readably: the decisions below would
/// otherwise take them for absent, and with none left, for a project to make anew.
fn refuse_unreadable(unreadable: &[String], what: &str) -> Result<(), String> {
    if unreadable.is_empty() {
        return Ok(());
    }
    Err(format!(
        "`{what}` left the test servers alone: Docker lists containers of project {PROJECT} that `docker inspect` did not report \
         readably ({}). Look at them with `docker inspect <id>`; when they are not what the other checkouts are using, \
         remove them by hand (`docker rm -f <id>`) and run it again",
        unreadable.join(", ")
    ))
}

/// The project's containers, and those listed but not readable ([`found_from_inspect`]). None is
/// two empty lists.
fn project_containers() -> Result<(Vec<Found>, Vec<String>), String> {
    let mut ps = Command::new("docker");
    ps.stdin(Stdio::null()).args(["ps", "--all", "--quiet", "--filter", &format!("label=com.docker.compose.project={PROJECT}")]);
    let ids = run_captured(ps, "docker ps (the test servers' containers)")?;
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut inspect = Command::new("docker");
    inspect.stdin(Stdio::null()).arg("inspect").args(&ids);
    let out = run_captured(inspect, "docker inspect (the test servers' containers)")?;
    let v: Value = serde_json::from_str(&out).map_err(|e| format!("docker inspect: {e}"))?;
    Ok(found_from_inspect(&ids, &v))
}

/// The compose file the containers were made from: one for all of them, else `Err`.
fn owner(found: &[Found]) -> Result<Option<&Path>, String> {
    let Some(first) = found.first() else { return Ok(None) };
    match found.iter().find(|f| f.config_file != first.config_file) {
        None => Ok(Some(&first.config_file)),
        Some(other) => Err(format!(
            "the test servers were made from two compose files ({} and {}): run `cargo xtask testdb down` in one of those checkouts",
            first.config_file.display(),
            other.config_file.display()
        )),
    }
}

/// The checkout a compose file `<checkout>/xtask/testdb/compose.yml` belongs to.
fn checkout_of(compose_file: &Path) -> &Path {
    compose_file.ancestors().nth(3).unwrap_or(compose_file)
}

/// The credentials and images the containers run with, read from their environment; `None` when
/// a container they come from is missing.
fn running_vars(found: &[Found]) -> Option<ComposeVars> {
    let var = |service: &str, name: &str| {
        let f = found.iter().find(|f| f.service == service)?;
        f.env.iter().find_map(|l| l.strip_prefix(name)?.strip_prefix('=')).map(str::to_owned)
    };
    let mut images = Vec::new();
    for s in &SERVICES {
        images.push((image_var(s.name), found.iter().find(|f| f.service == s.name)?.image.clone()));
    }
    Some(ComposeVars {
        password: var("sshd", VAR_PASSWORD)?,
        passphrase: var("init", VAR_PASSPHRASE)?,
        hosts: var("init", VAR_HOSTS)?,
        forwards: var("sshd", VAR_FORWARDS)?,
        images,
    })
}

/// Every server runs and is healthy, and `init` finished.
fn all_ready(found: &[Found]) -> bool {
    let ready = |name: &str| found.iter().any(|f| f.service == name && f.state == "running" && f.health.as_deref() == Some("healthy"));
    SERVICES.iter().all(|s| ready(s.name)) && ready("sshd") && found.iter().any(|f| f.service == "init" && f.state == "exited" && f.exit_code == 0)
}

/// What `up` does, decided from the project's containers before it touches any.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    /// The credentials and images to write to `compose.env`; `None`: new credentials.
    vars: Option<ComposeVars>,
    /// `down -v` first, to clear volumes made with other credentials.
    clean: bool,
    /// What `docker compose up` does; `None`: the servers run, `up` leaves them alone.
    up: Option<Up>,
}

/// The `docker compose up` a plan runs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Up {
    /// The checkout that owns the servers (or makes them): `up --build` with its own file, which
    /// applies its edits.
    Build(PathBuf),
    /// Another checkout: only the stopped `services` are started, from the owner's compose `file`,
    /// with no build and no recreate of anything, so a running server is never touched.
    Start { file: PathBuf, services: Vec<String> },
}

impl Up {
    /// The compose file `up` runs with.
    fn file(&self) -> &Path {
        match self {
            Up::Build(file) | Up::Start { file, .. } => file,
        }
    }

    /// The arguments after `docker compose -f <file>`.
    fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = ["up", "-d", "--wait", "--wait-timeout", &WAIT_TIMEOUT_SECS.to_string()].map(String::from).to_vec();
        match self {
            Up::Build(_) => args.push("--build".into()),
            Up::Start { services, .. } => {
                args.extend(["--no-build", "--no-recreate", "--no-deps"].map(String::from));
                args.extend(services.iter().cloned());
            }
        }
        args
    }
}

/// The servers (and the sshd) whose containers do not run: what another checkout may start.
fn stopped_services(found: &[Found]) -> Vec<String> {
    found.iter().filter(|f| f.service != "init" && f.state != "running").map(|f| f.service.clone()).collect()
}

/// `up`'s decision. `found` are the project's containers, `unreadable` those Docker listed but did
/// not report readably (any refuses), `own` this checkout's compose file,
/// `own_vars` its `compose.env` ([`existing_vars`]), and `owner_exists` whether the compose file
/// the containers were made from is still there.
///
/// The containers are shared by every checkout on the machine, and `docker compose up` recreates
/// a container whose definition differs from the one it was made with: other credentials, or a
/// compose file at another path (the database servers bind-mount their seed from beside it). So
/// when containers exist, their own credentials are used, and only the checkout that made them
/// runs `up` with its own file; another checkout runs it with that one, and only to start what
/// does not run. Only a project without containers is cleaned or made new.
fn plan_up(found: &[Found], unreadable: &[String], own: &Path, own_vars: Option<ComposeVars>, owner_exists: bool) -> Result<Plan, String> {
    refuse_unreadable(unreadable, "cargo xtask testdb up")?;
    let Some(owner) = owner(found)? else {
        return Ok(Plan { clean: own_vars.is_none(), vars: own_vars, up: Some(Up::Build(own.to_path_buf())) });
    };
    let made_in = checkout_of(owner).display();
    let vars = running_vars(found)
        .ok_or_else(|| format!("the test servers made in {made_in} are incomplete: run `cargo xtask testdb down` there, then `up`"))?;
    if !vars.current() {
        return Err(format!(
            "the test servers made in {made_in} run other images or services than this checkout's SERVICES: \
             they are left alone; replacing them is `cargo xtask testdb down` there, then `up`"
        ));
    }
    let stopped = stopped_services(found);
    let up = if owner == own {
        Some(Up::Build(own.to_path_buf()))
    } else if all_ready(found) || stopped.is_empty() {
        // Running but not (yet) healthy is left alone: the checks below say which server fails.
        None
    } else if owner_exists {
        Some(Up::Start { file: owner.to_path_buf(), services: stopped })
    } else {
        return Err(format!(
            "some test servers do not run, and {}, which they were made from, is gone: run `cargo xtask testdb down`, then `up`",
            owner.display()
        ));
    };
    Ok(Plan { vars: Some(vars), clean: false, up })
}

/// `down`'s decision: refused when no container was made in this checkout and one was made in
/// another that is still there (`exists`), as other checkouts may be using them.
fn check_down(found: &[Found], unreadable: &[String], own: &Path, exists: impl Fn(&Path) -> bool) -> Result<(), String> {
    refuse_unreadable(unreadable, "cargo xtask testdb down")?;
    if found.iter().any(|f| f.config_file == own) {
        return Ok(());
    }
    match found.iter().find(|f| exists(&f.config_file)) {
        Some(f) => Err(format!(
            "the test servers were made in {} and other checkouts may be using them: run `cargo xtask testdb down` there",
            checkout_of(&f.config_file).display()
        )),
        None => Ok(()),
    }
}

fn compose_port(root: &Path, service: &str, port: u16) -> Result<u16, String> {
    let mut c = compose(root);
    c.args(["port", service, &port.to_string()]);
    let out = run_captured(c, &format!("docker compose port {service} {port}"))?;
    parse_port(&out).ok_or_else(|| format!("docker compose port {service} {port}: no port in {out:?}"))
}

/// Runs `sql` with the kind's client inside the service's container and returns what it prints,
/// trimmed. The password reaches a MySQL client as `MYSQL_PWD`, not as an argument.
fn query(root: &Path, s: &Service, password: &str, sql: &str) -> Result<String, String> {
    let mut c = compose(root);
    match s.kind.info().client {
        Client::Psql => {
            c.args(["exec", "-T", s.name, "psql", "-U", "postgres", "-d", "dbee", "-At", "-c", sql]);
        }
        Client::MySql(program) => {
            c.env("MYSQL_PWD", password);
            c.args(["exec", "-T", "-e", "MYSQL_PWD", s.name, program, "--user=root", "--batch", "--skip-column-names"]);
            c.arg(format!("--execute={sql}"));
        }
    }
    Ok(run_captured(c, &format!("a query on {}", s.name))?.trim().to_owned())
}

/// The cipher of a TLS connection to a service with its own client over TCP, the CA checked
/// (`/secrets/ca.crt`). A server that cannot agree on a cipher fails here, not later as a driver
/// test's mystery (MySQL 5.7's image has none for an ECDSA key).
fn tls_cipher(root: &Path, s: &Service, client: &[&str], password: &str) -> Result<String, String> {
    let mut c = compose(root);
    c.env("MYSQL_PWD", password);
    c.args(["exec", "-T", "-e", "MYSQL_PWD", s.name]);
    c.args(client);
    c.args(["--ssl-ca=/secrets/ca.crt", "--host=127.0.0.1", "--protocol=TCP", "--user=root", "--batch", "--skip-column-names"]);
    c.arg("--execute=SHOW SESSION STATUS LIKE 'Ssl_cipher'");
    let out = run_captured(c, &format!("a TLS connection to {}", s.name))?;
    match out.split_whitespace().nth(1) {
        Some(cipher) => Ok(cipher.to_owned()),
        None => Err(format!("a TLS connection to {}: no cipher in {out:?}", s.name)),
    }
}

/// Checks the running service against its row: its version and its seed, and its TLS where the
/// kind has a check. The server as `env.json` lists it.
fn check(root: &Path, s: &Service, password: &str) -> Result<Server, String> {
    let info = s.kind.info();
    let version = query(root, s, password, info.version_sql)?;
    if !version.starts_with(&format!("{}.", s.release)) {
        return Err(format!("{} runs {} {version}, expected {}", s.name, info.product, s.release));
    }
    if let Some(client) = info.tls {
        tls_cipher(root, s, client, password)?;
    }
    let full = query(root, s, password, "SELECT COUNT(*) FROM shop.big_cell")? == "1";
    if full != s.full_seed {
        return Err(format!("{}: the seed's big tables are {}, but its row in SERVICES says otherwise", s.name, if full { "full" } else { "light" }));
    }
    Ok(Server {
        name: s.name.into(),
        kind: s.kind,
        version,
        port: compose_port(root, s.name, info.port)?,
        service_port: info.port,
        full_seed: s.full_seed,
    })
}

/// The release a version text starts with, as numbers: `[18, 7]` for `18.7`, `[13, 0, 2]` for
/// `13.0.2-MariaDB`, `[19]` for `19devel`; `None` without a leading number.
fn release_parts(text: &str) -> Option<Vec<u32>> {
    let mut parts = Vec::new();
    for part in text.split('.') {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        let Ok(n) = digits.parse() else { break };
        parts.push(n);
        if digits.len() < part.len() {
            break;
        }
    }
    (!parts.is_empty()).then_some(parts)
}

/// The family and version a dump tool's `--version` line names (the forms `dbee-dump` reads;
/// `dbee_dump::tools::parse_version_line` is the product's reading, which `xtask` does not build
/// on, as `dbee-dump` brings the keyring stack): `(PostgreSQL) 18.7`, `Ver 26.10.0`,
/// `Ver 10.13 Distrib 5.7.44,`, `Distrib 10.11.19-MariaDB,`, `from 13.0.2-MariaDB,`.
fn tool_version(line: &str) -> Option<(Kind, String)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let after = |word: &str| words.iter().position(|w| *w == word).and_then(|i| words.get(i + 1)).copied();
    if let Some(v) = after("(PostgreSQL)") {
        return Some((Kind::Postgres, v.to_owned()));
    }
    let token = after("from").or_else(|| after("Distrib")).or_else(|| after("Ver"))?.trim_end_matches(',');
    match token.split_once("-MariaDB") {
        Some((v, _)) => Some((Kind::MariaDb, v.to_owned())),
        None => Some((Kind::MySql, token.to_owned())),
    }
}

/// `up`'s warning about `kind`'s dump tool on `PATH` ([`KindInfo::dump_tool`]), from the first
/// line of its `--version` (`None`: it did not run): missing, of another family, or older than
/// the newest server of `kind` in [`SERVICES`], compared on as many parts as that server's
/// release has. A bump of [`SERVICES`] without the tools' bump then shows here, before the tool
/// tests skip (or fail under `DBEE_REQUIRE_ORACLES=1`).
fn tool_warning(kind: Kind, line: Option<&str>) -> Option<String> {
    let newest = SERVICES.iter().filter(|s| s.kind == kind).filter_map(|s| Some((release_parts(s.release)?, s))).max_by(|a, b| a.0.cmp(&b.0))?;
    let (info, tool) = (kind.info(), kind.info().dump_tool);
    let hint = "the tool tests skip, or fail under DBEE_REQUIRE_ORACLES=1: install the database tools docs/testing.md §3 lists";
    let Some(line) = line else {
        return Some(format!("warning: {tool} is not on PATH: {hint}"));
    };
    let found = tool_version(line).and_then(|(family, text)| Some((family, release_parts(&text)?)));
    let Some((family, version)) = found else {
        return Some(format!("warning: {tool} on PATH did not tell its version ({line:?}): {hint}"));
    };
    if family != kind {
        return Some(format!("warning: {tool} on PATH is {}'s, not {}'s: {hint}", family.info().product, info.product));
    }
    let (release, server) = newest;
    let shown = version.iter().map(u32::to_string).collect::<Vec<_>>().join(".");
    (version.iter().take(release.len()).copied().collect::<Vec<_>>() < release)
        .then(|| format!("warning: {tool} {shown} is older than {}'s {} {}: {hint}", server.name, info.product, server.release))
}

/// The first line `tool --version` prints on stdout, run from `PATH`; `None` when it does not run.
fn tool_line(tool: &str) -> Option<String> {
    let out = Command::new(tool).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().next().map(str::to_owned)
}

/// Start (or reuse) the servers and write `env.json`.
pub fn up(root: &Path) -> Result<Env, String> {
    if !docker_available() {
        return Err("Docker is not available".into());
    }
    let (found, unreadable) = project_containers()?;
    let owner_exists = owner(&found).ok().flatten().is_some_and(Path::exists);
    let plan = plan_up(&found, &unreadable, &compose_file(root), existing_vars(root), owner_exists)?;
    if plan.clean {
        // New credentials and no containers: volumes from an earlier run hold other passwords and keys.
        let mut c = compose(root);
        c.args(["down", "-v", "--remove-orphans"]);
        run_shown(c, "docker compose down -v (new credentials, no containers)")?;
    }
    let vars = plan.vars.unwrap_or_else(|| ComposeVars::new(secret(), secret()));
    write_private(&compose_env_path(root), &vars.render())?;

    match plan.up {
        Some(up) => {
            let mut c = compose_with(root, up.file());
            let args = up.args();
            c.args(&args);
            run_shown(c, &format!("docker compose -f {} {}", up.file().display(), args.join(" ")))?;
        }
        None => eprintln!("the test servers run, made in another checkout: reusing them as they are"),
    }

    let servers = SERVICES.iter().map(|s| check(root, s, &vars.password)).collect::<Result<Vec<_>, _>>()?;
    let ssh = compose_port(root, "sshd", 22)?;
    // The running sshd forwards to the servers of SERVICES (the compose file passes them).
    let mut c = compose(root);
    c.args(["exec", "-T", "sshd", "cat", "/proc/1/cmdline"]);
    let cmdline = run_captured(c, "read the sshd's command line")?;
    if permit_open(&cmdline).as_deref() != Some(forwards().as_str()) {
        return Err(format!("the sshd forwards to {:?}, not to the servers of SERVICES ({})", permit_open(&cmdline), forwards()));
    }

    let keys = keys_dir(root);
    if keys.exists() {
        std::fs::remove_dir_all(&keys).map_err(|e| format!("{}: {e}", keys.display()))?;
    }
    std::fs::create_dir_all(&keys).map_err(|e| format!("{}: {e}", keys.display()))?;
    let mut c = compose(root);
    c.args(["cp", "sshd:/secrets/."]).arg(&keys);
    run_captured(c, "docker compose cp sshd:/secrets/.")?;
    // tools-init.sh's completion marker is not a key, and mysql/server.key is server.key again.
    let _ = std::fs::remove_file(keys.join(".done"));
    let _ = std::fs::remove_dir_all(keys.join("mysql"));
    for entry in std::fs::read_dir(&keys).map_err(|e| format!("{}: {e}", keys.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", keys.display()))?;
        if entry.path().is_file() {
            set_private(&entry.path())?;
        }
    }

    let mut c = compose(root);
    c.args(["exec", "-T", "sshd", "cat", "/etc/ssh/ssh_host_ed25519_key.pub"]);
    let host_key = run_captured(c, "read the sshd host key")?;
    let known_hosts_line = known_hosts_line(ssh, &host_key).ok_or_else(|| format!("sshd host key: unexpected {host_key:?}"))?;

    let env = Env {
        password: vars.password,
        servers,
        sshd: Sshd { port: ssh, user: "dbee".into(), password_user: "dbeepw".into(), known_hosts_line },
        keys: Keys { plain: keys.join("id_ed25519"), encrypted: keys.join("id_ed25519_enc"), passphrase: vars.passphrase, rsa: keys.join("id_rsa") },
        ca_file: keys.join("ca.crt"),
    };
    write_env(&env_path(root), &env)?;
    // Only a warning: what the tools are never changes what `up` does to the servers.
    for kind in Kind::ALL {
        if let Some(warning) = tool_warning(kind, tool_line(kind.info().dump_tool).as_deref()) {
            eprintln!("{warning}");
        }
    }
    Ok(env)
}

fn print_env(root: &Path, env: &Env) {
    println!("test servers ({PROJECT}):");
    for s in &env.servers {
        println!("  {:<11} {:<17} 127.0.0.1:{}", s.name, format!("{} {}", s.kind.info().product, s.version), s.port);
    }
    println!("  {:<11} {:<17} 127.0.0.1:{} (users {}, {})", "sshd", "SSH", env.sshd.port, env.sshd.user, env.sshd.password_user);
    println!("env file: {}", env_path(root).display());
}

/// Stop and remove the servers, their volumes and `target/testdb`; only in the checkout that made
/// them ([`check_down`]).
pub fn down(root: &Path) -> Result<(), String> {
    if !docker_available() {
        return Err("Docker is not available".into());
    }
    let (found, unreadable) = project_containers()?;
    // A checkout whose existence cannot be read counts as there.
    check_down(&found, &unreadable, &compose_file(root), |p| p.try_exists().unwrap_or(true))?;
    let mut c = compose(root);
    c.args(["down", "-v", "--remove-orphans"]);
    run_shown(c, "docker compose down -v")?;
    let dir = state_dir(root);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    Ok(())
}

/// Print the env file's servers and `docker compose ps`.
pub fn status(root: &Path) -> Result<(), String> {
    match read_env(&env_path(root)) {
        Some(env) => print_env(root, &env),
        None => println!("no env file at {} (run `cargo xtask testdb up`)", env_path(root).display()),
    }
    if !docker_available() {
        println!("Docker is not available");
        return Ok(());
    }
    let mut c = compose(root);
    c.args(["ps", "--all"]);
    run_shown(c, "docker compose ps --all")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn server(name: &str, kind: Kind, version: &str, port: u16, full_seed: bool) -> Server {
        Server { name: name.into(), kind, version: version.into(), port, service_port: kind.info().port, full_seed }
    }

    #[test]
    fn env_json_round_trip() {
        let keys = PathBuf::from("/repo/target/testdb/keys");
        let env = Env {
            password: "0123456789abcdef01234567".into(),
            servers: vec![
                server("pg14", Kind::Postgres, "14.19", 49_001, true),
                server("pgnew", Kind::Postgres, "18.0", 49_002, true),
                server("mysql57", Kind::MySql, "5.7.44", 49_004, false),
                server("mariadbnew", Kind::MariaDb, "13.0.2", 49_005, true),
            ],
            sshd: Sshd {
                port: 49_003,
                user: "dbee".into(),
                password_user: "dbeepw".into(),
                known_hosts_line: "[127.0.0.1]:49003 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample".into(),
            },
            keys: Keys {
                plain: keys.join("id_ed25519"),
                encrypted: keys.join("id_ed25519_enc"),
                passphrase: "fedcba9876543210fedcba98".into(),
                rsa: keys.join("id_rsa"),
            },
            ca_file: keys.join("ca.crt"),
        };
        let dir = std::env::temp_dir().join(format!("dbee-xtask-env-{}", std::process::id()));
        let path = dir.join("env.json");
        write_env(&path, &env).unwrap();
        let back = read_env(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(back, env);
        assert_eq!(back.servers[1].port, 49_002);
        assert_eq!(back.sshd.port, 49_003);
        assert_eq!(back.servers[3].kind, Kind::MariaDb);
        assert_eq!((back.servers[0].service_port, back.servers[2].service_port), (5432, 3306));
        assert!(!back.servers[2].full_seed && back.servers[3].full_seed);
        assert_eq!(back.keys.encrypted, keys.join("id_ed25519_enc"));
        assert_eq!(back.ca_file, keys.join("ca.crt"));
    }

    #[test]
    fn env_json_has_the_binding_keys() {
        let v: Value = serde_json::from_str(
            r#"{"password":"p","servers":[{"name":"pg14","kind":"postgres","version":"14.19","port":1,"servicePort":5432,"fullSeed":true},
                                          {"name":"mysql80","kind":"mysql","version":"8.0.46","port":4,"servicePort":3306,"fullSeed":true},
                                          {"name":"mariadb1011","kind":"mariadb","version":"10.11.19","port":5,"servicePort":3306,"fullSeed":false}],
                "sshd":{"port":3,"user":"dbee","passwordUser":"dbeepw","knownHostsLine":"[127.0.0.1]:3 ssh-ed25519 AAAA"},
                "keys":{"plain":"/k/id_ed25519","encrypted":"/k/id_ed25519_enc","passphrase":"q","rsa":"/k/id_rsa"},
                "caFile":"/k/ca.crt"}"#,
        )
        .unwrap();
        let env = Env::from_json(&v).unwrap();
        assert_eq!(env.to_json(), v);
        assert_eq!(env.sshd.known_hosts_line, "[127.0.0.1]:3 ssh-ed25519 AAAA");
        // A port that does not fit in u16 is not an env file.
        let mut bad = v.clone();
        bad["sshd"]["port"] = json!(70_000);
        assert!(Env::from_json(&bad).is_none());
        // Only the known kinds.
        let mut bad = v.clone();
        bad["servers"][1]["kind"] = json!("percona");
        assert!(Env::from_json(&bad).is_none());
    }

    #[test]
    fn services_are_one_list() {
        let names: Vec<&str> = SERVICES.iter().map(|s| s.name).collect();
        assert_eq!(names, ["pg14", "pgnew", "mysql57", "mysql80", "mysqlnew", "mariadb1011", "mariadbnew"]);
        let full: Vec<&str> = SERVICES.iter().filter(|s| s.full_seed).map(|s| s.name).collect();
        assert_eq!(full, ["pg14", "pgnew", "mysql80", "mariadbnew"]);
        for s in &SERVICES {
            assert!(s.image.split_once(':').is_some_and(|(_, tag)| tag.starts_with(s.release)), "{s:?}");
            assert_eq!(names.iter().filter(|n| **n == s.name).count(), 1, "{}", s.name);
        }
        for k in Kind::ALL {
            assert_eq!(Kind::from_id(k.id()), Some(k));
        }
        assert_eq!(Kind::from_id("sqlite"), None, "no server");
        assert_eq!(image_var("mariadb1011"), "DBEE_IMAGE_MARIADB1011");
        // The sshd forwards to every server, and to nothing else.
        assert_eq!(forwards(), "pg14:5432,pgnew:5432,mysql57:3306,mysql80:3306,mysqlnew:3306,mariadb1011:3306,mariadbnew:3306");
        let listed = forwards().replace(',', " ");
        assert_eq!(permit_open(&format!("sshd: /usr/sbin/sshd -D -e -o PermitOpen={listed} [listener] 0 of 100-100 startups")), Some(forwards()));
        assert_eq!(permit_open(&format!("/usr/sbin/sshd\0-D\0-e\0-o\0PermitOpen={listed}\0")), Some(forwards()));
        assert_eq!(permit_open("/usr/sbin/sshd\0-D\0-e\0"), None);
    }

    #[test]
    fn compose_vars_round_trip() {
        let vars = ComposeVars::new("abc".into(), "def".into());
        assert!(vars.current());
        assert_eq!(ComposeVars::parse(&vars.render()), Some(vars.clone()));
        assert!(vars.render().contains("DBEE_IMAGE_PGNEW=postgres:18-alpine\n"), "{}", vars.render());
        assert!(vars.render().contains("DBEE_TEST_HOSTS=pg14,pgnew,mysql57,mysql80,mysqlnew,mariadb1011,mariadbnew\n"));
        assert!(vars.render().contains("DBEE_TEST_FORWARDS=pg14:5432,"), "{}", vars.render());
        let without = |var: &str| vars.render().lines().filter(|l| !l.starts_with(var)).collect::<Vec<_>>().join("\n");
        assert_eq!(ComposeVars::parse(&without(VAR_PASSWORD)), None);
        assert_eq!(ComposeVars::parse(&vars.render().replace("DBEE_TEST_PASSWORD=abc", "DBEE_TEST_PASSWORD=")), None);
        // A compose.env from before a service existed: new credentials, a clean project.
        assert_eq!(ComposeVars::parse(&without("DBEE_IMAGE_MYSQLNEW")), None);
        assert_eq!(ComposeVars::parse("PG_NEWEST=18\nDBEE_TEST_PASSWORD=abc\nDBEE_TEST_PASSPHRASE=def\n"), None);
        // Another image is not current.
        let mut other = vars.clone();
        other.images[4].1 = "mysql:9.7".into();
        assert!(!other.current());
        assert!(!ComposeVars { hosts: "pg14".into(), ..vars.clone() }.current());
        assert!(!ComposeVars { forwards: "pg14:5432".into(), ..vars }.current());
    }

    #[test]
    fn an_env_file_without_some_variables_still_parses() {
        let root = std::env::temp_dir().join(format!("dbee-xtask-compose-{}", std::process::id()));
        write_private(&compose_env_path(&root), "DBEE_TEST_PASSWORD=pw\nDBEE_TEST_PASSPHRASE=pp\nDBEE_IMAGE_PG14=postgres:14-alpine\n").unwrap();
        let c = compose(&root);
        let envs: Vec<_> = c.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        std::fs::remove_dir_all(&root).unwrap();
        // The file's own values win; what it lacks gets a placeholder.
        assert!(envs.contains(&("DBEE_IMAGE_PG14".into(), None)), "{envs:?}");
        assert!(envs.contains(&("DBEE_TEST_PASSWORD".into(), None)), "{envs:?}");
        assert!(envs.contains(&("DBEE_IMAGE_MYSQLNEW".into(), Some("mysql:26.10".into()))), "{envs:?}");
        assert!(envs.contains(&("DBEE_TEST_HOSTS".into(), Some(hosts()))), "{envs:?}");
        assert!(envs.contains(&("DBEE_TEST_FORWARDS".into(), Some(forwards()))), "{envs:?}");
        assert!(c.get_args().any(|a| a == "--env-file"));
        assert!(sets("A=1\nDBEE_IMAGE_PG14=x\n", "DBEE_IMAGE_PG14") && !sets("DBEE_IMAGE_PG14_X=1\n", "DBEE_IMAGE_PG14"));
    }

    const MAIN: &str = "/home/u/dbee/xtask/testdb/compose.yml";
    const WORKTREE: &str = "/home/u/dbee/target/wt/b/xtask/testdb/compose.yml";

    /// The project as `up` leaves it: every container made from `owner` with password `pw`.
    fn project(owner: &str, pw: &str) -> Vec<Found> {
        let vars = ComposeVars::new(pw.into(), format!("{pw}-phrase"));
        let found = |service: &str, image: &str, env: Vec<String>| Found {
            service: service.into(),
            config_file: owner.into(),
            image: image.into(),
            env,
            state: "running".into(),
            health: Some("healthy".into()),
            exit_code: 0,
        };
        let mut out: Vec<Found> = SERVICES.iter().map(|s| found(s.name, s.image, vec![format!("MYSQL_ROOT_PASSWORD={pw}")])).collect();
        out.push(found(
            "sshd",
            "dbee-testdb-tools:local",
            vec![format!("{VAR_PASSWORD}={}", vars.password), format!("{VAR_FORWARDS}={}", vars.forwards), "PATH=/usr/bin".into()],
        ));
        out.push(Found {
            state: "exited".into(),
            health: None,
            ..found("init", "dbee-testdb-tools:local", vec![format!("{VAR_PASSPHRASE}={}", vars.passphrase), format!("{VAR_HOSTS}={}", vars.hosts)])
        });
        out
    }

    fn stopped(mut found: Vec<Found>, service: &str) -> Vec<Found> {
        for f in found.iter_mut().filter(|f| f.service == service) {
            (f.state, f.health, f.exit_code) = ("exited".into(), None, 137);
        }
        found
    }

    #[test]
    fn up_from_a_second_checkout_reuses_running_containers() {
        let running = ComposeVars::new("pw".into(), "pw-phrase".into());
        // With no compose.env, with another checkout's credentials, and with the same ones: the
        // servers run healthy, so `up` neither cleans nor runs `docker compose up`, and writes the
        // credentials the containers run with.
        for own in [None, Some(ComposeVars::new("other".into(), "other-phrase".into())), Some(running.clone())] {
            let plan = plan_up(&project(MAIN, "pw"), &[], Path::new(WORKTREE), own.clone(), true);
            assert_eq!(plan, Ok(Plan { vars: Some(running.clone()), clean: false, up: None }), "own {own:?}");
        }
        // A server that stopped is started with the compose file it was made from: from that path
        // and with those credentials `docker compose up` recreates none of the others.
        let plan = plan_up(&stopped(project(MAIN, "pw"), "mysql57"), &[], Path::new(WORKTREE), None, true);
        let start = Up::Start { file: MAIN.into(), services: vec!["mysql57".into()] };
        assert_eq!(plan, Ok(Plan { vars: Some(running.clone()), clean: false, up: Some(start) }));
        // That checkout is gone: nothing is started from another path.
        let gone = plan_up(&stopped(project(MAIN, "pw"), "mysql57"), &[], Path::new(WORKTREE), None, false);
        assert!(gone.as_ref().is_err_and(|e| e.contains(MAIN) && e.contains("testdb down")), "{gone:?}");
    }

    #[test]
    fn missing_compose_env_never_runs_down() {
        for found in [project(MAIN, "pw"), stopped(project(MAIN, "pw"), "pg14"), stopped(stopped(project(MAIN, "pw"), "sshd"), "pgnew")] {
            for own in [WORKTREE, MAIN] {
                let plan = plan_up(&found, &[], Path::new(own), None, true);
                assert!(plan.as_ref().is_ok_and(|p| !p.clean && p.vars.is_some()), "{own}: {plan:?}");
            }
        }
    }

    #[test]
    fn up_with_no_containers_creates_them() {
        // Nothing runs, so nothing is disturbed: new credentials start from clean volumes.
        let fresh = plan_up(&[], &[], Path::new(WORKTREE), None, false);
        assert_eq!(fresh, Ok(Plan { vars: None, clean: true, up: Some(Up::Build(WORKTREE.into())) }));
        let own = ComposeVars::new("pw".into(), "pp".into());
        let again = plan_up(&[], &[], Path::new(WORKTREE), Some(own.clone()), false);
        assert_eq!(again, Ok(Plan { vars: Some(own), clean: false, up: Some(Up::Build(WORKTREE.into())) }));
    }

    #[test]
    fn up_in_the_owning_checkout_keeps_the_running_credentials() {
        let running = ComposeVars::new("pw".into(), "pw-phrase".into());
        // Its own `up --build` applies its own edits; a compose.env with other credentials would
        // recreate every server on volumes holding the old password, so the containers' win.
        let plan = plan_up(&project(MAIN, "pw"), &[], Path::new(MAIN), Some(ComposeVars::new("x".into(), "y".into())), true);
        assert_eq!(plan, Ok(Plan { vars: Some(running), clean: false, up: Some(Up::Build(MAIN.into())) }));
    }

    #[test]
    fn non_owner_with_one_stopped_server_starts_only_it() {
        let plan = plan_up(&stopped(project(MAIN, "pw"), "mysql57"), &[], Path::new(WORKTREE), None, true).unwrap();
        let up = plan.up.unwrap();
        assert_eq!(up.file(), Path::new(MAIN));
        let args = up.args();
        assert_eq!(args.last().map(String::as_str), Some("mysql57"), "{args:?}");
        for flag in ["--no-build", "--no-recreate", "--no-deps"] {
            assert!(args.iter().any(|a| a == flag), "{flag}: {args:?}");
        }
        assert!(!args.iter().any(|a| a == "--build"), "{args:?}");
        // No running service is named: Compose would act on it.
        let named: Vec<&String> = args.iter().filter(|a| project(MAIN, "pw").iter().any(|f| &f.service == *a)).collect();
        assert_eq!(named, ["mysql57"]);
    }

    #[test]
    fn non_owner_plan_never_builds() {
        let states = [
            project(MAIN, "pw"),
            stopped(project(MAIN, "pw"), "mysql57"),
            stopped(project(MAIN, "pw"), "pg14"),
            stopped(stopped(project(MAIN, "pw"), "sshd"), "pgnew"),
            stopped(project(MAIN, "pw"), "init"),
            {
                let mut unhealthy = project(MAIN, "pw");
                unhealthy[0].health = Some("starting".into());
                unhealthy
            },
        ];
        for found in states {
            for own in [None, Some(ComposeVars::new("x".into(), "y".into()))] {
                for exists in [true, false] {
                    let Ok(plan) = plan_up(&found, &[], Path::new(WORKTREE), own.clone(), exists) else { continue };
                    assert!(!plan.clean, "{plan:?}");
                    let Some(up) = plan.up else { continue };
                    let args = up.args();
                    assert!(!args.iter().any(|a| a == "--build"), "{args:?}");
                    let running: Vec<&Found> = found.iter().filter(|f| f.state == "running").collect();
                    assert!(!running.iter().any(|f| args.contains(&f.service)), "a running service is named: {args:?}");
                    assert!(matches!(up, Up::Start { ref services, .. } if !services.is_empty()), "{up:?}");
                }
            }
        }
    }

    #[test]
    fn up_refuses_a_project_it_cannot_reuse() {
        // Servers of other images (another SERVICES): reusing them fails the checks, replacing them
        // breaks whoever uses them. `down` is a deliberate step.
        let mut other = project(MAIN, "pw");
        other[4].image = "mysql:9.7".into();
        // A project missing a container: its credentials cannot be read back.
        let partial: Vec<Found> = project(MAIN, "pw").into_iter().filter(|f| f.service != "init").collect();
        // Containers made from two compose files.
        let mut mixed = project(MAIN, "pw");
        mixed[0].config_file = WORKTREE.into();
        for found in [other, partial, mixed] {
            for own in [WORKTREE, MAIN] {
                let plan = plan_up(&found, &[], Path::new(own), None, true);
                assert!(plan.as_ref().is_err_and(|e| e.contains("testdb down")), "{own}: {plan:?}");
            }
        }
    }

    #[test]
    fn down_only_from_the_checkout_that_made_the_servers() {
        let all = |_: &Path| true;
        assert_eq!(check_down(&project(MAIN, "pw"), &[], Path::new(MAIN), all), Ok(()));
        assert_eq!(check_down(&[], &[], Path::new(WORKTREE), all), Ok(()));
        let refused = check_down(&project(MAIN, "pw"), &[], Path::new(WORKTREE), all);
        assert!(refused.as_ref().is_err_and(|e| e.contains("made in /home/u/dbee and")), "{refused:?}");
        // That checkout is gone: no one else can take them down.
        assert_eq!(check_down(&project(MAIN, "pw"), &[], Path::new(WORKTREE), |_: &Path| false), Ok(()));
        // Made from two compose files, this one among them.
        let mut mixed = project(MAIN, "pw");
        mixed[0].config_file = WORKTREE.into();
        assert_eq!(check_down(&mixed, &[], Path::new(WORKTREE), all), Ok(()));
    }

    #[test]
    fn unreadable_containers_refuse_up() {
        // Docker listed a container that could not be read: "no containers" or "all healthy" would
        // be a guess, and the guess that nothing runs is the one that removes the servers.
        let unreadable = ["0123456789ab (dbee-testdb-pg14-1)".to_owned()];
        for found in [Vec::new(), project(MAIN, "pw")] {
            for (own, own_vars) in [(WORKTREE, None), (MAIN, Some(ComposeVars::new("pw".into(), "pp".into())))] {
                let plan = plan_up(&found, &unreadable, Path::new(own), own_vars, true);
                assert!(plan.as_ref().is_err_and(|e| e.contains("0123456789ab (dbee-testdb-pg14-1)")), "{own}: {plan:?}");
            }
        }
    }

    #[test]
    fn unreadable_containers_refuse_down() {
        let unreadable = ["0123456789ab".to_owned()];
        for found in [Vec::new(), project(MAIN, "pw")] {
            for own in [WORKTREE, MAIN] {
                let down = check_down(&found, &unreadable, Path::new(own), |_: &Path| false);
                assert!(down.as_ref().is_err_and(|e| e.contains("0123456789ab")), "{own}: {down:?}");
            }
        }
    }

    #[test]
    fn containers_from_docker_inspect() {
        let v: Value = serde_json::from_str(
            r#"[{"Id":"aaaaaaaaaaaa0000","Name":"/dbee-testdb-pg14-1",
                 "Config":{"Image":"postgres:14-alpine","Env":["POSTGRES_PASSWORD=pw","PATH=/bin"],
                  "Labels":{"com.docker.compose.service":"pg14","com.docker.compose.project.config_files":"/r/xtask/testdb/compose.yml"}},
                 "State":{"Status":"running","ExitCode":0,"Health":{"Status":"healthy"}}},
                {"Id":"bbbbbbbbbbbb0000","Name":"/dbee-testdb-init-1",
                 "Config":{"Image":"dbee-testdb-tools:local","Env":null,
                  "Labels":{"com.docker.compose.service":"init","com.docker.compose.project.config_files":"/r/xtask/testdb/compose.yml"}},
                 "State":{"Status":"exited","ExitCode":0}},
                {"Id":"cccccccccccc0000","Name":"/dbee-testdb-sshd-1",
                 "Config":{"Image":"x","Labels":{"com.docker.compose.service":"sshd"}},"State":{"Status":"running","ExitCode":0}}]"#,
        )
        .unwrap();
        let ids = ["aaaaaaaaaaaa", "bbbbbbbbbbbb", "cccccccccccc", "dddddddddddd"];
        let (found, unreadable) = found_from_inspect(&ids, &v);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].service, "pg14");
        assert_eq!(found[0].config_file, PathBuf::from("/r/xtask/testdb/compose.yml"));
        assert_eq!(found[0].env, ["POSTGRES_PASSWORD=pw", "PATH=/bin"]);
        assert_eq!((found[0].state.as_str(), found[0].health.as_deref()), ("running", Some("healthy")));
        assert_eq!((found[1].service.as_str(), found[1].state.as_str(), found[1].health.as_deref(), found[1].exit_code), ("init", "exited", None, 0));
        assert!(found[1].env.is_empty());
        // Listed but without its compose file label, and listed but not reported at all.
        assert_eq!(unreadable, ["cccccccccccc (dbee-testdb-sshd-1)", "dddddddddddd"]);
        // Output that is not a list of containers reads none of them.
        assert_eq!(
            found_from_inspect(&ids[..2], &json!({"Id": "aaaaaaaaaaaa"})),
            (Vec::new(), vec!["aaaaaaaaaaaa".to_owned(), "bbbbbbbbbbbb".to_owned()])
        );
    }

    #[test]
    fn secrets_are_24_hex_and_differ() {
        let (a, b) = (secret(), secret());
        assert_eq!(a.len(), 24);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn port_from_compose_output() {
        assert_eq!(parse_port("127.0.0.1:49153\n"), Some(49_153));
        assert_eq!(parse_port("\n[::1]:5432\n"), Some(5432));
        assert_eq!(parse_port(""), None);
        assert_eq!(parse_port("127.0.0.1:0"), None);
        assert_eq!(parse_port("127.0.0.1:99999"), None);
    }

    #[test]
    fn known_hosts_line_from_host_key() {
        assert_eq!(known_hosts_line(2222, "ssh-ed25519 AAAAC3Nza dbee-testdb-host\n").as_deref(), Some("[127.0.0.1]:2222 ssh-ed25519 AAAAC3Nza"));
        assert_eq!(known_hosts_line(2222, "garbage"), None);
    }

    #[test]
    fn testdb_tool_check_names_an_old_tool() {
        // The development image's tools, and a newer one: no warning.
        for (kind, line) in [
            (Kind::Postgres, "pg_dump (PostgreSQL) 18.7 (Ubuntu 18.7-1.pgdg26.04+5)"),
            (Kind::Postgres, "pg_dump (PostgreSQL) 19devel"),
            (Kind::MySql, "mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)"),
            (Kind::MariaDb, "mariadb-dump from 13.0.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)"),
        ] {
            assert_eq!(tool_warning(kind, Some(line)), None, "{line}");
        }
        // Older than the newest server of its family: the tool, its version, the server and its release.
        let old = |kind, line| tool_warning(kind, Some(line)).unwrap_or_default();
        let w = old(Kind::Postgres, "pg_dump (PostgreSQL) 14.25 (Ubuntu 14.25-1.pgdg26.04+1)");
        assert!(w.starts_with("warning: pg_dump 14.25 is older than pgnew's Postgres 18"), "{w}");
        assert!(w.contains("DBEE_REQUIRE_ORACLES=1") && w.contains("docs/testing.md"), "{w}");
        let w = old(Kind::MySql, "mysqldump  Ver 8.0.46 for Linux on x86_64 (MySQL Community Server - GPL)");
        assert!(w.starts_with("warning: mysqldump 8.0.46 is older than mysqlnew's MySQL 26.10"), "{w}");
        let w = old(Kind::MySql, "mysqldump  Ver 10.13 Distrib 5.7.44, for Linux (x86_64)");
        assert!(w.starts_with("warning: mysqldump 5.7.44 is older than mysqlnew's MySQL 26.10"), "{w}");
        let w = old(Kind::MariaDb, "mariadb-dump  Ver 10.19 Distrib 10.11.19-MariaDB, for debian-linux-gnu (x86_64)");
        assert!(w.starts_with("warning: mariadb-dump 10.11.19 is older than mariadbnew's MariaDB 13.0"), "{w}");
        // MariaDB's mysqldump is no MySQL tool.
        let w = old(Kind::MySql, "mysqldump  Ver 10.19 Distrib 10.11.19-MariaDB, for debian-linux-gnu (x86_64)");
        assert!(w.starts_with("warning: mysqldump on PATH is MariaDB's, not MySQL's"), "{w}");
        // Missing, or no version line dbee reads.
        let w = tool_warning(Kind::MariaDb, None).unwrap_or_default();
        assert!(w.starts_with("warning: mariadb-dump is not on PATH"), "{w}");
        let w = old(Kind::Postgres, "pg_dump: unknown option");
        assert!(w.starts_with("warning: pg_dump on PATH did not tell its version"), "{w}");
    }
}
