//! The local TLS bridge for `mysqldump` and `mariadb-dump`, for a database export.
//!
//! MySQL's and MariaDB's tools check a server's certificate against the name they connect to,
//! which through any local forward is `127.0.0.1`. So dbee stands in the middle on the loopback
//! interface for one run, and neither side's check is weakened:
//!
//! - **Toward the tool** the bridge is a TLS server with a certificate for `127.0.0.1`, signed by
//!   a CA made for this run alone ([`OneRunCa`]): ECDSA P-256, `pathLenConstraint = 0`, valid for
//!   [`CA_VALIDITY`], one leaf, and **no name constraint**: `mysqldump` 5.7, linked to OpenSSL
//!   1.0.2, refuses a CA that carries any (critical or not), and MySQL 5.7 is a server dbee
//!   supports. What binds the CA to this bridge instead: its private key never leaves this
//!   process's memory and is dropped once the leaf is signed, so no other certificate can ever
//!   chain to it; only its certificate is written, to the run's private folder
//!   ([`RunDir::write_bridge_ca`]), for the tool's `--ssl-ca`. MariaDB 13's client on host
//!   `127.0.0.1` checks the chain but not the name, so this one-run CA is also what binds it.
//! - **Toward the server** it is a TLS client with dbee's own settings
//!   ([`dbee_driver::tls::client_config`]): the saved mode, the saved CA file or the OS verifier,
//!   and the configured host as the name checked, as dbee's own connection checks it.
//! - **Between the two** it relays bytes unchanged.
//!
//! The MySQL protocol starts TLS after a plain greeting and an SSLRequest, so for each connection
//! ([`Bridge::start`] accepts exactly one, on `127.0.0.1` only, through `dbee_ssh::serve`: the
//! dump tools open one connection, so a second could only be another local process's; on Linux a
//! connection the tool does not hold is closed and leaves the accept to the tool,
//! [`Bridge::admit_only`]):
//!
//! 1. the server's greeting is read (at most [`GREETING_MAX`] bytes, its length checked before
//!    anything is allocated) and must offer `CLIENT_SSL`, else the bridge closes with
//!    [`BridgeError::NoTls`], the driver's own words, before the tool has sent anything; a server's
//!    error packet in its place goes to the tool unchanged;
//! 2. the greeting goes to the tool unchanged;
//! 3. the tool's first packet must be an SSLRequest: exactly 4 + [`SSL_REQUEST_LEN`] bytes with
//!    `CLIENT_SSL`, read as exactly that many bytes and no more, since clients pipeline their
//!    ClientHello behind it. Anything else closes the connection ([`BridgeError::NotSslRequest`]):
//!    the tool never continues in plain text through a bridge that was planned to encrypt;
//! 4. the SSLRequest goes to the server, TLS to the server is set up and verified, and only then
//!    is the tool's TLS accepted: a server refused by dbee's check never receives a byte of the
//!    tool's beyond its SSLRequest;
//! 5. the two TLS streams are relayed.
//!
//! The whole of 1–4 must finish within [`HANDSHAKE_LIMIT`]. Without TLS (`disable`, or `prefer`
//! when the browse connection got none: `tls_plan`) the bridge relays plain bytes from the start.
//!
//! The greeting comes from a server and the first packet from any local process: both are read
//! as hostile input. Why a connection was closed is kept ([`Bridge::error`]) for the export's
//! error, since the tool sees only a lost connection.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use dbee_driver::DbError;
use dbee_ssh::{SshError, Tunnel};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ServerConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::BridgeTls;
use crate::secrets::RunDir;

/// The most bytes of a server's greeting payload the bridge reads; real greetings are under 200.
pub const GREETING_MAX: usize = 64 * 1024;
/// An SSLRequest's payload: capabilities (4), max packet (4), character set (1), filler (23).
pub const SSL_REQUEST_LEN: usize = 32;
/// The capability flag of a server that offers TLS, and of a client that asks for it.
const CLIENT_SSL: u32 = 0x0800;
/// The capability flag of a client that speaks protocol 4.1, as every tool dbee runs does.
const CLIENT_PROTOCOL_41: u32 = 0x0200;
/// The first byte of a server's error packet.
const ERR_PACKET: u8 = 0xFF;
/// The handshake protocol the greeting must speak.
const PROTOCOL_10: u8 = 10;
/// The longest a server's error message is kept.
const MESSAGE_MAX: usize = 512;
/// From accepting the tool's connection to both TLS sessions set up.
pub const HANDSHAKE_LIMIT: Duration = Duration::from_secs(30);
/// How long the one-run CA and its certificate are valid: minutes, for one tool's start.
pub const CA_VALIDITY: Duration = Duration::from_secs(10 * 60);
/// How far before its making a certificate is valid from (a clock that steps back a little).
const BACKDATE: Duration = Duration::from_secs(60);

/// Where the bridge's upstream goes: the configured host and port, which is also the name dbee's
/// verifier checks the server's certificate against.
pub enum Upstream {
    /// A TCP connection to `host:port`, each address the name gives in turn.
    Direct { host: String, port: u16 },
    /// A channel of the connection's SSH tunnel to `host:port`, as the SSH server resolves it.
    Ssh { tunnel: Arc<Tunnel>, host: String, port: u16 },
}

impl Upstream {
    /// The configured host: where the bridge connects, and the name it checks.
    pub fn host(&self) -> &str {
        match self {
            Upstream::Direct { host, .. } | Upstream::Ssh { host, .. } => host,
        }
    }

    fn port(&self) -> u16 {
        match self {
            Upstream::Direct { port, .. } | Upstream::Ssh { port, .. } => *port,
        }
    }
}

/// Why the bridge could not start, or closed the tool's connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeError {
    /// The bridge could not be set up: its certificates, its CA file, dbee's TLS settings (a CA
    /// file that cannot be read), or its listener.
    Setup(String),
    /// The SSH server did not carry the connection to the server.
    Ssh(SshError),
    /// The server could not be reached directly.
    Connect(String),
    /// The server's first packet is not a greeting the bridge can read.
    Greeting(String),
    /// The server answered with an error packet instead of a greeting (passed on to the tool).
    ServerRefused(String),
    /// The server offers no TLS, and the connection's mode needs it.
    NoTls,
    /// The tool closed its connection before it sent its first packet.
    ToolClosed,
    /// The tool's first packet was not an SSLRequest, where the bridge was planned to encrypt.
    NotSslRequest,
    /// TLS to the server failed: dbee's check refused its certificate, or the handshake failed.
    UpstreamTls(String),
    /// TLS with the tool failed (the tool refused the bridge's certificate, or broke off).
    ToolTls(String),
    /// The server or the tool did not finish connecting within [`HANDSHAKE_LIMIT`].
    Timeout,
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::Setup(why) => write!(f, "dbee's TLS bridge could not be set up: {why}"),
            BridgeError::Ssh(e) => write!(f, "the SSH server did not carry the connection: {e}"),
            BridgeError::Connect(why) => write!(f, "the server could not be reached: {why}"),
            BridgeError::Greeting(why) => write!(f, "the server's greeting could not be read: {why}"),
            BridgeError::ServerRefused(why) => write!(f, "the server refused the connection: {why}"),
            BridgeError::NoTls => f.write_str("the server does not offer TLS"),
            BridgeError::ToolClosed => f.write_str("the export tool closed its connection before it asked for TLS"),
            BridgeError::NotSslRequest => f.write_str(
                "the export tool did not ask for TLS, which this connection's SSL mode needs, so dbee closed its connection before it sent anything to the server",
            ),
            BridgeError::UpstreamTls(why) => write!(f, "TLS to the server failed: {why}"),
            BridgeError::ToolTls(why) => write!(f, "the export tool's TLS with dbee's bridge failed: {why}"),
            BridgeError::Timeout => write!(f, "the server or the export tool did not finish connecting within {} s", HANDSHAKE_LIMIT.as_secs()),
        }
    }
}

impl std::error::Error for BridgeError {}

impl BridgeError {
    /// As dbee's own connection would report it: TLS failures as [`DbError::Tls`] (the server
    /// without TLS in the driver's very words), the SSH server's refusal as [`DbError::Ssh`], an
    /// unreachable server as [`DbError::Connect`].
    pub fn to_db_error(&self) -> DbError {
        match self {
            BridgeError::Ssh(e) => DbError::Ssh(e.clone()),
            BridgeError::NoTls | BridgeError::UpstreamTls(_) => DbError::Tls(self.to_string()),
            BridgeError::Connect(_) | BridgeError::Greeting(_) | BridgeError::Timeout => DbError::Connect(self.to_string()),
            _ => DbError::Other(self.to_string()),
        }
    }
}

/// The bridge's TLS, when the plan has it.
struct Tls {
    /// dbee's own client settings for the saved mode and CA.
    client: Arc<ClientConfig>,
    /// The configured host, as the server's certificate must name it (under `verify-full`).
    name: ServerName<'static>,
    /// The one-run certificate toward the tool.
    server: Arc<ServerConfig>,
}

struct Shared {
    upstream: Upstream,
    tls: Option<Tls>,
    error: Arc<Mutex<Option<BridgeError>>>,
}

/// A running bridge: a listener on `127.0.0.1:<port>` that takes exactly one connection. Dropping
/// it closes the listener and the connection it carries.
pub struct Bridge {
    /// Where the tool connects: `127.0.0.1` and the port the OS chose.
    pub addr: SocketAddr,
    task: JoinHandle<()>,
    error: Arc<Mutex<Option<BridgeError>>>,
    gate: Arc<dbee_ssh::Gate>,
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bridge").field("addr", &self.addr).field("finished", &self.task.is_finished()).finish()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Cancelling the task drops the listener and the connection's handler with its streams.
        self.task.abort();
    }
}

impl Bridge {
    /// Starts a bridge to `upstream` as `plan` says (`tls_plan`'s [`BridgeTls`]). With TLS, it
    /// makes the one-run CA and writes its certificate to `run`'s [`RunDir::bridge_ca`], which
    /// the tool's `--ssl-ca` names; everything that can fail before the tool starts fails here
    /// (an unreadable CA file, a host name TLS cannot check). Called on a Tokio runtime; the
    /// upstream is opened only when the tool connects.
    pub async fn start(upstream: Upstream, plan: &BridgeTls, run: &RunDir) -> Result<Bridge, BridgeError> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| BridgeError::Setup("it needs a tokio runtime".into()))?;
        let tls = match &plan.upstream {
            None => None,
            Some((mode, ca)) => {
                let client = dbee_driver::tls::client_config(*mode, ca.as_deref(), &[])
                    .map_err(|e| BridgeError::Setup(e.to_string()))?
                    .ok_or_else(|| BridgeError::Setup("SSL mode disable has no TLS to bridge".into()))?;
                let host = upstream.host();
                let name =
                    ServerName::try_from(host.to_owned()).map_err(|_| BridgeError::Setup(format!("{host} is not a host name TLS can check")))?;
                let ca = OneRunCa::new(SystemTime::now())?;
                run.write_bridge_ca(&ca.ca_pem).map_err(|e| BridgeError::Setup(format!("its CA file could not be written: {e}")))?;
                Some(Tls { client, name, server: ca.server_config()? })
            }
        };
        let listening = |e: std::io::Error| BridgeError::Setup(format!("could not listen on 127.0.0.1: {e}"));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(listening)?;
        let addr = listener.local_addr().map_err(listening)?;
        log::info!(
            "dump: TLS bridge on {addr} to {}:{} ({}), for one connection",
            upstream.host(),
            upstream.port(),
            if tls.is_some() { "TLS on both sides" } else { "plain" }
        );
        let error = Arc::new(Mutex::new(None));
        let shared = Arc::new(Shared { upstream, tls, error: Arc::clone(&error) });
        let gate = Arc::new(dbee_ssh::Gate::default());
        let task = runtime.spawn(dbee_ssh::serve(listener, 1, Arc::clone(&gate), move |tool| bridge_one(Arc::clone(&shared), tool)));
        Ok(Bridge { addr, task, error, gate })
    }

    /// Serves only a connection held by process `pid`, the tool started for this bridge
    /// (`dbee_ssh::Gate`: checked on Linux). Until it is called a connection waits a few seconds
    /// for it, then is closed without a byte read or sent.
    pub fn admit_only(&self, pid: u32) {
        self.gate.admit_only(pid);
    }

    /// Serves any local process: for a program dbee did not start itself
    /// (`dbee_ssh::Gate::admit_any_process`).
    pub fn admit_any_process(&self) {
        self.gate.admit_any_process();
    }

    /// The port the tool's `--port` names.
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Why the bridge closed the tool's connection, if it did (the tool sees only a lost
    /// connection; this is what to tell the user); `None` while nothing went wrong.
    pub fn error(&self) -> Option<BridgeError> {
        self.error.lock().ok().and_then(|e| e.clone())
    }

    /// The bridge has ended: its one connection is done, or it was cancelled.
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

/// A stream to the server: TCP, or a channel of the SSH tunnel.
trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Handles the bridge's one connection; keeps why it was closed, the first reason only.
async fn bridge_one(shared: Arc<Shared>, mut tool: TcpStream) {
    if tool.set_nodelay(true).is_err() {
        log::debug!("dump: could not turn Nagle's algorithm off on the bridge's connection");
    }
    let done = match &shared.tls {
        None => plain(&shared.upstream, tool).await,
        Some(tls) => match tokio::time::timeout(HANDSHAKE_LIMIT, handshake(&shared.upstream, tls, &mut tool)).await {
            Err(_) => Err(BridgeError::Timeout),
            Ok(Err(e)) => Err(e),
            Ok(Ok(server)) => tls_relay(tls, tool, server).await,
        },
    };
    if let Err(e) = done {
        log::warn!("dump: the TLS bridge closed the export tool's connection: {e}");
        if let Ok(mut slot) = shared.error.lock() {
            slot.get_or_insert(e);
        }
    }
}

/// Without TLS: the server's bytes and the tool's, unchanged, from the start.
async fn plain(upstream: &Upstream, mut tool: TcpStream) -> Result<(), BridgeError> {
    let mut server = match tokio::time::timeout(HANDSHAKE_LIMIT, connect(upstream)).await {
        Err(_) => return Err(BridgeError::Timeout),
        Ok(server) => server?,
    };
    if let Err(e) = tokio::io::copy_bidirectional(&mut tool, &mut server).await {
        log::debug!("dump: the bridge's plain connection ended: {e}");
    }
    Ok(())
}

/// Steps 1–4 of the module's doc, up to the server's TLS; the tool's TLS is accepted after.
async fn handshake(upstream: &Upstream, tls: &Tls, tool: &mut TcpStream) -> Result<tokio_rustls::client::TlsStream<Box<dyn Io>>, BridgeError> {
    let mut server = connect(upstream).await?;
    let greeting = read_packet(&mut server, GREETING_MAX).await.map_err(BridgeError::Greeting)?;
    match read_greeting(greeting.get(4..).unwrap_or_default()) {
        Err(why) => return Err(BridgeError::Greeting(why)),
        Ok(Greeting::Refused(message)) => {
            // The server's own words, for the tool to show; nothing of the tool's was read.
            let _ = tool.write_all(&greeting).await;
            return Err(BridgeError::ServerRefused(message));
        }
        Ok(Greeting::Handshake { tls: false }) => return Err(BridgeError::NoTls),
        Ok(Greeting::Handshake { tls: true }) => {}
    }
    tool.write_all(&greeting).await.map_err(|_| BridgeError::ToolClosed)?;
    let request = read_ssl_request(tool).await?;
    server.write_all(&request).await.map_err(|e| BridgeError::Connect(format!("the server closed the connection: {e}")))?;
    tokio_rustls::TlsConnector::from(Arc::clone(&tls.client))
        .connect(tls.name.clone(), server)
        .await
        .map_err(|e| BridgeError::UpstreamTls(tls_text(&e)))
}

/// Step 4's end and step 5: the tool's TLS, then both streams relayed.
async fn tls_relay(tls: &Tls, tool: TcpStream, mut server: tokio_rustls::client::TlsStream<Box<dyn Io>>) -> Result<(), BridgeError> {
    let accepting = tokio_rustls::TlsAcceptor::from(Arc::clone(&tls.server)).accept(tool);
    let mut tool = match tokio::time::timeout(HANDSHAKE_LIMIT, accepting).await {
        Err(_) => return Err(BridgeError::Timeout),
        Ok(Err(e)) => return Err(BridgeError::ToolTls(tls_text(&e))),
        Ok(Ok(tool)) => tool,
    };
    // After TLS the tool speaks first (its login). A tool that checks the certificate only after
    // the handshake (MariaDB's GnuTLS client) and refuses it closes here, or sends an alert.
    let mut first = [0u8; 4096];
    let n = match tokio::time::timeout(HANDSHAKE_LIMIT, tool.read(&mut first)).await {
        Err(_) => return Err(BridgeError::Timeout),
        Ok(Ok(0)) => return Err(BridgeError::ToolTls(
            "the export tool closed its connection right after TLS, before it logged in, as a tool that does not trust the bridge's certificate does"
                .into(),
        )),
        Ok(Err(e)) => return Err(BridgeError::ToolTls(e.to_string())),
        Ok(Ok(n)) => n,
    };
    server.write_all(first.get(..n).unwrap_or_default()).await.map_err(|e| BridgeError::Connect(format!("the server closed the connection: {e}")))?;
    if let Err(e) = tokio::io::copy_bidirectional(&mut tool, &mut server).await {
        log::debug!("dump: the bridge's TLS connection ended: {e}");
    }
    Ok(())
}

/// The tool's first packet, which must be an SSLRequest: its 4-byte header is read first, and its
/// payload only when the header gives exactly [`SSL_REQUEST_LEN`] bytes; nothing past it.
async fn read_ssl_request(tool: &mut TcpStream) -> Result<[u8; 4 + SSL_REQUEST_LEN], BridgeError> {
    let mut packet = [0u8; 4 + SSL_REQUEST_LEN];
    let (header, payload) = packet.split_at_mut(4);
    tool.read_exact(header).await.map_err(|_| BridgeError::ToolClosed)?;
    if payload_len(header) != SSL_REQUEST_LEN {
        return Err(BridgeError::NotSslRequest);
    }
    tool.read_exact(payload).await.map_err(|_| BridgeError::NotSslRequest)?;
    if !is_ssl_request(&packet) {
        return Err(BridgeError::NotSslRequest);
    }
    Ok(packet)
}

/// `packet` (header and payload) is an SSLRequest: a payload of exactly [`SSL_REQUEST_LEN`]
/// bytes whose capabilities hold `CLIENT_SSL`.
pub fn is_ssl_request(packet: &[u8]) -> bool {
    let Some(header) = packet.get(..4) else { return false };
    let Some(&[a, b, c, d]) = packet.get(4..8) else { return false };
    let caps = u32::from_le_bytes([a, b, c, d]);
    // The packet after the greeting (sequence 1), protocol 4.1, and a filler of zeros: its last
    // 4 bytes are MariaDB's extended capabilities.
    let filler_zero = packet.get(13..32).is_some_and(|f| f.iter().all(|b| *b == 0));
    packet.len() == 4 + SSL_REQUEST_LEN
        && payload_len(header) == SSL_REQUEST_LEN
        && header.get(3) == Some(&1)
        && caps & CLIENT_SSL != 0
        && caps & CLIENT_PROTOCOL_41 != 0
        && filler_zero
}

/// A MySQL packet header's payload length (3 bytes, little-endian); 0 for a short header.
fn payload_len(header: &[u8]) -> usize {
    match header {
        [a, b, c, ..] => usize::from(*a) | usize::from(*b) << 8 | usize::from(*c) << 16,
        _ => 0,
    }
}

/// One MySQL packet, header included; its payload length is checked against `max` before
/// anything is allocated for it.
async fn read_packet(stream: &mut (impl AsyncRead + Unpin), max: usize) -> Result<Vec<u8>, String> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await.map_err(|e| format!("the server closed the connection before its greeting ({e})"))?;
    let len = payload_len(&header);
    if len > max {
        return Err(format!("a greeting of {len} bytes, more than the {max} bytes allowed"));
    }
    let mut packet = Vec::with_capacity(4 + len);
    packet.extend_from_slice(&header);
    packet.resize(4 + len, 0);
    stream.read_exact(packet.get_mut(4..).unwrap_or_default()).await.map_err(|e| format!("the greeting broke off ({e})"))?;
    Ok(packet)
}

/// What a server's first packet says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Greeting {
    /// A protocol-10 handshake; `tls`: it offers `CLIENT_SSL`.
    Handshake { tls: bool },
    /// An error packet: the server's message.
    Refused(String),
}

/// Reads a greeting's `payload`, hostile: every offset checked, nothing allocated from it but the
/// error message (at most [`MESSAGE_MAX`] characters).
pub fn read_greeting(payload: &[u8]) -> Result<Greeting, String> {
    match payload.first() {
        None => Err("an empty packet".into()),
        Some(&ERR_PACKET) => {
            // Code (2 bytes), then `#` and a 5-character SQL state when present, then the text.
            let rest = payload.get(3..).unwrap_or_default();
            let text = match rest.first() {
                Some(b'#') => rest.get(6..).unwrap_or_default(),
                _ => rest,
            };
            Ok(Greeting::Refused(String::from_utf8_lossy(text).chars().take(MESSAGE_MAX).collect()))
        }
        Some(&PROTOCOL_10) => {
            let version_end = payload.iter().skip(1).position(|&b| b == 0).ok_or("no end to its version")?;
            // Protocol (1), version and its NUL, connection id (4), scramble (8), filler (1).
            let at = 1 + version_end + 1 + 4 + 8 + 1;
            let Some(&[low, high]) = payload.get(at..at + 2) else { return Err("too short for its capabilities".into()) };
            let caps = u32::from(u16::from_le_bytes([low, high]));
            Ok(Greeting::Handshake { tls: caps & CLIENT_SSL != 0 })
        }
        Some(other) => Err(format!("protocol version {other}, not 10")),
    }
}

/// Why a server refused every TLS cipher rustls offers, in dbee's MySQL driver's words: MySQL
/// 5.7's official image offers only Diffie-Hellman ciphers rustls does not implement, so dbee's
/// own connection cannot use TLS with it either.
const NO_SHARED_CIPHER: &str = "the server offers only TLS ciphers dbee does not support; connect through an SSH tunnel instead";

/// A TLS error's own text (rustls's, when it is one).
fn tls_text(e: &std::io::Error) -> String {
    use rustls::AlertDescription::{HandshakeFailure, InsufficientSecurity};
    match e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::AlertReceived(HandshakeFailure | InsufficientSecurity)) => NO_SHARED_CIPHER.into(),
        Some(inner) => inner.to_string(),
        None => e.to_string(),
    }
}

/// A new connection to the server.
async fn connect(upstream: &Upstream) -> Result<Box<dyn Io>, BridgeError> {
    match upstream {
        Upstream::Ssh { tunnel, host, port } => Ok(Box::new(tunnel.connect(host, *port).await.map_err(BridgeError::Ssh)?)),
        Upstream::Direct { host, port } => {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), *port)).await.map_err(|e| BridgeError::Connect(format!("{host}: {e}")))?.collect();
            let (tcp, _) =
                dbee_driver::api::connect_first(&addrs, dbee_driver::api::CONNECT_TIMEOUT).await.map_err(|e| BridgeError::Connect(e.to_string()))?;
            Ok(Box::new(tcp))
        }
    }
}

/// The bridge's one-run CA and the certificate it signed for `127.0.0.1`. The CA's key is gone
/// once this is made: nothing can be signed by it again.
pub struct OneRunCa {
    /// The CA's certificate (PEM), the only part that is written anywhere.
    pub ca_pem: String,
    leaf: CertificateDer<'static>,
    leaf_key: PrivatePkcs8KeyDer<'static>,
}

impl OneRunCa {
    /// A new CA and leaf, valid from a minute before `now` for [`CA_VALIDITY`].
    pub fn new(now: SystemTime) -> Result<OneRunCa, BridgeError> {
        let fail = |e: rcgen::Error| BridgeError::Setup(format!("its one-run certificate could not be made: {e}"));
        let clock = || BridgeError::Setup("the system clock is out of range".into());
        let from = now.checked_sub(BACKDATE).ok_or_else(clock)?;
        let until = now.checked_add(CA_VALIDITY).ok_or_else(clock)?;
        let params = |name: &str| {
            let mut p = CertificateParams::default();
            p.not_before = from.into();
            p.not_after = until.into();
            p.distinguished_name = DistinguishedName::new();
            p.distinguished_name.push(DnType::CommonName, name);
            p
        };

        let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(fail)?;
        let mut ca = params("dbee one-run export bridge CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_cert = ca.self_signed(&ca_key).map_err(fail)?;

        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(fail)?;
        let mut leaf = params("127.0.0.1");
        leaf.subject_alt_names = vec![SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST))];
        leaf.is_ca = IsCa::ExplicitNoCa;
        leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf.use_authority_key_identifier_extension = true;
        // The issuer takes the CA's key and is dropped with it at the end of this function.
        let issuer = Issuer::new(ca, ca_key);
        let leaf_cert = leaf.signed_by(&leaf_key, &issuer).map_err(fail)?;
        Ok(OneRunCa { ca_pem: ca_cert.pem(), leaf: leaf_cert.der().clone(), leaf_key: PrivatePkcs8KeyDer::from(leaf_key.serialize_der()) })
    }

    /// The TLS server settings toward the tool: the leaf, TLS 1.2 and 1.3 (`mysqldump` 5.7 speaks
    /// only 1.2), ring's cipher suites, no client certificate.
    fn server_config(&self) -> Result<Arc<ServerConfig>, BridgeError> {
        let fail = |e: rustls::Error| BridgeError::Setup(format!("its TLS settings: {e}"));
        let config = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(fail)?
            .with_no_client_auth()
            .with_single_cert(vec![self.leaf.clone()], PrivateKeyDer::Pkcs8(self.leaf_key.clone_key()))
            .map_err(fail)?;
        Ok(Arc::new(config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A protocol-10 greeting payload with `caps` as its lower capabilities.
    fn greeting(caps: u16) -> Vec<u8> {
        let mut g = vec![PROTOCOL_10];
        g.extend_from_slice(b"8.0.99-test\0");
        g.extend_from_slice(&[1, 0, 0, 0]);
        g.extend_from_slice(b"abcdefgh");
        g.push(0);
        g.extend_from_slice(&caps.to_le_bytes());
        g.extend_from_slice(&[0x21, 2, 0, 0xff, 0xc1, 21]);
        g.extend_from_slice(&[0; 10]);
        g.extend_from_slice(b"ijklmnopqrst\0mysql_native_password\0");
        g
    }

    #[test]
    fn greetings_are_read_as_the_protocol_says() {
        assert_eq!(read_greeting(&greeting(0xffff)), Ok(Greeting::Handshake { tls: true }));
        assert_eq!(read_greeting(&greeting(0xf7ff)), Ok(Greeting::Handshake { tls: false }));
        let mut err = vec![ERR_PACKET, 0x69, 0x04];
        err.extend_from_slice(b"#HY000Host '10.0.0.1' is blocked");
        assert_eq!(read_greeting(&err), Ok(Greeting::Refused("Host '10.0.0.1' is blocked".into())));
        assert_eq!(read_greeting(&[ERR_PACKET, 0x10, 0x04, b'T', b'o', b'o']), Ok(Greeting::Refused("Too".into())));
        assert!(read_greeting(&[]).is_err());
        assert!(read_greeting(&[9, b'5', 0]).is_err(), "protocol 9");
        assert!(read_greeting(&greeting(0xffff)[..20]).is_err(), "cut before the capabilities");
        assert!(read_greeting(&[PROTOCOL_10, b'8', b'.', b'0']).is_err(), "no end to the version");
    }

    #[test]
    fn an_ssl_request_is_32_bytes_with_client_ssl() {
        let mut p = vec![32, 0, 0, 1];
        p.extend_from_slice(&(0x0800u32 | 0x0200 | 0x8000).to_le_bytes());
        p.extend_from_slice(&[0; 28]);
        assert!(is_ssl_request(&p));
        let mut no_ssl = p.clone();
        no_ssl[5] = 0x02;
        assert!(!is_ssl_request(&no_ssl), "CLIENT_SSL cleared");
        let mut long = p.clone();
        long[0] = 33;
        long.push(0);
        assert!(!is_ssl_request(&long), "a 33-byte payload");
        assert!(!is_ssl_request(&p[..20]));
        assert!(!is_ssl_request(&[]));
    }

    /// More than the length and `CLIENT_SSL`: sequence 1, protocol 4.1, the filler zero but for
    /// MariaDB's extended capabilities in its last 4 bytes.
    #[test]
    fn an_ssl_request_has_its_sequence_protocol_41_and_zero_filler() {
        let mut p = vec![32, 0, 0, 1];
        p.extend_from_slice(&(0x0800u32 | 0x0200).to_le_bytes());
        p.extend_from_slice(&[0; 28]);
        let mut mariadb = p.clone();
        mariadb[35] = 0x0f;
        assert!(is_ssl_request(&mariadb), "MariaDB's extended capabilities");
        let mut seq0 = p.clone();
        seq0[3] = 0;
        assert!(!is_ssl_request(&seq0), "sequence 0");
        let mut old = p.clone();
        old[5] = 0x08;
        assert!(!is_ssl_request(&old), "no CLIENT_PROTOCOL_41");
        let mut filler = p.clone();
        filler[20] = b'x';
        assert!(!is_ssl_request(&filler), "bytes in the filler");
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

        /// Any bytes a server sends as its greeting: read without a panic, and a refused greeting's
        /// message stays within its cap. A greeting said to be longer than [`GREETING_MAX`] is
        /// refused from its header alone, before a byte of it is read or allocated.
        #[test]
        fn hostile_greeting_never_panics(payload in proptest::collection::vec(any::<u8>(), 0..300), len in any::<[u8; 3]>()) {
            if let Ok(Greeting::Refused(m)) = read_greeting(&payload) {
                prop_assert!(m.chars().count() <= MESSAGE_MAX);
            }
            let _ = is_ssl_request(&payload);
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let mut wire = vec![len[0], len[1], len[2], 0];
            wire.extend_from_slice(&payload);
            let said = payload_len(&wire);
            let got = rt.block_on(read_packet(&mut wire.as_slice(), GREETING_MAX));
            match got {
                Ok(packet) => prop_assert!(said <= GREETING_MAX && packet.len() == 4 + said && said <= payload.len()),
                Err(why) => prop_assert!(said > GREETING_MAX || said > payload.len(), "{why}"),
            }
        }
    }

    #[test]
    fn a_greeting_over_the_cap_is_refused_from_its_header() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        // 16 MiB announced, nothing behind it: refused at once, without waiting for the bytes.
        let wire = [0xff, 0xff, 0xff, 0];
        let e = rt.block_on(read_packet(&mut wire.as_slice(), GREETING_MAX)).unwrap_err();
        assert!(e.contains("16777215 bytes") && e.contains("65536"), "{e}");
    }
}
