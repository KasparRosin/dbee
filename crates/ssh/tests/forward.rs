//! `Tunnel::forward` against the Docker `sshd` (`cargo xtask testdb up`): the loopback listener an
//! external tool connects to. Who can connect to it and when it closes are what these tests hold.
//!
//! Safety: every test builds its own `SshEnv` over a throwaway home from `temp_home`, so the real
//! `~/.ssh` and the user's SSH agent are never touched.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dbee_config::{SshAuth, SshConfig};
use dbee_ssh::{AgentSource, Forward, SshEnv, SshError, SshSecrets, Tunnel};
use dbee_testkit::{TestDb, require_testdb, temp_home};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The limit for what must happen at once: only a failing test waits this long.
const LIMIT: Duration = Duration::from_secs(30);

async fn open(db: &TestDb) -> Arc<Tunnel> {
    let home = temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
    let cfg = SshConfig {
        host: "127.0.0.1".into(),
        port: db.sshd.port,
        user: db.sshd.user.clone(),
        auth: SshAuth::Key { path: None },
        ..SshConfig::default()
    };
    let env = SshEnv { ssh_dir: Some(home.ssh_dir()), agent: AgentSource::None };
    Arc::new(Tunnel::open(&cfg, &env, &SshSecrets::default(), None).await.unwrap())
}

/// pgnew as the sshd reaches it: `pgnew:5432`. The name resolves only behind the sshd.
fn pgnew(db: &TestDb) -> (&str, u16) {
    let s = db.server("pgnew").unwrap();
    (&s.name, s.service_port)
}

/// A forward to `host:port` that serves this test's own connections.
async fn own(tunnel: &Arc<Tunnel>, host: &str, port: u16, max_accepts: usize) -> Forward {
    let forward = tunnel.forward(host, port, max_accepts).await.unwrap();
    forward.admit_only(std::process::id());
    forward
}

/// Sends a Postgres SSLRequest and reads the one-byte answer: the connection reached Postgres.
async fn ssl_request(s: &mut TcpStream) {
    s.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).await.unwrap();
    let mut b = [0u8; 1];
    tokio::time::timeout(LIMIT, s.read_exact(&mut b)).await.unwrap().unwrap();
    assert!(b[0] == b'S' || b[0] == b'N', "{b:?}");
}

/// The connection is closed from the forward's side: a read ends (EOF or reset) without data.
async fn closed(s: &mut TcpStream) {
    let mut b = [0u8; 64];
    match tokio::time::timeout(LIMIT, s.read(&mut b)).await {
        Err(_) => panic!("the connection stayed open"),
        Ok(Ok(n)) => assert_eq!(n, 0, "the closed connection gave data"),
        Ok(Err(_)) => {}
    }
}

/// Connecting to `addr` fails within [`LIMIT`] (a dropped forward closes as its runtime cancels it).
async fn refuses(addr: SocketAddr) {
    let deadline = Instant::now() + LIMIT;
    while TcpStream::connect(addr).await.is_ok() {
        assert!(Instant::now() < deadline, "{addr} still accepts connections");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A real tool logs in through the forward, as `pg_dump` will: libpq connects to `127.0.0.1` and
/// checks the certificate against the configured name (`host=pgnew hostaddr=127.0.0.1`), which
/// resolves only behind the sshd, so the login can only have gone through the tunnel.
#[tokio::test(flavor = "multi_thread")]
async fn forward_carries_a_postgres_login() {
    let db = require_testdb!();
    let psql = dbee_testkit::require_tool!(dbee_testkit::on_path("psql"), "psql");
    let tunnel = open(db).await;
    let (host, port) = pgnew(db);
    let forward = tunnel.forward(host, port, 1).await.unwrap();
    let conninfo = format!(
        "host={host} hostaddr=127.0.0.1 port={} user=postgres dbname=dbee sslmode=verify-full sslrootcert={} connect_timeout=15",
        forward.addr.port(),
        db.ca_file.display()
    );
    let mut psql = Command::new(psql);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("PG") {
            psql.env_remove(k);
        }
    }
    psql.env("PGPASSWORD", &db.password).args(["-X", "-w", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-c"]);
    psql.arg("select current_setting('server_version_num')::int / 10000, current_user, ssl from pg_stat_ssl where pid = pg_backend_pid()");
    psql.arg(conninfo);
    psql.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let psql = psql.spawn().unwrap();
    forward.admit_only(psql.id());
    let out = tokio::task::spawn_blocking(move || psql.wait_with_output()).await.unwrap().unwrap();
    assert!(out.status.success(), "psql: {}", String::from_utf8_lossy(&out.stderr));
    let major = db.server("pgnew").unwrap().major();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("{major}|postgres|t"));
    assert_eq!(forward.error(), None);
}

/// Each connection uses up an accept; the listener closes as the last one is taken, and the
/// connections it took go on.
#[tokio::test]
async fn forward_closes_after_max_accepts() {
    let db = require_testdb!();
    let tunnel = open(db).await;
    let (host, port) = pgnew(db);
    let forward = own(&tunnel, host, port, 2).await;
    let mut a = TcpStream::connect(forward.addr).await.unwrap();
    let mut b = TcpStream::connect(forward.addr).await.unwrap();
    ssl_request(&mut a).await;
    // b's answer comes from its relay, which starts after the listener was closed.
    ssl_request(&mut b).await;
    assert!(TcpStream::connect(forward.addr).await.is_err(), "a third connection was accepted");
    assert_eq!(forward.error(), None);

    // A forward for no connection accepts none.
    let none = own(&tunnel, host, port, 0).await;
    refuses(none.addr).await;
}

/// Dropping the forward closes the connections it carries and its listener; the tunnel goes on.
#[tokio::test]
async fn dropping_the_forward_closes_its_channels() {
    let db = require_testdb!();
    let tunnel = open(db).await;
    let (host, port) = pgnew(db);
    let forward = own(&tunnel, host, port, 2).await;
    let addr = forward.addr;
    let mut a = TcpStream::connect(addr).await.unwrap();
    ssl_request(&mut a).await;
    drop(forward);
    closed(&mut a).await;
    refuses(addr).await;
    assert!(!tunnel.is_closed());
    let again = own(&tunnel, host, port, 2).await;
    let mut s = TcpStream::connect(again.addr).await.unwrap();
    ssl_request(&mut s).await;
    // Dropped off the runtime, on a plain thread, it closes too.
    let addr = again.addr;
    std::thread::spawn(move || drop(again)).join().unwrap();
    closed(&mut s).await;
    refuses(addr).await;
}

/// The forward listens on `127.0.0.1` only: the same port on another address of this machine
/// (another loopback address, IPv6 loopback, the address of the network interface) refuses, and
/// those attempts use up no accept.
#[tokio::test]
async fn forward_binds_only_127_0_0_1() {
    let db = require_testdb!();
    let tunnel = open(db).await;
    let (host, port) = pgnew(db);
    let forward = own(&tunnel, host, port, 1).await;
    assert_eq!(forward.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_ne!(forward.addr.port(), 0);
    let mut others = vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), IpAddr::V6(Ipv6Addr::LOCALHOST)];
    // The interface address a packet out would leave from (a UDP connect sends nothing).
    if let Ok(udp) = std::net::UdpSocket::bind("0.0.0.0:0")
        && udp.connect("192.0.2.1:9").is_ok()
        && let Ok(local) = udp.local_addr()
        && !local.ip().is_loopback()
    {
        others.push(local.ip());
    }
    for ip in &others {
        let other = SocketAddr::new(*ip, forward.addr.port());
        assert!(TcpStream::connect(other).await.is_err(), "the forward accepted a connection on {other}");
    }
    let mut s = TcpStream::connect(forward.addr).await.unwrap();
    ssl_request(&mut s).await;
}

/// A target the SSH server does not forward to: the forward opens, the tool's connection is closed
/// without data, the forward says why, and the tunnel goes on. A closed tunnel forwards nothing.
#[tokio::test]
async fn forward_to_a_target_the_sshd_refuses_fails_cleanly() {
    let db = require_testdb!();
    let tunnel = open(db).await;
    let forward = own(&tunnel, "pgnew", 22, 2).await;
    let mut s = TcpStream::connect(forward.addr).await.unwrap();
    closed(&mut s).await;
    match forward.error() {
        Some(SshError::Channel(m)) => assert!(m.contains("pgnew:22"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(!tunnel.is_closed());
    let (host, port) = pgnew(db);
    let working = own(&tunnel, host, port, 1).await;
    let mut ok = TcpStream::connect(working.addr).await.unwrap();
    ssl_request(&mut ok).await;
    drop((ok, working));

    tunnel.close().await;
    match tunnel.forward(host, port, 1).await {
        Err(SshError::Channel(m)) => assert!(m.contains("closed"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn forward_is_send_and_sync() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Forward>();
}

/// With one accept, the listener is closed once the tool's connection is taken: a second connect
/// is refused.
#[tokio::test]
async fn forward_with_one_accept_is_closed_after_it() {
    let db = require_testdb!();
    let tunnel = open(db).await;
    let (host, port) = pgnew(db);
    let forward = own(&tunnel, host, port, 1).await;
    let mut a = TcpStream::connect(forward.addr).await.unwrap();
    ssl_request(&mut a).await;
    refuses(forward.addr).await;
    assert_eq!(forward.error(), None);
}

/// On Linux a connection the tool does not hold is closed without being carried, and leaves the
/// accept to the tool: another local process connecting first gets nothing, the tool after it is
/// carried.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn forward_refuses_a_peer_that_is_not_the_tool() {
    let db = require_testdb!();
    let tunnel = open(db).await;
    let (host, port) = pgnew(db);
    let forward = tunnel.forward(host, port, 1).await.unwrap();
    // The tool: a child that connects when told and sends an SSLRequest; Postgres answers one byte.
    let mut tool = Command::new("bash")
        .arg("-c")
        .arg(format!(
            "read go; exec 3<>/dev/tcp/127.0.0.1/{}; printf '\\000\\000\\000\\010\\004\\322\\026\\057' >&3; head -c 1 <&3",
            forward.addr.port()
        ))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    forward.admit_only(tool.id());
    // This test is the other process: closed without a byte, and the accept is still there.
    let mut intruder = TcpStream::connect(forward.addr).await.unwrap();
    let _ = intruder.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).await;
    closed(&mut intruder).await;
    let mut go = tool.stdin.take().unwrap();
    std::io::Write::write_all(&mut go, b"go\n").unwrap();
    drop(go);
    let out = tokio::task::spawn_blocking(move || tool.wait_with_output()).await.unwrap().unwrap();
    let answer = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(answer == "S" || answer == "N", "the tool was not carried: {answer:?}");
    refuses(forward.addr).await;
    assert_eq!(forward.error(), None);
}
