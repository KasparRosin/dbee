//! [`Forward`]: a listener on `127.0.0.1` that carries each connection it accepts through a channel
//! of its own, for a separate program (`pg_dump`, `mysqldump`, …) that cannot use a
//! [`TunnelStream`](crate::TunnelStream).
//!
//! It carries database passwords and data, so who can connect and for how long is kept tight: it
//! binds `127.0.0.1` only, on a port the OS picks; it serves only the program it is for
//! ([`Forward::admit_only`], checked on Linux: [`Gate`]); it accepts at most `max_accepts` of that
//! program's connections and closes its listener as it takes the last one; dropping it closes the
//! listener and every connection it carries.
//!
//! Accepting ([`serve`]) knows nothing of what a connection carries: [`relay`] is one way to handle
//! a connection, copying bytes both ways; `dbee-dump`'s TLS bridge is another, on the same loop.

use std::collections::VecDeque;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinError, JoinHandle, JoinSet};

use crate::peer::Gate;
use crate::{SshError, Tunnel, address};

/// The most connections from other processes a listener closes before it closes itself: a
/// program's connection behind that many is not waited for.
const REFUSED_MAX: usize = 16;

/// A listener on `127.0.0.1:<addr.port()>` that a [`Tunnel`] forwards to one `host:port`.
///
/// Dropping it closes the listener and every connection it carries, wherever it is dropped: the
/// runtime ends them as it cancels the forward's task, at once while it runs.
pub struct Forward {
    /// Where the program connects: `127.0.0.1` and the port the OS chose.
    pub addr: SocketAddr,
    task: JoinHandle<()>,
    error: Arc<Mutex<Option<SshError>>>,
    gate: Arc<Gate>,
}

impl Forward {
    /// Serves only connections held by process `pid`, the program started for this forward
    /// ([`Gate`]). Until it is called a connection waits a few seconds for it, then is closed.
    pub fn admit_only(&self, pid: u32) {
        self.gate.admit_only(pid);
    }

    /// Serves any local process: for a program dbee did not start itself
    /// (`dbee_ssh::Gate::admit_any_process`).
    pub fn admit_any_process(&self) {
        self.gate.admit_any_process();
    }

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
        let gate = Arc::new(Gate::default());
        let task = runtime.spawn(serve(listener, max_accepts, Arc::clone(&gate), handle));
        Ok(Forward { addr, task, error, gate })
    }
}

/// Accepts up to `max_accepts` connections that `gate` admits and hands each to `handle` on a task
/// of its own; a connection the gate refuses is closed at once and uses up no accept (after
/// [`REFUSED_MAX`] of them the listener closes). Each connection is decided on a task of its own,
/// so a slow decision (another process's connection, before its program is known) runs beside the
/// others; at most [`REFUSED_MAX`] are being decided at once. Connections are served in the order
/// they were accepted: each waits for the decisions of those accepted before it, and one refused
/// frees the next at once, so of two connections the gate admits the first accepted is the one
/// served when one accept is left. The listener is closed as the last one is taken, before it is
/// handled, and connections still waiting for the gate then are closed. A failed accept counts
/// too, so a broken listener cannot spin. Ends when every handler has ended; cancelling it cancels
/// them. Public for the other handlers of a loopback listener (`dbee-dump`'s TLS bridge), so the
/// limit, the gate and the lifetime are kept in one place.
pub async fn serve<F, H>(listener: TcpListener, max_accepts: usize, gate: Arc<Gate>, handle: H)
where
    H: Fn(TcpStream) -> F,
    F: Future<Output = ()> + Send + 'static,
{
    let mut handlers = JoinSet::new();
    let mut deciding = Deciding::default();
    let (mut taken, mut refused) = (0usize, 0usize);
    while taken < max_accepts {
        let room = deciding.0.len() < REFUSED_MAX;
        let event = {
            // Only the decision of the connection accepted first is awaited; the later ones run
            // on their own tasks meanwhile.
            let first = deciding.0.front_mut();
            tokio::select! {
                accepted = listener.accept(), if room => Event::Accepted(accepted.map(|(client, _)| client)),
                decided = async move {
                    match first {
                        Some(task) => task.await,
                        None => std::future::pending().await,
                    }
                } => Event::Decided(decided),
            }
        };
        match event {
            Event::Accepted(Ok(client)) => {
                let gate = Arc::clone(&gate);
                deciding.0.push_back(tokio::spawn(async move { gate.admits(&client).await.then_some(client) }));
            }
            Event::Accepted(Err(e)) => {
                log::warn!("ssh: the forward could not accept a connection: {e}");
                taken = taken.saturating_add(1);
            }
            Event::Decided(decided) => {
                deciding.0.pop_front();
                if let Ok(Some(client)) = decided {
                    taken = taken.saturating_add(1);
                    handlers.spawn(handle(client));
                } else {
                    refused = refused.saturating_add(1);
                    if refused >= REFUSED_MAX {
                        log::warn!("ssh: a loopback listener closed after {REFUSED_MAX} connections from other processes");
                        break;
                    }
                }
            }
        }
    }
    drop(listener);
    // Connections still waiting for the gate are closed with their tasks.
    drop(deciding);
    while handlers.join_next().await.is_some() {}
}

/// What [`serve`] waited for.
enum Event {
    Accepted(std::io::Result<TcpStream>),
    Decided(Result<Option<TcpStream>, JoinError>),
}

/// The gate's decisions under way, in the order their connections were accepted; dropped (also
/// when [`serve`] is cancelled), it stops them, which closes their connections.
#[derive(Default)]
struct Deciding(VecDeque<JoinHandle<Option<TcpStream>>>);

impl Drop for Deciding {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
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
