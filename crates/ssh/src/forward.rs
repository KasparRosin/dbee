//! [`Forward`]: a listener on `127.0.0.1` that carries each connection it accepts through a channel
//! of its own, for a separate program (`pg_dump`, `mysqldump`, …) that cannot use a
//! [`TunnelStream`](crate::TunnelStream).
//!
//! It carries database passwords and data, so who can connect and for how long is kept tight: it
//! binds `127.0.0.1` only, on a port the OS picks; it accepts at most `max_accepts` connections and
//! closes its listener as it takes the last one; dropping it closes the listener and every
//! connection it carries.
//!
//! Accepting ([`serve`]) knows nothing of what a connection carries: [`relay`] is one way to handle
//! a connection, copying bytes both ways; `dbee-dump`'s TLS bridge is another, on the same loop.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use crate::{SshError, Tunnel, address};

/// A listener on `127.0.0.1:<addr.port()>` that a [`Tunnel`] forwards to one `host:port`.
///
/// Dropping it closes the listener and every connection it carries, wherever it is dropped: the
/// runtime ends them as it cancels the forward's task, at once while it runs.
pub struct Forward {
    /// Where the program connects: `127.0.0.1` and the port the OS chose.
    pub addr: SocketAddr,
    task: JoinHandle<()>,
    error: Arc<Mutex<Option<SshError>>>,
}

impl Forward {
    /// Why the first connection that could not be carried was closed (the SSH server refused or
    /// could not reach the target, or the tunnel had closed); `None` while every one was carried.
    /// The program sees only a closed connection; this is what to tell the user.
    pub fn error(&self) -> Option<SshError> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
}

impl std::fmt::Debug for Forward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forward").field("addr", &self.addr).field("finished", &self.task.is_finished()).finish()
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        // Cancelling the task drops the listener and its `JoinSet`, which cancels every relay.
        self.task.abort();
    }
}

impl Tunnel {
    /// Listens on `127.0.0.1` (a port the OS chooses) and carries each accepted connection to
    /// `host:port`, as the SSH server resolves it, through a channel of its own. The listener
    /// closes once `max_accepts` connections were taken, or when the [`Forward`] is dropped; it
    /// never binds another address. Called on a Tokio runtime.
    pub async fn forward(self: &Arc<Self>, host: &str, port: u16, max_accepts: usize) -> Result<Forward, SshError> {
        let target = address(host, port);
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| SshError::Channel(format!("forwarding to {target} needs a tokio runtime")))?;
        if self.is_closed() {
            return Err(SshError::Channel(format!("the SSH connection is closed, so {target} cannot be reached")));
        }
        let listening = |e: std::io::Error| SshError::Channel(format!("could not listen on 127.0.0.1 for {target}: {e}"));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(listening)?;
        let addr = listener.local_addr().map_err(listening)?;
        log::info!("ssh: forwarding {addr} to {target} for at most {max_accepts} connections");
        let error = Arc::new(Mutex::new(None));
        let (tunnel, host, first_error) = (Arc::clone(self), Arc::<str>::from(host), Arc::clone(&error));
        let handle = move |client| relay(Arc::clone(&tunnel), Arc::clone(&host), port, client, Arc::clone(&first_error));
        let task = runtime.spawn(serve(listener, max_accepts, handle));
        Ok(Forward { addr, task, error })
    }
}

/// Accepts up to `max_accepts` connections and hands each to `handle` on a task of its own. The
/// listener is closed as the last one is taken, before it is handled. A failed accept counts too,
/// so a broken listener cannot spin. Ends when every handler has ended; cancelling it cancels them.
/// Public for the other handlers of a loopback listener (`dbee-dump`'s TLS bridge), so the limit
/// and the lifetime are kept in one place.
pub async fn serve<F, H>(listener: TcpListener, max_accepts: usize, handle: H)
where
    H: Fn(TcpStream) -> F,
    F: Future<Output = ()> + Send + 'static,
{
    let mut handlers = JoinSet::new();
    let mut listener = Some(listener);
    for left in (0..max_accepts).rev() {
        let Some(open) = listener.as_ref() else { break };
        let accepted = open.accept().await;
        if left == 0 {
            listener = None;
        }
        match accepted {
            Ok((client, _)) => {
                handlers.spawn(handle(client));
            }
            Err(e) => log::warn!("ssh: the forward could not accept a connection: {e}"),
        }
    }
    drop(listener);
    while handlers.join_next().await.is_some() {}
}

/// Carries `client` to `host:port` through a new channel, both ways, until both sides are done.
/// When the channel cannot be opened, the reason is kept in `error` (the first one only) before
/// `client` is closed.
async fn relay(tunnel: Arc<Tunnel>, host: Arc<str>, port: u16, mut client: TcpStream, error: Arc<Mutex<Option<SshError>>>) {
    if client.set_nodelay(true).is_err() {
        log::debug!("ssh: could not turn Nagle's algorithm off on a forwarded connection");
    }
    match tunnel.connect(&host, port).await {
        Ok(mut channel) => {
            if let Err(e) = tokio::io::copy_bidirectional(&mut client, &mut channel).await {
                log::debug!("ssh: a forwarded connection to {} ended: {e}", address(&host, port));
            }
        }
        Err(e) => {
            log::warn!("ssh: a forwarded connection was closed: {e}");
            if let Ok(mut slot) = error.lock() {
                slot.get_or_insert(e);
            }
        }
    }
}
