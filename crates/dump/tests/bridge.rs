//! The TLS bridge (`dbee_dump::tls::bridge`) against a fake MySQL server and fake tools (the
//! boundary, the refusals, hostile peers), and against the five MySQL-family test servers with
//! the real dump tools, directly and through the test sshd.
//!
//! Real tools: the development image's `mysqldump` 26.10 and `mariadb-dump` 13.0
//! (`require_tool!`), and older clients from the servers' own images, run with `docker run
//! --network host` (`mysqldump` 5.7.44 and 8.0.46, `mariadb-dump` 10.11): skipped without Docker
//! or the image, failing under `DBEE_REQUIRE_ORACLES=1`.
//!
//! Accounts: each server test creates its own users per authentication plugin, named
//! `m4brg_<unique>`, and drops them when it ends (also when it fails), and first drops what an
//! earlier killed run left. It dumps only the seeded `shop.customers`.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dbee_config::SslMode;
use dbee_dump::command::{ToolCommand, mysql};
use dbee_dump::secrets::RunDir;
use dbee_dump::tls::bridge::{Bridge, BridgeError, OneRunCa, Upstream};
use dbee_dump::tls::{BridgeTls, TlsInput, ToolSide, ToolTls, Via, tls_plan};
use dbee_dump::tools::{ToolEnv, ToolFamily, Version, found_major, search};
use dbee_testkit::{Kind, Server, TestDb, require_testdb, require_tool};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What must happen at once: only a failing test waits this long.
const LIMIT: Duration = Duration::from_secs(60);

/// The server tests make and drop accounts named `m4brg_*`, and drop an earlier run's first: they
/// take turns.
static SERVERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn base() -> PathBuf {
    let b = dbee_testkit::repo_root().join("target").join("dump-run");
    std::fs::create_dir_all(&b).unwrap();
    b
}

fn ring() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

// ---------------------------------------------------------------------------------------------
// The fake server and the fake tool.

/// A protocol-10 greeting packet (header included); `tls`: it offers `CLIENT_SSL`.
fn greeting(tls: bool) -> Vec<u8> {
    let caps: u16 = if tls { 0xffff } else { 0xf7ff };
    let mut g = vec![10];
    g.extend_from_slice(b"8.0.99-fake\0");
    g.extend_from_slice(&[7, 0, 0, 0]);
    g.extend_from_slice(b"abcdefgh");
    g.push(0);
    g.extend_from_slice(&caps.to_le_bytes());
    g.extend_from_slice(&[0x21, 2, 0, 0xff, 0xc1, 21]);
    g.extend_from_slice(&[0; 10]);
    g.extend_from_slice(b"ijklmnopqrst\0mysql_native_password\0");
    let mut p = vec![g.len() as u8, 0, 0, 0];
    p.extend_from_slice(&g);
    p
}

/// A client's SSLRequest: 4 + 32 bytes, sequence 1, `CLIENT_SSL | CLIENT_PROTOCOL_41 | …`.
fn ssl_request() -> Vec<u8> {
    let mut p = vec![32, 0, 0, 1];
    p.extend_from_slice(&0x01ae_8a85u32.to_le_bytes());
    p.extend_from_slice(&0x0100_0000u32.to_le_bytes());
    p.push(0x21);
    p.extend_from_slice(&[0; 23]);
    p
}

/// A HandshakeResponse41 without `CLIENT_SSL`: what a tool told to skip TLS sends first.
fn plain_login() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0x01ae_826du32.to_le_bytes());
    b.extend_from_slice(&0x0100_0000u32.to_le_bytes());
    b.push(0x21);
    b.extend_from_slice(&[0; 23]);
    b.extend_from_slice(b"root\0\x14");
    b.extend_from_slice(&[0x55; 20]);
    b.extend_from_slice(b"mysql_native_password\0");
    let mut p = vec![b.len() as u8, 0, 0, 1];
    p.extend_from_slice(&b);
    p
}

/// A CA and a certificate for `names` it signed, for the fake server; the CA's PEM file.
fn server_cert(dir: &Path, tag: &str, names: &[&str]) -> (PathBuf, Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.distinguished_name.push(rcgen::DnType::CommonName, format!("fake server CA {tag}"));
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf = rcgen::CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>()).unwrap();
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let cert = leaf.signed_by(&key, &issuer).unwrap();
    let ca_file = dir.join(format!("fake-ca-{tag}.pem"));
    std::fs::write(&ca_file, ca_cert.pem()).unwrap();
    (ca_file, vec![cert.der().clone()], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())))
}

/// What the fake server saw on its one connection.
#[derive(Default, Debug)]
struct Seen {
    /// Every byte before TLS, after its greeting.
    raw: Vec<u8>,
    /// The tool's bytes inside TLS.
    app: Vec<u8>,
    tls: Option<Result<(), String>>,
    closed: bool,
}

struct Fake {
    addr: SocketAddr,
    seen: Arc<Mutex<Seen>>,
    task: tokio::task::JoinHandle<()>,
}

impl Fake {
    fn seen<T>(&self, f: impl FnOnce(&Seen) -> T) -> T {
        f(&self.seen.lock().unwrap())
    }
}

/// A fake MySQL server on 127.0.0.1 for one connection: sends `first` as its greeting, reads the
/// 36-byte SSLRequest, accepts TLS with `cert`, reads `ping` and answers `pong`.
async fn fake_server(first: Vec<u8>, cert: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        let Ok((mut c, _)) = listener.accept().await else { return };
        let _ = c.write_all(&first).await;
        let mut req = [0u8; 36];
        let mut got = 0;
        while got < 36 {
            match c.read(&mut req[got..]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        s.lock().unwrap().raw.extend_from_slice(&req[..got]);
        let Some((chain, key)) = cert.filter(|_| got == 36) else {
            // Anything more the bridge sends before TLS is kept too.
            let mut rest = vec![0u8; 4096];
            while let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(300), c.read(&mut rest)).await {
                if n == 0 {
                    break;
                }
                s.lock().unwrap().raw.extend_from_slice(&rest[..n]);
            }
            s.lock().unwrap().closed = true;
            return;
        };
        let config = rustls::ServerConfig::builder_with_provider(ring())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        match tokio_rustls::TlsAcceptor::from(Arc::new(config)).accept(c).await {
            Err(e) => {
                s.lock().unwrap().tls = Some(Err(e.to_string()));
            }
            Ok(mut t) => {
                s.lock().unwrap().tls = Some(Ok(()));
                let mut b = [0u8; 4];
                if t.read_exact(&mut b).await.is_ok() {
                    s.lock().unwrap().app.extend_from_slice(&b);
                    let _ = t.write_all(b"pong").await;
                    let _ = t.flush().await;
                }
                let mut rest = [0u8; 64];
                while let Ok(n) = t.read(&mut rest).await {
                    if n == 0 {
                        break;
                    }
                    s.lock().unwrap().app.extend_from_slice(&rest[..n]);
                }
            }
        }
        s.lock().unwrap().closed = true;
    });
    Fake { addr, seen, task }
}

/// The bridge's plan for `mode` with the upstream `ca`, as `tls_plan` gives it for MySQL.
fn plan(mode: SslMode, ca: Option<&Path>, browse_tls: bool, via: Via, family: ToolFamily) -> BridgeTls {
    let input = TlsInput {
        family,
        tool: Version { major: 26, minor: 10, patch: 0 },
        mode,
        ca: ca.map(Path::to_path_buf),
        browse_tls,
        via,
        allow_public_key: false,
    };
    match tls_plan(&input) {
        Ok(ToolTls::Bridge(b)) => b,
        other => panic!("{mode:?}: {other:?}"),
    }
}

/// A fake tool, blocking: reads the greeting, sends `first` with its TLS ClientHello right behind
/// it (pipelined), the bytes cut at `cuts` and sent a moment apart, finishes TLS trusting
/// `ca` for `127.0.0.1`, sends `ping` and gives the answer and the bridge's certificate.
fn fake_tool(port: u16, ca: &Path, first: &[u8], cuts: &[usize], tls12_only: bool) -> Result<(Vec<u8>, CertificateDer<'static>), String> {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("connect: {e}"))?;
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut header = [0u8; 4];
    s.read_exact(&mut header).map_err(|e| format!("greeting: {e}"))?;
    let len = usize::from(header[0]) | usize::from(header[1]) << 8 | usize::from(header[2]) << 16;
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).map_err(|e| format!("greeting body: {e}"))?;
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(ca).unwrap() {
        roots.add(c.unwrap()).unwrap();
    }
    let builder = rustls::ClientConfig::builder_with_provider(ring());
    let builder = if tls12_only { builder.with_protocol_versions(&[&rustls::version::TLS12]) } else { builder.with_safe_default_protocol_versions() };
    let config = builder.unwrap().with_root_certificates(roots).with_no_client_auth();
    let mut conn = rustls::ClientConnection::new(Arc::new(config), ServerName::try_from("127.0.0.1").unwrap()).unwrap();
    let mut bytes = first.to_vec();
    conn.write_tls(&mut bytes).unwrap();
    let mut at = 0;
    let mut cuts: Vec<usize> = cuts.iter().map(|c| c % (bytes.len() + 1)).collect();
    cuts.sort_unstable();
    for cut in cuts.into_iter().chain([bytes.len()]) {
        if cut > at {
            s.write_all(&bytes[at..cut]).map_err(|e| format!("send: {e}"))?;
            std::thread::sleep(Duration::from_millis(3));
            at = cut;
        }
    }
    let mut tls = rustls::StreamOwned::new(conn, s);
    tls.write_all(b"ping").map_err(|e| format!("tls: {e}"))?;
    tls.flush().map_err(|e| format!("tls flush: {e}"))?;
    let mut answer = [0u8; 4];
    tls.read_exact(&mut answer).map_err(|e| format!("answer: {e}"))?;
    let cert = tls.conn.peer_certificates().and_then(|c| c.first()).cloned().ok_or("no certificate")?;
    Ok((answer.to_vec(), cert.into_owned()))
}

/// Runs a blocking fake tool off the runtime.
async fn tool(port: u16, ca: PathBuf, first: Vec<u8>, cuts: Vec<usize>, tls12_only: bool) -> Result<(Vec<u8>, CertificateDer<'static>), String> {
    tokio::time::timeout(LIMIT, tokio::task::spawn_blocking(move || fake_tool(port, &ca, &first, &cuts, tls12_only)))
        .await
        .expect("the fake tool hung")
        .unwrap()
}

/// A bridge to the fake server `fake`, TLS planned in `mode` against `ca`, checking `127.0.0.1`.
async fn bridge_to(fake: &Fake, mode: SslMode, ca: &Path, run: &RunDir) -> Bridge {
    let up = Upstream::Direct { host: "127.0.0.1".into(), port: fake.addr.port() };
    let bridge = Bridge::start(up, &plan(mode, Some(ca), true, Via::Direct, ToolFamily::Mysql), run).await.unwrap();
    // The fake tool is this test's own connection.
    bridge.admit_only(std::process::id());
    bridge
}

/// Waits until the fake server's connection is done.
async fn settled(fake: &Fake) {
    let deadline = tokio::time::Instant::now() + LIMIT;
    while !fake.seen(|s| s.closed) && !fake.task.is_finished() {
        assert!(tokio::time::Instant::now() < deadline, "the fake server's connection never ended");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until the bridge has a reason (or ended).
async fn error_of(bridge: &Bridge) -> Option<BridgeError> {
    let deadline = tokio::time::Instant::now() + LIMIT;
    while bridge.error().is_none() && !bridge.is_finished() {
        assert!(tokio::time::Instant::now() < deadline, "the bridge neither failed nor ended");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bridge.error()
}

// ---------------------------------------------------------------------------------------------
// The boundary and the refusals, against the fake server.

/// The tool's ClientHello right behind its SSLRequest, in one write: the bridge reads exactly the
/// 36 bytes, forwards them, and its TLS acceptor gets the whole ClientHello. With a TLS 1.3 and a
/// TLS 1.2-only client (rustls as the server toward `mysqldump` 5.7's TLS 1.2).
#[tokio::test(flavor = "multi_thread")]
async fn bridge_reads_exactly_the_ssl_request() {
    for tls12_only in [false, true] {
        let run = RunDir::create(&base()).unwrap();
        let (ca, chain, key) = server_cert(run.path(), "ok", &["127.0.0.1"]);
        let fake = fake_server(greeting(true), Some((chain, key))).await;
        let bridge = bridge_to(&fake, SslMode::VerifyFull, &ca, &run).await;
        let (answer, _) = tool(bridge.port(), run.bridge_ca(), ssl_request(), vec![], tls12_only).await.unwrap();
        assert_eq!(answer, b"pong", "TLS 1.2 only: {tls12_only}");
        settled(&fake).await;
        fake.seen(|s| {
            assert_eq!(s.raw, ssl_request(), "the server got the SSLRequest unchanged and nothing else in plain text");
            assert_eq!(s.app.get(..4), Some(&b"ping"[..]));
        });
        assert_eq!(bridge.error(), None);
    }
}

/// A tool told to skip TLS sends its login first: refused, and nothing reaches the server. So is a
/// 32-byte packet without `CLIENT_SSL`, and a tool that closes at once.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_refuses_a_first_packet_that_is_not_ssl_request() {
    let mut no_ssl = ssl_request();
    no_ssl[5] &= !0x08;
    for (first, want) in [(plain_login(), BridgeError::NotSslRequest), (no_ssl, BridgeError::NotSslRequest), (vec![], BridgeError::ToolClosed)] {
        let run = RunDir::create(&base()).unwrap();
        let (ca, chain, key) = server_cert(run.path(), "ok", &["127.0.0.1"]);
        let fake = fake_server(greeting(true), Some((chain, key))).await;
        let bridge = bridge_to(&fake, SslMode::VerifyFull, &ca, &run).await;
        let port = bridge.port();
        let sent = first.clone();
        let t = tokio::task::spawn_blocking(move || {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut g = vec![0u8; greeting(true).len()];
            s.read_exact(&mut g).unwrap();
            if sent.is_empty() {
                return Vec::new();
            }
            s.write_all(&sent).unwrap();
            let mut rest = Vec::new();
            let _ = s.read_to_end(&mut rest);
            rest
        });
        let after = tokio::time::timeout(LIMIT, t).await.unwrap().unwrap();
        assert!(after.is_empty(), "the tool got nothing after the greeting: {after:?}");
        assert_eq!(error_of(&bridge).await, Some(want.clone()));
        settled(&fake).await;
        fake.seen(|s| assert!(s.raw.is_empty() && s.app.is_empty(), "{want:?}: the server got {s:?}"));
    }
}

/// A server whose greeting lacks `CLIENT_SSL`, under a mode that needs TLS: the bridge closes
/// before the tool sees a greeting (so it has sent nothing), with the driver's own error.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_fails_like_the_driver_when_the_greeting_lacks_ssl() {
    for mode in [SslMode::Prefer, SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
        let run = RunDir::create(&base()).unwrap();
        let (ca, chain, key) = server_cert(run.path(), "ok", &["127.0.0.1"]);
        let fake = fake_server(greeting(false), Some((chain, key))).await;
        // `prefer` after a browse connection with TLS is `require` (tls_plan).
        let bridge = bridge_to(&fake, mode, &ca, &run).await;
        let port = bridge.port();
        let got = tokio::task::spawn_blocking(move || {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut all = Vec::new();
            let _ = s.read_to_end(&mut all);
            all
        });
        let got = tokio::time::timeout(LIMIT, got).await.unwrap().unwrap();
        assert!(got.is_empty(), "{mode:?}: the tool got {got:?}");
        let e = error_of(&bridge).await.unwrap();
        assert_eq!(e, BridgeError::NoTls, "{mode:?}");
        assert_eq!(e.to_db_error(), dbee_driver::DbError::Tls("the server does not offer TLS".into()), "the driver's words");
        settled(&fake).await;
        fake.seen(|s| assert!(s.raw.is_empty(), "{mode:?}: {s:?}"));
    }
}

/// dbee's own check upstream: the server's certificate from another CA (verify-ca, require with a
/// CA, verify-full), or for another name (verify-full), is refused before any byte of the tool's
/// beyond its SSLRequest reaches the server.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_upstream_rejects_a_wrong_ca() {
    let cases: [(SslMode, &str, &[&str]); 4] = [
        (SslMode::VerifyCa, "other-ca", &["127.0.0.1"]),
        (SslMode::Require, "other-ca", &["127.0.0.1"]),
        (SslMode::VerifyFull, "other-ca", &["127.0.0.1"]),
        (SslMode::VerifyFull, "other-name", &["other.example"]),
    ];
    for (mode, why, names) in cases {
        let run = RunDir::create(&base()).unwrap();
        let (right_ca, chain, key) = server_cert(run.path(), "server", names);
        let (other_ca, _, _) = server_cert(run.path(), "other", &["127.0.0.1"]);
        let ca = if why == "other-ca" { other_ca } else { right_ca };
        let fake = fake_server(greeting(true), Some((chain, key))).await;
        let bridge = bridge_to(&fake, mode, &ca, &run).await;
        let r = tool(bridge.port(), run.bridge_ca(), ssl_request(), vec![], false).await;
        assert!(r.is_err(), "{mode:?} {why}: the tool got through");
        let e = error_of(&bridge).await;
        assert!(matches!(e, Some(BridgeError::UpstreamTls(_))), "{mode:?} {why}: {e:?}");
        assert_eq!(e.unwrap().to_db_error().code(), "tls");
        settled(&fake).await;
        fake.seen(|s| {
            assert_eq!(s.raw, ssl_request(), "{mode:?} {why}");
            assert!(s.app.is_empty(), "{mode:?} {why}: the tool's bytes reached the server: {s:?}");
        });
    }
}

/// `prefer` with a CA file left in the connection's settings, after a browse connection with TLS:
/// dbee's own connection checks no certificate under `prefer`, so neither does the bridge. A
/// server whose certificate comes from another CA is served.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_under_prefer_checks_no_chain_with_a_ca_file() {
    let run = RunDir::create(&base()).unwrap();
    let (_, chain, key) = server_cert(run.path(), "server", &["127.0.0.1"]);
    let (other_ca, _, _) = server_cert(run.path(), "other", &["127.0.0.1"]);
    let fake = fake_server(greeting(true), Some((chain, key))).await;
    let bridge = bridge_to(&fake, SslMode::Prefer, &other_ca, &run).await;
    let r = tool(bridge.port(), run.bridge_ca(), ssl_request(), vec![], false).await;
    assert_eq!(r.map(|(answer, _)| answer), Ok(b"pong".to_vec()), "{:?}", bridge.error());
    settled(&fake).await;
    assert_eq!(bridge.error(), None);
}

/// A connection to `addr` is refused, or, when it reached the listen queue before the listener
/// closed, ends without a byte: the bridge never serves it.
async fn not_served(addr: SocketAddr) {
    let Ok(mut s) = tokio::net::TcpStream::connect(addr).await else { return };
    let mut b = [0u8; 16];
    match tokio::time::timeout(LIMIT, s.read(&mut b)).await {
        Err(_) => panic!("a second connection to {addr} stayed open"),
        Ok(Ok(n)) => assert_eq!(n, 0, "a second connection got {:?}", &b[..n]),
        Ok(Err(_)) => {}
    }
}

/// On Linux a connection the tool does not hold is closed before the server is reached and leaves
/// the one accept to the tool: another local process connecting first gets nothing, and the tool
/// after it is served.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn bridge_refuses_a_peer_that_is_not_the_tool() {
    let run = RunDir::create(&base()).unwrap();
    let (ca, chain, key) = server_cert(run.path(), "ok", &["127.0.0.1"]);
    let fake = fake_server(greeting(true), Some((chain, key))).await;
    let up = Upstream::Direct { host: "127.0.0.1".into(), port: fake.addr.port() };
    let bridge = Bridge::start(up, &plan(SslMode::VerifyFull, Some(&ca), true, Via::Direct, ToolFamily::Mysql), &run).await.unwrap();
    // The tool: a child process that connects once it is told the port. The intruder: this test.
    let mut tool = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!("read go; exec 3<>/dev/tcp/127.0.0.1/{}; head -c 4 <&3 | od -An -tx1", bridge.port()))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    bridge.admit_only(tool.id());
    // Served, the intruder would read the server's greeting.
    not_served(bridge.addr).await;
    let mut go = tool.stdin.take().unwrap();
    std::io::Write::write_all(&mut go, b"go\n").unwrap();
    drop(go);
    let out = tokio::task::spawn_blocking(move || tool.wait_with_output()).await.unwrap().unwrap();
    let header = greeting(true).iter().take(4).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), header, "the tool got the server's greeting");
}

/// One connection, on 127.0.0.1 only: a second is never served; dropping the bridge closes it
/// whether or not a connection came; a tool that dies ends the server's connection too.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_accepts_exactly_one() {
    let run = RunDir::create(&base()).unwrap();
    let (ca, chain, key) = server_cert(run.path(), "ok", &["127.0.0.1"]);
    let fake = fake_server(greeting(true), Some((chain, key))).await;
    let bridge = bridge_to(&fake, SslMode::VerifyFull, &ca, &run).await;
    assert!(bridge.addr.ip().is_loopback() && bridge.addr.ip() == std::net::Ipv4Addr::LOCALHOST);
    // The first connection holds its place: open, greeting read, then it dies (dropped socket).
    let mut first = tokio::net::TcpStream::connect(bridge.addr).await.unwrap();
    let mut g = vec![0u8; greeting(true).len()];
    tokio::time::timeout(LIMIT, first.read_exact(&mut g)).await.unwrap().unwrap();
    not_served(bridge.addr).await;
    drop(first);
    assert_eq!(error_of(&bridge).await, Some(BridgeError::ToolClosed));
    settled(&fake).await;
    drop(bridge);

    // A bridge nobody connected to: gone when dropped.
    let run = RunDir::create(&base()).unwrap();
    let (ca, chain, key) = server_cert(run.path(), "ok", &["127.0.0.1"]);
    let fake = fake_server(greeting(true), Some((chain, key))).await;
    let bridge = bridge_to(&fake, SslMode::VerifyFull, &ca, &run).await;
    let addr = bridge.addr;
    drop(bridge);
    let deadline = tokio::time::Instant::now() + LIMIT;
    while tokio::net::TcpStream::connect(addr).await.is_ok() {
        assert!(tokio::time::Instant::now() < deadline, "{addr} still listens after the drop");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Plain bridges take one connection too.
    let fake = fake_server(greeting(false), None).await;
    let up = Upstream::Direct { host: "127.0.0.1".into(), port: fake.addr.port() };
    let run = RunDir::create(&base()).unwrap();
    let bridge = Bridge::start(up, &plan(SslMode::Disable, None, false, Via::Direct, ToolFamily::Mysql), &run).await.unwrap();
    bridge.admit_only(std::process::id());
    let _one = tokio::net::TcpStream::connect(bridge.addr).await.unwrap();
    not_served(bridge.addr).await;
    assert!(!run.bridge_ca().exists(), "a plain bridge writes no CA");
}

/// The one-run CA as the tool reads it (OpenSSL's view): `pathlen:0`, no name constraint, valid
/// for minutes, a new one each run; its key in no file. The leaf the bridge serves: CA:FALSE,
/// for `127.0.0.1` alone, signed by that CA.
#[tokio::test(flavor = "multi_thread")]
async fn throwaway_ca_is_constrained_and_its_key_never_on_disk() {
    let openssl = require_tool!(dbee_testkit::on_path("openssl"), "openssl");
    let run = RunDir::create(&base()).unwrap();
    // The fake server's CA lies outside the run's folder, whose files are checked below.
    let (up_ca, chain, key) = server_cert(&base(), &format!("up{}", std::process::id()), &["127.0.0.1"]);
    let fake = fake_server(greeting(true), Some((chain, key))).await;
    let bridge = bridge_to(&fake, SslMode::Require, &up_ca, &run).await;
    let (answer, leaf) = tool(bridge.port(), run.bridge_ca(), ssl_request(), vec![], false).await.unwrap();
    assert_eq!(answer, b"pong");

    // The run's folder holds its lock and the CA certificate, and no key anywhere.
    let mut names: Vec<String> = std::fs::read_dir(run.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["bridge-ca.pem", "lock"]);
    let pem = std::fs::read_to_string(run.bridge_ca()).unwrap();
    assert_eq!(pem.matches("BEGIN CERTIFICATE").count(), 1, "{pem}");
    assert!(!pem.contains("PRIVATE KEY"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(run.bridge_ca()).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let x509 = |args: &[&str], file: &Path| {
        let out = std::process::Command::new(&openssl).arg("x509").args(args).arg("-in").arg(file).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let (_, text) = x509(&["-noout", "-text"], &run.bridge_ca());
    assert!(text.contains("CA:TRUE, pathlen:0"), "{text}");
    assert!(!text.contains("Name Constraints"), "no name constraint (mysqldump 5.7 refuses any): {text}");
    assert!(text.contains("Certificate Sign"), "{text}");
    assert!(text.contains("ecdsa-with-SHA256") && text.contains("P-256"), "{text}");
    assert!(x509(&["-noout", "-checkend", "300"], &run.bridge_ca()).0, "valid for at least 5 more minutes");
    assert!(!x509(&["-noout", "-checkend", "700"], &run.bridge_ca()).0, "expires within minutes");

    let leaf_file = run.path().join("leaf.der");
    std::fs::write(&leaf_file, leaf.as_ref()).unwrap();
    let (_, text) = x509(&["-inform", "DER", "-noout", "-text"], &leaf_file);
    assert!(text.contains("CA:FALSE"), "{text}");
    assert!(text.contains("IP Address:127.0.0.1") && !text.contains("DNS:"), "one name, 127.0.0.1: {text}");
    assert!(text.contains("TLS Web Server Authentication"), "{text}");
    let leaf_pem = run.path().join("leaf.pem");
    let (_, pem_text) = x509(&["-inform", "DER", "-outform", "PEM"], &leaf_file);
    std::fs::write(&leaf_pem, pem_text).unwrap();
    let verify = std::process::Command::new(&openssl).arg("verify").arg("-CAfile").arg(run.bridge_ca()).arg(&leaf_pem).output().unwrap();
    assert!(verify.status.success(), "{}", String::from_utf8_lossy(&verify.stdout));
    std::fs::remove_file(&leaf_file).unwrap();
    std::fs::remove_file(&leaf_pem).unwrap();

    // A new CA for every run.
    let other = OneRunCa::new(std::time::SystemTime::now()).unwrap();
    assert_ne!(other.ca_pem, pem);
    std::fs::remove_file(&up_ca).ok();
}

mod fuzz {
    use super::*;
    use proptest::prelude::*;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 40, ..ProptestConfig::default() })]

        /// The SSLRequest and the ClientHello behind it, cut anywhere into up to four pieces sent
        /// a moment apart: always the same handshake. One byte of the SSLRequest changed: either
        /// still an SSLRequest (the handshake works) or refused, and then the server got nothing.
        #[test]
        fn fuzzed_ssl_request_client_hello_boundary(cuts in proptest::collection::vec(0usize..600, 0..4), flip in proptest::option::of((0usize..36, 1u8..=255))) {
            let rt = rt();
            rt.block_on(async {
                let run = RunDir::create(&base()).unwrap();
                let (ca, chain, key) = server_cert(run.path(), "ok", &["127.0.0.1"]);
                let fake = fake_server(greeting(true), Some((chain, key))).await;
                let bridge = bridge_to(&fake, SslMode::VerifyFull, &ca, &run).await;
                let mut first = ssl_request();
                if let Some((at, x)) = flip {
                    first[at] ^= x;
                }
                let valid = dbee_dump::tls::bridge::is_ssl_request(&first);
                let r = tool(bridge.port(), run.bridge_ca(), first.clone(), cuts.clone(), false).await;
                drop(bridge);
                settled(&fake).await;
                if valid {
                    prop_assert_eq!(r.map(|(a, _)| a), Ok(b"pong".to_vec()));
                    fake.seen(|s| assert_eq!(s.raw, first));
                } else {
                    prop_assert!(r.is_err());
                    fake.seen(|s| assert!(s.raw.is_empty() && s.app.is_empty(), "{s:?}"));
                }
                Ok(())
            })?;
        }

        /// Any bytes as the server's first packet: the bridge closes the tool's connection
        /// cleanly unless they are a greeting with `CLIENT_SSL`, and passes on only a greeting or
        /// a server's error, unchanged.
        #[test]
        fn hostile_greeting_never_panics_on_the_wire(bytes in proptest::collection::vec(any::<u8>(), 0..200), len in 0usize..300) {
            let rt = rt();
            rt.block_on(async {
                let mut wire = vec![(len & 0xff) as u8, (len >> 8) as u8, 0, 0];
                wire.extend_from_slice(&bytes);
                let run = RunDir::create(&base()).unwrap();
                let (ca, _, _) = server_cert(run.path(), "ok", &["127.0.0.1"]);
                // A server that sends the bytes and closes.
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let server_port = listener.local_addr().unwrap().port();
                let sent = wire.clone();
                let server = tokio::spawn(async move {
                    if let Ok((mut c, _)) = listener.accept().await {
                        let _ = c.write_all(&sent).await;
                        let _ = c.shutdown().await;
                        let mut sink = [0u8; 256];
                        while let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(5), c.read(&mut sink)).await {
                            if n == 0 { break; }
                        }
                    }
                });
                let up = Upstream::Direct { host: "127.0.0.1".into(), port: server_port };
                let bridge = Bridge::start(up, &plan(SslMode::VerifyFull, Some(&ca), true, Via::Direct, ToolFamily::Mysql), &run).await.unwrap();
                bridge.admit_only(std::process::id());
                let port = bridge.port();
                let got = tokio::task::spawn_blocking(move || {
                    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                    s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
                    let _ = s.write_all(&ssl_request());
                    let mut all = Vec::new();
                    let _ = s.read_to_end(&mut all);
                    all
                });
                let got = tokio::time::timeout(Duration::from_secs(45), got).await.unwrap().unwrap();
                let e = error_of(&bridge).await;
                prop_assert!(e.is_some(), "the bridge went on: {:?}", got);
                prop_assert!(got.is_empty() || wire.starts_with(&got), "the tool got bytes the server did not send");
                server.abort();
                Ok(())
            })?;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The real servers and tools.

/// A dump tool: the dev image's (`path`), or an older one in a server image run by Docker.
#[derive(Clone, Debug)]
enum Client {
    Local { path: PathBuf, name: &'static str },
    Image { image: &'static str, tool: &'static str },
}

impl Client {
    fn family(&self) -> ToolFamily {
        let tool = match self {
            Client::Local { name, .. } => *name,
            Client::Image { tool, .. } => *tool,
        };
        if tool.starts_with("mariadb") { ToolFamily::Mariadb } else { ToolFamily::Mysql }
    }
}

/// The dev image's `mysqldump` 26.10 (exactly that major).
fn mysqldump_26() -> Option<Client> {
    let s = search(&ToolEnv::of_this_machine(vec![], vec![]), ToolFamily::Mysql);
    found_major(&s, ToolFamily::Mysql, 26).map(|f| Client::Local { path: f.path_of("mysqldump"), name: "mysqldump" })
}

/// The dev image's `mariadb-dump` 13.0 (exactly that major).
fn mariadb_dump_13() -> Option<Client> {
    let s = search(&ToolEnv::of_this_machine(vec![], vec![]), ToolFamily::Mariadb);
    found_major(&s, ToolFamily::Mariadb, 13).map(|f| Client::Local { path: f.path_of("mariadb-dump"), name: "mariadb-dump" })
}

/// `tool` from `image`, when Docker answers and has the image.
fn image_tool(image: &'static str, tool: &'static str) -> Option<Client> {
    let ok = std::process::Command::new("docker").args(["image", "inspect", "--format", "x", image]).output().is_ok_and(|o| o.status.success());
    ok.then_some(Client::Image { image, tool })
}

/// What a dump gave: success, and its output or its error lines.
struct Dumped {
    ok: bool,
    out: String,
    err: String,
}

/// Dumps `shop.customers` with `client` through `bridge` as `user`, with the arguments the product
/// builds (`command::mysql::connect`): the option file, the TLS arguments of `plan`, the bridge's CA.
/// The bridge serves only the tool started here (a tool run in a container: any process).
async fn dump(client: &Client, run: &RunDir, user: &str, password: &str, bridge: &Bridge, plan: &BridgeTls) -> Dumped {
    let port = bridge.port();
    let family = client.family();
    let program = match client {
        Client::Local { path, .. } => path.clone(),
        Client::Image { .. } => PathBuf::from("docker"),
    };
    let mut cmd = ToolCommand::new(&program, run);
    mysql::connect(&mut cmd, run, family, user, password, port, plan).unwrap();
    cmd.flag("--skip-comments").flag("--single-transaction");
    if family == ToolFamily::Mysql {
        cmd.flag("--no-tablespaces");
    }
    cmd.names(&["shop", "customers"]).unwrap();
    let mut c = match client {
        Client::Local { .. } => {
            let mut c = std::process::Command::new(&cmd.program);
            c.args(&cmd.args).env_clear().envs(cmd.env.iter().map(|(k, v)| (k, v)));
            c
        }
        Client::Image { image, tool } => {
            let dir = run.path().display().to_string();
            let mut c = std::process::Command::new("docker");
            c.args(["run", "--rm", "--network", "host", "-v", &format!("{dir}:{dir}:ro")]);
            for (k, v) in &cmd.env {
                c.arg("-e").arg(format!("{}={}", k.to_string_lossy(), v.to_string_lossy()));
            }
            c.args(["--entrypoint", tool, image]).args(&cmd.args);
            c
        }
    };
    c.current_dir(&cmd.cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let child = c.spawn().unwrap();
    match client {
        Client::Local { .. } => bridge.admit_only(child.id()),
        Client::Image { .. } => bridge.admit_any_process(),
    }
    let out = tokio::time::timeout(Duration::from_secs(120), tokio::task::spawn_blocking(move || child.wait_with_output()))
        .await
        .expect("the tool hung")
        .unwrap()
        .unwrap();
    Dumped {
        ok: out.status.success(),
        out: String::from_utf8_lossy(&out.stdout).into_owned(),
        err: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// A dump went through: exit 0 and the table's definition and rows in the output.
fn dumped_the_table(d: &Dumped) -> bool {
    d.ok && d.out.contains("CREATE TABLE `customers`") && d.out.contains("INSERT INTO `customers`")
}

/// Users of every plugin each server has, made for this test and dropped by [`Users`]'s drop.
struct Users<'a> {
    server: &'a Server,
    made: Vec<String>,
}

impl Drop for Users<'_> {
    fn drop(&mut self) {
        for u in &self.made {
            let _ = dbee_testkit::mysql(self.server, &format!("DROP USER IF EXISTS '{u}'@'%'"));
        }
    }
}

/// `root` and fresh users per authentication plugin on `server`: (user, plugin). A fresh
/// `caching_sha2_password` user logs in by full authentication the first time.
fn users<'a>(db: &TestDb, server: &'a Server) -> (Users<'a>, Vec<(String, &'static str)>) {
    // Leftovers of an earlier run that was killed.
    if let Ok(left) = dbee_testkit::mysql(server, "SELECT user FROM mysql.user WHERE user LIKE 'm4brg\\_%'") {
        for u in left.lines().map(str::trim).filter(|u| !u.is_empty()) {
            let _ = dbee_testkit::mysql(server, &format!("DROP USER IF EXISTS '{u}'@'%'"));
        }
    }
    let root_plugin = match (server.kind, server.major()) {
        (Kind::MySql, 5) | (Kind::MariaDb, _) => "mysql_native_password",
        _ => "caching_sha2_password",
    };
    let plugins: &[&'static str] = match (server.kind, server.major()) {
        (Kind::MySql, 5) => &["sha256_password"],
        (Kind::MySql, 8) => &["mysql_native_password", "sha256_password", "caching_sha2_password"],
        (Kind::MySql, _) => &["sha256_password", "caching_sha2_password"],
        _ => &["mysql_native_password"],
    };
    let pw = db.password.replace('\'', "''");
    let mut list = vec![(server.kind.info().user.to_string(), root_plugin)];
    let mut made = Users { server, made: Vec::new() };
    for plugin in plugins {
        let u = dbee_testkit::unique("m4brg");
        let create = match server.kind {
            Kind::MariaDb => format!("CREATE USER '{u}'@'%' IDENTIFIED BY '{pw}'"),
            _ => format!("CREATE USER '{u}'@'%' IDENTIFIED WITH {plugin} BY '{pw}'"),
        };
        // RELOAD: `mysqldump --single-transaction` flushes the tables first on MySQL 26.10.
        let global = if server.kind == Kind::MySql { format!("; GRANT RELOAD ON *.* TO '{u}'@'%'") } else { String::new() };
        dbee_testkit::mysql(server, &format!("{create}; GRANT SELECT, LOCK TABLES, SHOW VIEW, TRIGGER ON shop.* TO '{u}'@'%'{global}")).unwrap();
        made.made.push(u.clone());
        list.push((u, plugin));
    }
    (made, list)
}

/// The dbee modes a case runs: (name, mode, a CA file, the browse connection's TLS).
fn modes(ca: &Path) -> Vec<(&'static str, SslMode, Option<PathBuf>, bool)> {
    vec![
        ("disable", SslMode::Disable, None, false),
        ("prefer, browse without TLS", SslMode::Prefer, None, false),
        ("prefer, browse with TLS", SslMode::Prefer, None, true),
        ("require", SslMode::Require, None, false),
        ("require with CA", SslMode::Require, Some(ca.to_path_buf()), true),
        ("verify-ca", SslMode::VerifyCa, Some(ca.to_path_buf()), true),
        ("verify-full", SslMode::VerifyFull, Some(ca.to_path_buf()), true),
    ]
}

/// One dump through a new bridge; `Err` with what failed.
async fn one(client: &Client, up: Upstream, plan: &BridgeTls, user: &str, password: &str) -> Result<(), String> {
    let run = RunDir::create(&base()).unwrap();
    let bridge = Bridge::start(up, plan, &run).await.map_err(|e| e.to_string())?;
    let d = dump(client, &run, user, password, &bridge, plan).await;
    if dumped_the_table(&d) && bridge.error().is_none() {
        Ok(())
    } else {
        Err(format!("tool ok={} err=[{}] bridge={:?}", d.ok, d.err.trim(), bridge.error()))
    }
}

/// The plain mode of `prefer` without TLS on a direct link gives MySQL tools no RSA key, as
/// dbee's driver uses none there: a password that must cross in full then cannot (the driver
/// refuses the same login). Those cells are left out.
fn needs_key_without_one(plan: &BridgeTls, plugin: &str, user_is_root: bool) -> bool {
    matches!(plan.tool, ToolSide::Plain { public_key: false }) && plugin != "mysql_native_password" && !user_is_root
}

/// MySQL 5.7 with TLS on the server side of the bridge: its official image offers no cipher
/// rustls has.
fn no_shared_cipher(server: &Server, plan: &BridgeTls) -> bool {
    server.kind == Kind::MySql && server.major() == 5 && plan.upstream.is_some()
}

/// Every MySQL-family server, every dbee mode, every plugin, directly: the dev image's tools
/// verify the bridge against its one-run CA, the bridge verifies the server as dbee does.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_dump_on_each_mysql_family_server_each_mode() {
    let db = require_testdb!();
    let _turn = SERVERS.lock().await;
    let my = require_tool!(mysqldump_26(), "mysqldump 26.10");
    let ma = require_tool!(mariadb_dump_13(), "mariadb-dump 13.0");
    let mut failed = Vec::new();
    let mut ran = 0;
    for server in db.servers_of(&[Kind::MySql, Kind::MariaDb]) {
        let client = if server.kind == Kind::MariaDb { &ma } else { &my };
        let (_made, list) = users(db, server);
        for (mode_name, mode, ca, browse) in modes(&db.ca_file) {
            let plan = plan(mode, ca.as_deref(), browse, Via::Direct, client.family());
            for (user, plugin) in &list {
                if needs_key_without_one(&plan, plugin, user == "root") {
                    continue;
                }
                let up = Upstream::Direct { host: "127.0.0.1".into(), port: server.port };
                ran += 1;
                let r = one(client, up, &plan, user, &db.password).await;
                if no_shared_cipher(server, &plan) {
                    // MySQL 5.7's image offers only Diffie-Hellman ciphers, which rustls lacks: the
                    // bridge refuses as dbee's own connection does, in the driver's words.
                    if !r.as_ref().is_err_and(|e| e.contains("TLS ciphers dbee does not support")) {
                        failed.push(format!("{} {mode_name} {user}: not refused like the driver: {r:?}", server.name));
                    }
                } else if let Err(e) = r {
                    failed.push(format!("{} {mode_name} {user}({plugin}): {e}", server.name));
                }
            }
        }
    }
    eprintln!("{ran} dumps through the bridge");
    assert!(ran >= 80, "{ran}");
    assert!(failed.is_empty(), "{} of {ran} failed:\n{}", failed.len(), failed.join("\n"));
}

/// An SSH tunnel to the test sshd, over a throwaway home.
async fn tunnel(db: &TestDb) -> Arc<dbee_ssh::Tunnel> {
    let home = dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
    let cfg = dbee_config::SshConfig {
        host: "127.0.0.1".into(),
        port: db.sshd.port,
        user: db.sshd.user.clone(),
        auth: dbee_config::SshAuth::Key { path: None },
        ..dbee_config::SshConfig::default()
    };
    let env = dbee_ssh::SshEnv { ssh_dir: Some(home.ssh_dir()), agent: dbee_ssh::AgentSource::None };
    Arc::new(dbee_ssh::Tunnel::open(&cfg, &env, &dbee_ssh::SshSecrets::default(), None).await.unwrap())
}

/// Through the test sshd to `mysql80` and `mariadbnew`, the service name as the host (it resolves
/// only behind the sshd, and the bridge checks it under verify-full), every mode and plugin.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_through_the_sshd_mysql80_mariadbnew() {
    let db = require_testdb!();
    let _turn = SERVERS.lock().await;
    let my = require_tool!(mysqldump_26(), "mysqldump 26.10");
    let ma = require_tool!(mariadb_dump_13(), "mariadb-dump 13.0");
    let tunnel = tunnel(db).await;
    let mut failed = Vec::new();
    let mut ran = 0;
    for name in ["mysql80", "mariadbnew"] {
        let server = db.server(name).unwrap();
        let client = if server.kind == Kind::MariaDb { &ma } else { &my };
        let (_made, list) = users(db, server);
        for (mode_name, mode, ca, browse) in modes(&db.ca_file) {
            let plan = plan(mode, ca.as_deref(), browse, Via::Ssh, client.family());
            for (user, plugin) in &list {
                let up = Upstream::Ssh { tunnel: Arc::clone(&tunnel), host: server.name.clone(), port: server.service_port };
                ran += 1;
                if let Err(e) = one(client, up, &plan, user, &db.password).await {
                    failed.push(format!("{} {mode_name} {user}({plugin}): {e}", server.name));
                }
            }
        }
    }
    eprintln!("{ran} dumps through the sshd and the bridge");
    assert!(failed.is_empty(), "{} of {ran} failed:\n{}", failed.len(), failed.join("\n"));
    // A target the SSH server refuses: the bridge says why.
    let run = RunDir::create(&base()).unwrap();
    let plan = plan(SslMode::VerifyFull, Some(&db.ca_file), true, Via::Ssh, ToolFamily::Mysql);
    let up = Upstream::Ssh { tunnel: Arc::clone(&tunnel), host: "no-such-service.invalid".into(), port: 3306 };
    let bridge = Bridge::start(up, &plan, &run).await.unwrap();
    let d = dump(&my, &run, "root", &db.password, &bridge, &plan).await;
    assert!(!d.ok);
    assert!(matches!(bridge.error(), Some(BridgeError::Ssh(_))), "{:?}", bridge.error());
}

/// Older clients from the servers' own images: `mysqldump` 5.7.44
/// (OpenSSL 1.0.2k, TLS 1.2 only toward rustls) and 8.0.46, `mariadb-dump` 10.11; verify-full
/// and disable, directly and through the sshd.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_with_the_server_images_older_clients() {
    let db = require_testdb!();
    let _turn = SERVERS.lock().await;
    let c57 = require_tool!(image_tool("mysql:5.7", "mysqldump"), "mysqldump 5.7 (Docker image mysql:5.7)");
    let c80 = require_tool!(image_tool("mysql:8.0", "mysqldump"), "mysqldump 8.0 (Docker image mysql:8.0)");
    let c1011 = require_tool!(image_tool("mariadb:10.11", "mariadb-dump"), "mariadb-dump 10.11 (Docker image mariadb:10.11)");
    let tunnel = tunnel(db).await;
    let mut failed = Vec::new();
    let mut ran = 0;
    for (client, name) in [(&c57, "mysql57"), (&c80, "mysql80"), (&c1011, "mariadb1011")] {
        for via in [Via::Direct, Via::Ssh] {
            for (mode, ca) in [(SslMode::VerifyFull, Some(db.ca_file.as_path())), (SslMode::Require, None), (SslMode::Disable, None)] {
                let plan = plan(mode, ca, true, via, client.family());
                // `mysqldump` 5.7 (TLS 1.2 only) meets rustls through the bridge in front of 8.0:
                // the 5.7 server's TLS has no cipher rustls has.
                let name = if no_shared_cipher(db.server(name).unwrap(), &plan) { "mysql80" } else { name };
                let server = db.server(name).unwrap();
                let up = match via {
                    Via::Direct => Upstream::Direct { host: "127.0.0.1".into(), port: server.port },
                    Via::Ssh => Upstream::Ssh { tunnel: Arc::clone(&tunnel), host: server.name.clone(), port: server.service_port },
                };
                ran += 1;
                if let Err(e) = one(client, up, &plan, "root", &db.password).await {
                    failed.push(format!("{client:?} {name} {via:?} {mode:?}: {e}"));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{} of {ran} failed:\n{}", failed.len(), failed.join("\n"));
}

/// The real tools on the refusals: a tool told to skip TLS where the bridge has it, a wrong CA
/// upstream on the real server, and the tool given a CA other than the bridge's: each refused, on
/// the right side.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_refuses_real_tools_on_the_wrong_side() {
    let db = require_testdb!();
    let _turn = SERVERS.lock().await;
    let my = require_tool!(mysqldump_26(), "mysqldump 26.10");
    let ma = require_tool!(mariadb_dump_13(), "mariadb-dump 13.0");
    for (client, name) in [(&my, "mysql80"), (&ma, "mariadbnew")] {
        let server = db.server(name).unwrap();
        let up = || Upstream::Direct { host: "127.0.0.1".into(), port: server.port };
        let tls = plan(SslMode::VerifyFull, Some(&db.ca_file), true, Via::Direct, client.family());
        // The tool is told to skip TLS, the bridge expects it.
        let run = RunDir::create(&base()).unwrap();
        let bridge = Bridge::start(up(), &tls, &run).await.unwrap();
        let skip = BridgeTls { upstream: None, tool: ToolSide::Plain { public_key: true } };
        let d = dump(client, &run, "root", &db.password, &bridge, &skip).await;
        assert!(!d.ok, "{name}: a tool without TLS got through");
        assert_eq!(error_of(&bridge).await, Some(BridgeError::NotSslRequest), "{name}: {}", d.err);
        // The upstream checked against another CA.
        let run = RunDir::create(&base()).unwrap();
        let (other, _, _) = server_cert(run.path(), "other", &["127.0.0.1"]);
        let wrong = plan(SslMode::VerifyCa, Some(&other), true, Via::Direct, client.family());
        let bridge = Bridge::start(up(), &wrong, &run).await.unwrap();
        let d = dump(client, &run, "root", &db.password, &bridge, &wrong).await;
        assert!(!d.ok, "{name}: the server was accepted with a wrong CA");
        assert!(matches!(error_of(&bridge).await, Some(BridgeError::UpstreamTls(_))), "{name}: {:?}", bridge.error());
        // The tool trusts another CA than the bridge's: the tool refuses the bridge, and the bridge
        // says so. MariaDB 13's client (GnuTLS) finishes the handshake and checks the certificate
        // after it, closing before its login.
        let run = RunDir::create(&base()).unwrap();
        let bridge = Bridge::start(up(), &tls, &run).await.unwrap();
        let pem = std::fs::read_to_string(&db.ca_file).unwrap();
        std::fs::remove_file(run.bridge_ca()).unwrap();
        std::fs::write(run.bridge_ca(), pem).unwrap();
        let d = dump(client, &run, "root", &db.password, &bridge, &tls).await;
        assert!(!d.ok, "{name}: the tool accepted a bridge its CA did not sign");
        let said = d.err.to_lowercase();
        assert!(said.contains("certificate") || said.contains("verif"), "{name}: {}", d.err);
        while !bridge.is_finished() && bridge.error().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(bridge.error(), Some(BridgeError::ToolTls(_))), "{name}: {:?}", bridge.error());
    }
}

/// At least 100 connections per client and mode, directly, and through the sshd in verify-full;
/// no drop allowed. Run once per checkpoint:
/// `cargo test --workspace --test bridge bridge_soak -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "soak: 1,000 dumps, about a minute; run once per checkpoint"]
async fn bridge_soak_100_connections_per_client_and_mode() {
    let db = require_testdb!();
    let _turn = SERVERS.lock().await;
    let my = require_tool!(mysqldump_26(), "mysqldump 26.10");
    let ma = require_tool!(mariadb_dump_13(), "mariadb-dump 13.0");
    let tunnel = tunnel(db).await;
    let n = std::env::var("DBEE_SOAK").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
    let mut report = Vec::new();
    let mut failed = Vec::new();
    for (client, name) in [(&my, "mysql80"), (&ma, "mariadbnew")] {
        let server = db.server(name).unwrap();
        let cases = [
            ("disable", SslMode::Disable, None, Via::Direct),
            ("require", SslMode::Require, None, Via::Direct),
            ("verify-ca", SslMode::VerifyCa, Some(db.ca_file.as_path()), Via::Direct),
            ("verify-full", SslMode::VerifyFull, Some(db.ca_file.as_path()), Via::Direct),
            ("verify-full ssh", SslMode::VerifyFull, Some(db.ca_file.as_path()), Via::Ssh),
        ];
        for (mode_name, mode, ca, via) in cases {
            let plan = plan(mode, ca, true, via, client.family());
            let mut bad = 0;
            for _ in 0..n {
                let up = match via {
                    Via::Direct => Upstream::Direct { host: "127.0.0.1".into(), port: server.port },
                    Via::Ssh => Upstream::Ssh { tunnel: Arc::clone(&tunnel), host: server.name.clone(), port: server.service_port },
                };
                if let Err(e) = one(client, up, &plan, "root", &db.password).await {
                    bad += 1;
                    failed.push(format!("{name} {mode_name}: {e}"));
                }
            }
            report.push(format!("{name} {mode_name}: {} of {n} ok", n - bad));
        }
    }
    eprintln!("{}", report.join("\n"));
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
