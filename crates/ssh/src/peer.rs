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
        // `/proc` is read with blocking calls: off the accept loop's thread.
        let held = tokio::task::spawn_blocking(move || held_by(pid, peer, listening)).await.unwrap_or(false);
        if !held {
            log::warn!("ssh: a connection to a loopback listener from another process than its program was closed");
        }
        held
    }
}

/// Whether the socket connected from `peer` to `listening` belongs to this user and is held by
/// process `pid`.
/// A table or a program's open files beyond these caps is refused: a machine with that many
/// sockets (about 100,000 lines of 150 bytes) or a tool with that many open files is not one a
/// dump runs on.
fn held_by(pid: u32, peer: SocketAddr, listening: SocketAddr) -> bool {
    let mut tables = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        match read_capped(table) {
            Ok(Some(text)) => tables.push(text),
            Ok(None) => {
                log::warn!("ssh: {table} is longer than {TABLE_MAX} bytes; the connection was refused");
                return false;
            }
            // A system without IPv6 has no tcp6 table.
            Err(_) => {}
        }
    }
    let socket = tables.iter().find_map(|text| socket_of(text, peer, listening));
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
    let fds: Vec<_> = fds.take(FDS_MAX.saturating_add(1)).filter_map(Result::ok).collect();
    if fds.len() > FDS_MAX {
        log::warn!("ssh: the program has more than {FDS_MAX} open files; the connection was refused");
        return false;
    }
    let links = fds.iter().filter_map(|fd| std::fs::read_link(fd.path()).ok());
    admitted(socket, own_uid(), links)
}

/// The most bytes of one `/proc/net/tcp{,6}` table read.
const TABLE_MAX: u64 = 16 * 1024 * 1024;
/// The most open files of the program looked at.
const FDS_MAX: usize = 65_536;

/// The text of `path`, `None` when it is longer than [`TABLE_MAX`].
fn read_capped(path: &str) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)?.take(TABLE_MAX.saturating_add(1)).read_to_string(&mut text)?;
    Ok((text.len() as u64 <= TABLE_MAX).then_some(text))
}

/// The gate's decision: the socket (`(uid, inode)` from the table; `None` when it is not listed)
/// is this user's (`own`), has an inode, and is among the program's open files (`links`, what
/// each of its `/proc/<pid>/fd` entries points at).
fn admitted(socket: Option<(u32, u64)>, own: Option<u32>, mut links: impl Iterator<Item = std::path::PathBuf>) -> bool {
    let Some((uid, inode)) = socket else { return false };
    if Some(uid) != own || inode == 0 {
        return false;
    }
    let link = format!("socket:[{inode}]");
    links.any(|l| l.as_os_str() == link.as_str())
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
    fn the_gate_admits_only_this_users_socket_held_by_the_program() {
        let fds = |l: &[&str]| l.iter().map(std::path::PathBuf::from).collect::<Vec<_>>().into_iter();
        let held = ["/dev/null", "pipe:[7]", "socket:[424242]"];
        let cases: [(Option<(u32, u64)>, Option<u32>, &[&str], bool); 8] = [
            (Some((1000, 424242)), Some(1000), &held, true),
            // Another user's process.
            (Some((1001, 424242)), Some(1000), &held, false),
            // This user's, but another process holds it.
            (Some((1000, 424242)), Some(1000), &["socket:[424243]", "socket:[4242420]"], false),
            (Some((1000, 424242)), Some(1000), &[], false),
            // Not in the table (the connection already closed).
            (None, Some(1000), &held, false),
            // No inode: a socket the kernel lists while it closes.
            (Some((1000, 0)), Some(1000), &["socket:[0]"], false),
            // The own uid unknown.
            (Some((1000, 424242)), None, &held, false),
            (Some((0, 424242)), Some(0), &held, true),
        ];
        for (socket, own, links, want) in cases {
            assert_eq!(admitted(socket, own, fds(links)), want, "{socket:?} {own:?} {links:?}");
        }
    }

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
        // tcp6: an IPv4-mapped pair and an IPv6 loopback pair, in the kernel's layout.
        let table6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
             0: 0000000000000000FFFF00000100007F:9C40 0000000000000000FFFF00000100007F:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 515151 1 0000000000000000 20 4 30 10 -1\n   \
             1: 00000000000000000000000001000000:9C41 00000000000000000000000001000000:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 616161 1 0000000000000000 20 4 30 10 -1\n";
        assert_eq!(socket_of(table6, "127.0.0.1:40000".parse().unwrap(), v4), Some((1000, 515151)));
        assert_eq!(socket_of(table6, "[::1]:40001".parse().unwrap(), "[::1]:8080".parse().unwrap()), Some((1000, 616161)));
        assert_eq!(socket_of(table6, "[::1]:40000".parse().unwrap(), "[::1]:8080".parse().unwrap()), None);
    }
}
