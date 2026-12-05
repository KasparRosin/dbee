//! [`Gate`]: which local process a loopback listener serves.
//!
//! A listener on `127.0.0.1` can be reached by every process of the machine. The program it is
//! for (`pg_dump`, `mysqldump`) is known by its process id once it has started, and on Linux the
//! kernel says which process holds a connection's socket: the connection's port pair names the
//! socket in `/proc/net/tcp` (or `tcp6`), with its owner's uid and its inode, and the program's
//! `/proc/<pid>/fd` holds a link to `socket:[<inode>]` exactly when it holds that socket. A
//! connection from any other process is closed before anything is read or sent, and does not use
//! up the program's accept.
//!
//! On other systems the gate admits every connection: another local process that connects first
//! takes the program's accept, and the program's run then fails.

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::net::TcpStream;

/// How long a connection waits for the program's id to be given: the program is started right
/// after its listener, and connects only once it runs.
const PID_WAIT: Duration = Duration::from_secs(5);

/// The process a listener serves, given once it has started ([`Gate::admit_only`]).
#[derive(Debug, Default)]
pub struct Gate {
    /// The program's id; `None` once [`Gate::admit_any_process`] was called.
    pid: OnceLock<Option<u32>>,
}

impl Gate {
    /// Only connections held by process `pid` are served from now on. A second call changes
    /// nothing: the first program is the one the listener is for.
    pub fn admit_only(&self, pid: u32) {
        if self.pid.set(Some(pid)).is_err() {
            log::debug!("ssh: a loopback listener's program was given twice; the first one stays");
        }
    }

    /// Every local process is served, as on systems without the check: for a program dbee did not
    /// start itself and so has no id of (a tool run in a container by a test).
    pub fn admit_any_process(&self) {
        if self.pid.set(None).is_err() {
            log::debug!("ssh: a loopback listener's program was given twice; the first one stays");
        }
    }

    /// Whether `client` is the program's connection. Waits up to [`PID_WAIT`] for the program's id.
    pub(crate) async fn admits(&self, client: &TcpStream) -> bool {
        if !cfg!(target_os = "linux") {
            return true;
        }
        let waited = tokio::time::timeout(PID_WAIT, async {
            loop {
                if let Some(pid) = self.pid.get() {
                    return pid.as_ref();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let Ok(pid) = waited.map(|pid| pid.copied()) else {
            log::warn!("ssh: a connection came to a loopback listener before its program was known; it was closed");
            return false;
        };
        let Some(pid) = pid else { return true };
        let (Ok(listening), Ok(peer)) = (client.local_addr(), client.peer_addr()) else { return false };
        let held = held_by(pid, peer, listening);
        if !held {
            log::warn!("ssh: a connection to a loopback listener from another process than its program was closed");
        }
        held
    }
}

/// Whether the socket connected from `peer` to `listening` belongs to this user and is held by
/// process `pid`.
fn held_by(pid: u32, peer: SocketAddr, listening: SocketAddr) -> bool {
    let Some((uid, inode)) = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|table| std::fs::read_to_string(table).ok())
        .find_map(|text| socket_of(&text, peer, listening))
    else {
        return false;
    };
    if Some(uid) != own_uid() || inode == 0 {
        return false;
    }
    let link = format!("socket:[{inode}]");
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
    fds.filter_map(Result::ok).any(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l.as_os_str() == link.as_str()))
}

#[cfg(unix)]
fn own_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(not(unix))]
fn own_uid() -> Option<u32> {
    None
}

/// The uid and inode of the socket in a `/proc/net/tcp{,6}` table whose local address is `local`
/// and whose remote address is `remote`.
fn socket_of(table: &str, local: SocketAddr, remote: SocketAddr) -> Option<(u32, u64)> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(l), Some(r), Some(uid), Some(inode)) = (fields.get(1), fields.get(2), fields.get(7), fields.get(9)) else {
            return None;
        };
        (address(l) == Some(local) && address(r) == Some(remote)).then_some((uid.parse().ok()?, inode.parse().ok()?))
    })
}

/// A `/proc/net/tcp{,6}` address, `0100007F:1F90`: the address as 32-bit words in the kernel's
/// byte order (little-endian on the machines dbee runs on), then the port in hex. An IPv4-mapped
/// IPv6 address is taken as its IPv4 address.
fn address(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let words: Option<Vec<u32>> = (0..ip.len() / 8).map(|i| ip.get(i * 8..i * 8 + 8).and_then(|w| u32::from_str_radix(w, 16).ok())).collect();
    let bytes: Vec<u8> = words?.into_iter().flat_map(|w| if cfg!(target_endian = "little") { w.to_le_bytes() } else { w.to_be_bytes() }).collect();
    let ip = match bytes.len() {
        4 => std::net::IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
        16 => {
            let v6 = std::net::Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?);
            v6.to_ipv4_mapped().map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4)
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_net_tcp_addresses_are_read() {
        let v4: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert_eq!(address("0100007F:1F90"), Some(v4));
        assert_eq!(address("0000000000000000FFFF00000100007F:1F90"), Some(v4));
        assert_eq!(address("00000000000000000000000001000000:0016"), Some("[::1]:22".parse().unwrap()));
        for bad in ["", "0100007F", "0100007F:", "XX00007F:1F90", "0100007F:1F90:1", "01007F:1F90"] {
            assert_eq!(address(bad), None, "{bad}");
        }
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
             0: 0100007F:9C40 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 424242 1 0000000000000000 20 4 30 10 -1\n";
        assert_eq!(socket_of(table, "127.0.0.1:40000".parse().unwrap(), v4), Some((1000, 424242)));
        assert_eq!(socket_of(table, v4, "127.0.0.1:40000".parse().unwrap()), None);
    }
}
