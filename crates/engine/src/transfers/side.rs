//! A connection of its own for a transfer or a query run, opened as the browse
//! connection was: the same driver, settings, password, SSH tunnel and isolated run's folders.
//!
//! It never logs in with less TLS than the browse connection has: under `prefer`, when the
//! browse connection got TLS, it connects with `require`, so a link on which someone answers
//! "no TLS" fails before the login and no password crosses it. As a second line, a connection
//! that still comes back with less TLS than the browse connection (a stronger mode the driver did
//! not keep) is closed before any statement runs on it ([`SideError::TlsLost`]). A stop while it
//! connects drops the connect.
//!
//! [`SideConnect::of`] takes what the open needs from the session, on the session's thread;
//! [`SideConnect::open`] connects, in the job. [`open_side_connection`] does both for a transfer.

use std::path::PathBuf;
use std::sync::Arc;

use dbee_config::{ConnectionConfig, SslMode};
use dbee_driver::{Connection, DbError, Driver, Purpose, Target, TlsState};
use dbee_ssh::Tunnel;

use crate::cmd::connection::driver_for;
use crate::cmd::{NOT_CONNECTED, disabled};
use crate::jobs::Stop;
use crate::{ConnectionId, EngineError, Session, Which};

/// Why a transfer fails whose own connection has less TLS than the browse connection.
pub const SIDE_TLS_LOST: &str = "The transfer's connection could not set up TLS, though the connection did. dbee ran nothing on it. \
                                 Reconnect; if this happens again, something on the network may be stopping TLS.";

/// What opening a side connection of an open connection needs.
pub(crate) struct SideConnect {
    driver: Arc<dyn Driver>,
    config: Box<ConnectionConfig>,
    password: Option<String>,
    tunnel: Option<Arc<Tunnel>>,
    allowed_dirs: Option<Vec<PathBuf>>,
    /// What protects the browse connection's link: the side connection may have no less.
    browse_tls: Option<TlsState>,
}

/// Why a side connection was not opened.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SideError {
    /// The job was stopped before the connection was open.
    Stopped,
    /// It got less TLS than the browse connection; it was closed unused.
    TlsLost,
    /// The connect failed.
    Failed(DbError),
}

impl SideError {
    /// As a transfer reports it.
    pub(crate) fn into_db_error(self) -> DbError {
        match self {
            SideError::Stopped => DbError::Cancelled,
            SideError::TlsLost => DbError::Other(SIDE_TLS_LOST.into()),
            SideError::Failed(e) => e,
        }
    }
}

/// `Busy` while an OPEN of another database is replacing connection `id`. That OPEN stops the
/// transfers it was told about once the other database is open: one started meanwhile would be
/// neither asked about nor stopped, so no transfer of `id` starts until the OPEN has ended, whether
/// it opens a side connection or not. Opening any other connection changes nothing here.
pub(crate) fn not_being_replaced(s: &Session, id: ConnectionId) -> Result<(), EngineError> {
    if s.state.reopening.is_some_and(|(job, c)| c == id && s.jobs.is_running(job)) {
        return Err(EngineError::Busy("another database is being opened in place of this one; start this once it is open".into()));
    }
    Ok(())
}

impl SideConnect {
    /// What a side connection of open connection `id` needs, as the session holds it now.
    pub(crate) fn of(s: &Session, id: ConnectionId) -> Result<SideConnect, EngineError> {
        let c = s.state.connection(Which::Id(id)).ok_or_else(|| disabled(NOT_CONNECTED))?;
        not_being_replaced(s, id)?;
        Ok(SideConnect {
            driver: driver_for(&s.drivers, c.config.kind)?,
            config: Box::new(c.config.clone()),
            password: c.credentials.password.clone(),
            tunnel: c.tunnel.clone(),
            allowed_dirs: s.allowed_dirs.clone(),
            browse_tls: c.info.tls,
        })
    }

    /// A side connection to `config` without a tunnel or TLS floor, for tests that have no session.
    #[cfg(test)]
    pub(crate) fn new(driver: Arc<dyn Driver>, config: ConnectionConfig, password: Option<String>) -> SideConnect {
        SideConnect { driver, config: Box::new(config), password, tunnel: None, allowed_dirs: None, browse_tls: None }
    }

    /// The same connection's settings on another database of its server.
    pub(crate) fn with_database(mut self, database: &str) -> SideConnect {
        self.config.database = database.to_owned();
        self
    }

    /// Connects for `purpose`, unless `stop` is set first.
    pub(crate) async fn open(mut self, purpose: Purpose, stop: &Stop) -> Result<Arc<dyn Connection>, SideError> {
        if stop.is_set() {
            return Err(SideError::Stopped);
        }
        // Raised from `prefer`: a TLS refusal is then the link taking away the TLS the browse
        // connection got, said in dbee's words; under the user's own `require` or `verify-*` the
        // driver's refusal stays as it is.
        let raised = self.config.ssl_mode == SslMode::Prefer && self.browse_tls.is_some_and(|t| t > TlsState::Off);
        if raised {
            self.config.ssl_mode = SslMode::Require;
        }
        let target = Target {
            config: &self.config,
            password: self.password.as_deref(),
            tunnel: self.tunnel,
            purpose,
            create_file: false,
            allowed_dirs: self.allowed_dirs.as_deref(),
        };
        // A connect that is stopped is dropped: nothing ran on it yet.
        tokio::select! {
            connected = self.driver.connect(target) => match connected {
                // The connection closes as it is dropped, unused.
                Ok(conn) if conn.info().tls < self.browse_tls => {
                    log::info!("the {} connection has less TLS than the browse connection; it was closed before any statement ran", name(purpose));
                    Err(SideError::TlsLost)
                }
                Ok(conn) => Ok(conn),
                Err(DbError::Tls(e)) if raised => {
                    log::info!("the {} connection could not set up TLS, though the browse connection did: {e}", name(purpose));
                    Err(SideError::TlsLost)
                }
                Err(e) => Err(SideError::Failed(e)),
            },
            () = stop.stopped() => Err(SideError::Stopped),
        }
    }
}

/// How the log names a connection of `purpose`.
fn name(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Browse => "control",
        Purpose::Query => "query",
        Purpose::Transfer => "transfer",
    }
}

/// Opens a connection of its own for `purpose` beside open connection `id`, for a transfer's
/// job: checked now (a closed browse connection or tunnel marks the connection lost and answers
/// `connectionLost`), connected when the returned future runs.
pub(crate) fn open_side_connection(
    s: &mut Session,
    id: ConnectionId,
    purpose: Purpose,
    stop: Arc<Stop>,
) -> Result<impl Future<Output = Result<Arc<dyn Connection>, SideError>> + Send + 'static, EngineError> {
    s.browse(Which::Id(id))?;
    let side = SideConnect::of(s, id)?;
    Ok(async move { side.open(purpose, &stop).await })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dbee_config::{SshAuth, SshConfig};
    use dbee_ssh::{AgentSource, SshEnv};
    use serde_json::json;

    use super::*;
    use crate::{Apply, Json, SessionOptions};

    const T: Duration = Duration::from_secs(60);

    /// Opens a side connection of the active connection in a job, with `stop`, and runs
    /// `select 7` on it: `Ok(7)`, or why it was not opened.
    fn side_select(s: &mut Session, purpose: Purpose, stop: Arc<Stop>) -> Result<Json, SideError> {
        let id = s.state.connection(Which::Active).unwrap().id;
        let open = open_side_connection(s, id, purpose, stop).unwrap();
        let job = s.spawn_job("test.side", async move {
            let r = match open.await {
                Ok(conn) => Ok(json!(conn.scalar_u64("select 7").await.unwrap())),
                Err(e) => Err(e),
            };
            let apply: Apply = Box::new(move |_: &mut Session| Ok(json!(format!("{r:?}"))));
            apply
        });
        let got = s.wait(job, T).unwrap();
        match got.as_str().unwrap() {
            "Ok(Number(7))" => Ok(json!(7)),
            "Err(Stopped)" => Err(SideError::Stopped),
            "Err(TlsLost)" => Err(SideError::TlsLost),
            other => Err(SideError::Failed(DbError::Other(other.into()))),
        }
    }

    /// A stand-in server on a port of its own that plays the start of a login on a link where TLS
    /// was taken away: it answers `N` to a Postgres SSLRequest and asks for the password in
    /// MD5, or greets as a MySQL server that offers no TLS. It records whether the client sent
    /// a password message (Postgres `p`) or a login packet (MySQL).
    fn no_tls_server(mysql: bool) -> (u16, Arc<std::sync::atomic::AtomicBool>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&sent);
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let Ok(mut c) = stream else { return };
                c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut header = [0u8; 4];
                if mysql {
                    // Protocol 10, version "8.0.0", the capabilities dbee asks for, without SSL.
                    let mut p = vec![10u8];
                    p.extend_from_slice(b"8.0.0\0");
                    p.extend_from_slice(&1u32.to_le_bytes());
                    p.extend_from_slice(b"abcdefgh\0");
                    p.extend_from_slice(&0xA20Fu16.to_le_bytes());
                    p.push(45);
                    p.extend_from_slice(&2u16.to_le_bytes());
                    p.extend_from_slice(&0x01BEu16.to_le_bytes());
                    p.push(21);
                    p.extend_from_slice(&[0; 10]);
                    p.extend_from_slice(b"ijklmnopqrst\0");
                    p.extend_from_slice(b"mysql_native_password\0");
                    let len = u32::try_from(p.len()).unwrap().to_le_bytes();
                    let _ = c.write_all(&[len[0], len[1], len[2], 0]).and_then(|()| c.write_all(&p));
                    if c.read_exact(&mut header).is_ok() {
                        seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    continue;
                }
                let mut ssl = [0u8; 8];
                if c.read_exact(&mut ssl).is_err() || ssl[4..] != [0x04, 0xd2, 0x16, 0x2f] {
                    continue;
                }
                let _ = c.write_all(b"N");
                // The startup message, then a request for the password (MD5).
                if c.read_exact(&mut header).is_err() {
                    continue;
                }
                let mut rest = vec![0u8; (u32::from_be_bytes(header) as usize).saturating_sub(4).min(1 << 16)];
                if c.read_exact(&mut rest).is_err() {
                    continue;
                }
                let _ = c.write_all(&[b'R', 0, 0, 0, 12, 0, 0, 0, 5, 1, 2, 3, 4]);
                let mut kind = [0u8; 1];
                if c.read_exact(&mut kind).is_ok() && kind[0] == b'p' {
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });
        (port, sent)
    }

    /// Under `prefer`, with TLS on the browse connection, a side connection to a link that
    /// answers "no TLS" fails as TLS lost before it sends a password (Postgres) or a login (MySQL).
    #[test]
    fn side_connection_under_prefer_sends_no_password_without_tls() {
        let db = dbee_testkit::require_testdb!();
        for (server, user, mysql) in [("mysql80", "root", true), ("pg14", "postgres", false)] {
            let mut s = Session::new(SessionOptions { drivers: dbee_drivers::all(), ..SessionOptions::default() }).unwrap();
            let srv = db.server(server).unwrap();
            let config = ConnectionConfig {
                kind: if mysql { dbee_config::DbKind::MySql } else { dbee_config::DbKind::Postgres },
                host: "127.0.0.1".into(),
                port: srv.port,
                user: user.into(),
                database: if mysql { String::new() } else { "dbee".into() },
                ssl_mode: SslMode::Disable,
                ..ConnectionConfig::default()
            };
            s.run_blocking("connection.open", json!({ "config": config, "password": db.password }), T).unwrap();
            // The browse connection as one that got TLS under `prefer`, its address now the
            // stand-in's.
            let (port, sent) = no_tls_server(mysql);
            let c = s.state.connection_mut(Which::Active).unwrap();
            c.info.tls = Some(TlsState::Unchecked);
            c.config.ssl_mode = SslMode::Prefer;
            c.config.port = port;
            let got = side_select(&mut s, Purpose::Query, Arc::default());
            assert_eq!(got, Err(SideError::TlsLost), "{server}: the link took TLS away");
            assert!(!sent.load(std::sync::atomic::Ordering::SeqCst), "{server}: a login went over the link without TLS");
        }
    }

    /// Raised from `prefer` to `require`, a side connection that fails for another reason than
    /// TLS keeps the driver's words: a refused port, a wrong password.
    #[test]
    fn a_raised_side_connection_keeps_other_failures_as_they_are() {
        let db = dbee_testkit::require_testdb!();
        for (server, user, mysql) in [("mysql80", "root", true), ("pg14", "postgres", false)] {
            let srv = db.server(server).unwrap();
            let config = ConnectionConfig {
                kind: if mysql { dbee_config::DbKind::MySql } else { dbee_config::DbKind::Postgres },
                host: "127.0.0.1".into(),
                port: srv.port,
                user: user.into(),
                database: if mysql { String::new() } else { "dbee".into() },
                ssl_mode: SslMode::Prefer,
                ..ConnectionConfig::default()
            };
            let opened = || {
                let mut s = Session::new(SessionOptions { drivers: dbee_drivers::all(), ..SessionOptions::default() }).unwrap();
                s.run_blocking("connection.open", json!({ "config": config.clone(), "password": db.password }), T).unwrap();
                let c = s.state.connection_mut(Which::Active).unwrap();
                c.info.tls = Some(TlsState::Unchecked);
                s
            };
            // A port nothing listens on.
            let mut s = opened();
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            s.state.connection_mut(Which::Active).unwrap().config.port = free;
            let got = side_select(&mut s, Purpose::Query, Arc::default());
            assert!(matches!(got, Err(SideError::Failed(_))), "{server}: a refused port: {got:?}");
            // A wrong password.
            let mut s = opened();
            s.state.connection_mut(Which::Active).unwrap().credentials.password = Some("not the password".into());
            let got = side_select(&mut s, Purpose::Query, Arc::default());
            assert!(matches!(got, Err(SideError::Failed(_))), "{server}: a wrong password: {got:?}");
        }
    }

    /// `pgnew` is a name only the sshd's network knows: a side connection reaches it through the
    /// connection's own tunnel, and a closed tunnel is `connectionLost` before any connect.
    #[test]
    fn side_connection_goes_through_the_tunnel() {
        let db = dbee_testkit::require_testdb!();
        let home = dbee_testkit::temp_home(Some(&db.keys.plain), Some(&db.sshd.known_hosts_line));
        let ssh = SshEnv { ssh_dir: Some(home.ssh_dir()), agent: AgentSource::None };
        let mut s = Session::new(SessionOptions { ssh, drivers: dbee_drivers::all(), ..SessionOptions::default() }).unwrap();
        let pgnew = db.server("pgnew").unwrap();
        let config = ConnectionConfig {
            host: pgnew.name.clone(),
            port: pgnew.service_port,
            user: "postgres".into(),
            database: "dbee".into(),
            ssh: Some(SshConfig {
                host: "127.0.0.1".into(),
                port: db.sshd.port,
                user: db.sshd.user.clone(),
                auth: SshAuth::Key { path: None },
                ..SshConfig::default()
            }),
            ..ConnectionConfig::default()
        };
        s.run_blocking("connection.open", json!({ "config": config, "password": db.password }), T).unwrap();
        for purpose in [Purpose::Transfer, Purpose::Query, Purpose::Browse] {
            assert_eq!(side_select(&mut s, purpose, Arc::default()), Ok(json!(7)), "{purpose:?}");
        }
        let tunnel = s.state.connection(Which::Active).and_then(|c| c.tunnel.clone()).unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(tunnel.close());
        let id = s.state.connection(Which::Active).unwrap().id;
        let e = open_side_connection(&mut s, id, Purpose::Transfer, Arc::default()).err().unwrap();
        assert_eq!(e.code(), "connectionLost", "{e}");
        assert_eq!(s.inspect()["connection"]["lost"], true);
    }

    /// A side connection with less TLS than the browse connection is refused; as much is fine.
    /// The test lowers nothing on the network: it says the browse connection had more.
    #[test]
    fn side_connection_keeps_the_tls_floor() {
        let db = dbee_testkit::require_testdb!();
        let mut s = Session::new(SessionOptions { drivers: dbee_drivers::all(), ..SessionOptions::default() }).unwrap();
        let pg = db.server("pg14").unwrap();
        let config = ConnectionConfig {
            host: "127.0.0.1".into(),
            port: pg.port,
            user: "postgres".into(),
            database: "dbee".into(),
            ssl_mode: SslMode::Disable,
            ..ConnectionConfig::default()
        };
        s.run_blocking("connection.open", json!({ "config": config, "password": db.password }), T).unwrap();
        let tls = s.state.connection(Which::Active).unwrap().info.tls;
        assert_eq!(side_select(&mut s, Purpose::Transfer, Arc::default()), Ok(json!(7)), "as much TLS as the browse connection: {tls:?}");
        for more in [TlsState::Unchecked, TlsState::CertificateChecked, TlsState::Checked] {
            s.state.connection_mut(Which::Active).unwrap().info.tls = Some(more);
            for purpose in [Purpose::Transfer, Purpose::Query] {
                assert_eq!(side_select(&mut s, purpose, Arc::default()), Err(SideError::TlsLost), "{more:?} {purpose:?}");
            }
        }
        assert!(SideError::TlsLost.into_db_error().to_string().contains("The transfer's connection could not set up TLS"));
        // Stopped first: nothing is opened.
        let stop = Arc::new(Stop::default());
        stop.stop();
        assert_eq!(side_select(&mut s, Purpose::Transfer, stop), Err(SideError::Stopped));
    }
}
