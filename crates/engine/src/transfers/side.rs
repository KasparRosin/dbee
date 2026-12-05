//! A connection of its own for a transfer or a query run (arch §4.1), opened as the browse
//! connection was: the same driver, settings, password, SSH tunnel and isolated run's folders.
//!
//! It never has less TLS than the browse connection: the same settings that gave the browse
//! connection TLS giving this one less means someone on the network took TLS away, so it is
//! refused before anything is sent on it ([`SideError::TlsLost`]). A stop while it connects drops
//! the connect.
//!
//! [`SideConnect::of`] takes what the open needs from the session, on the session's thread;
//! [`SideConnect::open`] connects, in the job. [`open_side_connection`] does both for a transfer.

use std::path::PathBuf;
use std::sync::Arc;

use dbee_config::ConnectionConfig;
use dbee_driver::{Connection, DbError, Driver, Purpose, Target, TlsState};
use dbee_ssh::Tunnel;

use crate::cmd::connection::driver_for;
use crate::cmd::{NOT_CONNECTED, disabled};
use crate::jobs::Stop;
use crate::{ConnectionId, EngineError, Session, Which};

/// Why a transfer fails whose own connection has less TLS than the browse connection.
pub const SIDE_TLS_LOST: &str = "The transfer's connection could not set up TLS, though the connection did. dbee sent nothing on it. \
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
    #[cfg_attr(not(test), expect(dead_code, reason = "the first transfers (M4.6, M4.27) report it"))]
    pub(crate) fn into_db_error(self) -> DbError {
        match self {
            SideError::Stopped => DbError::Cancelled,
            SideError::TlsLost => DbError::Other(SIDE_TLS_LOST.into()),
            SideError::Failed(e) => e,
        }
    }
}

impl SideConnect {
    /// What a side connection of open connection `id` needs, as the session holds it now.
    pub(crate) fn of(s: &Session, id: ConnectionId) -> Result<SideConnect, EngineError> {
        let c = s.state.connection(Which::Id(id)).ok_or_else(|| disabled(NOT_CONNECTED))?;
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

    /// Connects for `purpose`, unless `stop` is set first.
    pub(crate) async fn open(self, purpose: Purpose, stop: &Stop) -> Result<Arc<dyn Connection>, SideError> {
        if stop.is_set() {
            return Err(SideError::Stopped);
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
                    log::info!("the {} connection has less TLS than the browse connection; nothing was sent", name(purpose));
                    Err(SideError::TlsLost)
                }
                Ok(conn) => Ok(conn),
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
#[cfg_attr(not(test), expect(dead_code, reason = "the first transfers (M4.6, M4.27) open theirs here"))]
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

    use dbee_config::{SshAuth, SshConfig, SslMode};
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
