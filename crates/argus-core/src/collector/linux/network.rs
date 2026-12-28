//! What each process sends and receives over TCP, from the byte counts the
//! kernel keeps for every connection (`sock_diag`). It keeps none for UDP,
//! and a connection that opens and closes between two samples is not seen.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::netlink::{DUMP, Netlink, attribute, u32_at, u64_at};
use crate::process::ProcessRow;

const SOCK_DIAG_BY_FAMILY: u16 = 20;
const INET_DIAG_INFO: u16 = 2;
/// Every state but TIME_WAIT, CLOSE, LISTEN and those of a new connection:
/// the ones that carry data.
const STATES: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 8 | 1 << 9 | 1 << 11;
/// Finding a connection's process means looking at every open file.
const SEARCH_EVERY: Duration = Duration::from_secs(1);
/// A connection nobody was found for is looked for again after this.
const RETRY_AFTER: Duration = Duration::from_secs(15);

/// Finds the processes of sockets that belong to other accounts, by inode.
/// Installed by the host; none while the privileged helper is absent.
pub type SocketOwnersFn = fn(&[u64]) -> HashMap<u64, u32>;
static SOCKET_OWNERS_FN: OnceLock<SocketOwnersFn> = OnceLock::new();

/// Installs the reader. Only the first installation counts.
pub fn set_socket_owners_fn(f: SocketOwnersFn) {
    let _ = SOCKET_OWNERS_FN.set(f);
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Bytes {
    sent: u64,
    received: u64,
}

#[derive(Debug, PartialEq)]
struct Connection {
    /// The kernel's number for the socket, never used twice.
    cookie: u64,
    inode: u64,
    loopback: bool,
    bytes: Bytes,
}

/// An `inet_diag_msg` with its `tcp_info`.
fn parse(message: &[u8]) -> Option<Connection> {
    let v6 = i32::from(*message.first()?) == libc::AF_INET6;
    let address = |at: usize| -> Option<IpAddr> {
        let bytes = message.get(at..at + 16)?;
        Some(if v6 {
            let address = Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?);
            address
                .to_ipv4_mapped()
                .map_or(IpAddr::V6(address), IpAddr::V4)
        } else {
            IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(&bytes[..4]).ok()?))
        })
    };
    let (local, remote) = (address(8)?, address(24)?);
    let info = attribute(message.get(72..)?, INET_DIAG_INFO)?;
    Some(Connection {
        cookie: u64_at(message, 44)?,
        inode: u64::from(u32_at(message, 68)?),
        // Traffic to this computer's own address takes the loopback too.
        loopback: remote.is_loopback() || local == remote,
        bytes: Bytes {
            sent: u64_at(info, 120)?,
            received: u64_at(info, 128)?,
        },
    })
}

fn connections(netlink: &mut Netlink) -> std::io::Result<Vec<Connection>> {
    let mut out = Vec::new();
    for family in [libc::AF_INET, libc::AF_INET6] {
        // `inet_diag_req_v2`: no socket in particular.
        let mut request = [0u8; 56];
        request[0] = family as u8;
        request[1] = libc::IPPROTO_TCP as u8;
        request[2] = 1 << (INET_DIAG_INFO - 1);
        request[4..8].copy_from_slice(&STATES.to_ne_bytes());
        netlink.request(SOCK_DIAG_BY_FAMILY, DUMP, &request, |message| {
            out.extend(parse(message));
        })?;
    }
    Ok(out)
}

/// The processes of the sockets with these inodes: the first of each, in the
/// order of `/proc`.
fn find_owners(mut wanted: HashSet<u64>) -> HashMap<u64, u32> {
    let mut found = HashMap::new();
    for process in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        if wanted.is_empty() {
            return found;
        }
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|pid| pid.parse().ok())
        else {
            continue;
        };
        for file in std::fs::read_dir(process.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let inode = std::fs::read_link(file.path()).ok().and_then(|link| {
                let number = link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
                number.parse::<u64>().ok()
            });
            if let Some(inode) = inode
                && wanted.remove(&inode)
            {
                found.insert(inode, pid);
            }
        }
    }
    if !wanted.is_empty()
        && let Some(owners) = SOCKET_OWNERS_FN.get()
    {
        let rest: Vec<u64> = wanted.into_iter().collect();
        found.extend(owners(&rest));
    }
    found
}

/// Searches on a thread of its own: it takes tens of milliseconds.
struct Search {
    request: mpsc::SyncSender<HashSet<u64>>,
    reply: mpsc::Receiver<HashMap<u64, u32>>,
}

impl Search {
    fn start() -> Option<Self> {
        let (request, requests) = mpsc::sync_channel::<HashSet<u64>>(1);
        let (found, reply) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("argus-sockets".into())
            .spawn(move || {
                while let Ok(wanted) = requests.recv() {
                    if found.send(find_owners(wanted)).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { request, reply })
    }
}

#[derive(Default)]
struct Socket {
    bytes: Bytes,
    loopback: bool,
    inode: u64,
    /// Counted, but not yet given to a process.
    waiting: Bytes,
    seen: bool,
}

/// The counters, apart from where they come from.
#[derive(Default)]
struct Traffic {
    sockets: HashMap<u64, Socket>,
    owners: HashMap<u64, u32>,
    unowned: HashMap<u64, Instant>,
    primed: bool,
}

impl Traffic {
    /// Bytes per process since the last call: to other computers, and within
    /// this one.
    fn advance(&mut self, connections: Vec<Connection>) -> HashMap<u32, [Bytes; 2]> {
        for socket in self.sockets.values_mut() {
            socket.seen = false;
        }
        for connection in connections {
            // What a connection older than Argus carried so far says nothing
            // about now; a new one's bytes are all of this interval.
            let known = self.sockets.contains_key(&connection.cookie);
            let socket = self.sockets.entry(connection.cookie).or_default();
            if !known && !self.primed {
                socket.bytes = connection.bytes;
            }
            let more = |now: u64, before: u64| now.saturating_sub(before);
            socket.waiting.sent += more(connection.bytes.sent, socket.bytes.sent);
            socket.waiting.received += more(connection.bytes.received, socket.bytes.received);
            socket.bytes = connection.bytes;
            socket.loopback = connection.loopback;
            // A closed socket has no inode any more, but its process did.
            if connection.inode != 0 {
                socket.inode = connection.inode;
            }
            socket.seen = true;
        }
        self.primed = true;
        self.sockets.retain(|_, socket| socket.seen);
        let live: HashSet<u64> = self.sockets.values().map(|socket| socket.inode).collect();
        self.owners.retain(|inode, _| live.contains(inode));
        self.unowned.retain(|inode, _| live.contains(inode));
        let mut out: HashMap<u32, [Bytes; 2]> = HashMap::new();
        for socket in self.sockets.values_mut() {
            if let Some(&pid) = self.owners.get(&socket.inode) {
                let total = &mut out.entry(pid).or_default()[usize::from(socket.loopback)];
                total.sent += socket.waiting.sent;
                total.received += socket.waiting.received;
                socket.waiting = Bytes::default();
            }
        }
        out
    }

    fn without_owner(&self, now: Instant) -> HashSet<u64> {
        self.sockets
            .values()
            .map(|socket| socket.inode)
            .filter(|inode| *inode != 0 && !self.owners.contains_key(inode))
            .filter(|inode| {
                self.unowned
                    .get(inode)
                    .is_none_or(|at| now.duration_since(*at) >= RETRY_AFTER)
            })
            .collect()
    }

    fn found(&mut self, asked: &HashSet<u64>, owners: HashMap<u64, u32>, now: Instant) {
        // Bytes counted over the many seconds no process was known would show
        // as a burst that never was.
        for socket in self.sockets.values_mut() {
            if owners.contains_key(&socket.inode) && self.unowned.remove(&socket.inode).is_some() {
                socket.waiting = Bytes::default();
            }
        }
        for inode in asked {
            if !owners.contains_key(inode) {
                self.unowned.insert(*inode, now);
            }
        }
        self.owners.extend(owners);
    }
}

pub(crate) struct NetworkSource {
    netlink: Option<Netlink>,
    search: Option<Search>,
    asked: Option<HashSet<u64>>,
    asked_at: Option<Instant>,
    traffic: Traffic,
    last: Option<Instant>,
}

impl NetworkSource {
    pub fn new() -> Self {
        Self {
            netlink: Netlink::open(libc::NETLINK_SOCK_DIAG).ok(),
            search: Search::start(),
            asked: None,
            asked_at: None,
            traffic: Traffic::default(),
            last: None,
        }
    }

    /// Fills in the processes' rates; false where the kernel does not tell.
    pub fn sample(&mut self, processes: &mut [ProcessRow]) -> bool {
        let Some(netlink) = &mut self.netlink else {
            return false;
        };
        let connections = match connections(netlink) {
            Ok(connections) => connections,
            Err(error) => {
                // A kernel without `inet_diag`, or a sandbox that hides it.
                crate::diagnostics::warn("network.sock-diag", crate::diagnostics::io(&error));
                self.netlink = None;
                return false;
            }
        };
        let now = Instant::now();
        if let Some(search) = &self.search
            && let Ok(owners) = search.reply.try_recv()
            && let Some(asked) = self.asked.take()
        {
            self.traffic.found(&asked, owners, now);
        }
        let totals = self.traffic.advance(connections);
        if self.asked.is_none()
            && self
                .asked_at
                .is_none_or(|at| now.duration_since(at) >= SEARCH_EVERY)
        {
            let wanted = self.traffic.without_owner(now);
            if !wanted.is_empty()
                && let Some(search) = &self.search
                && search.request.try_send(wanted.clone()).is_ok()
            {
                self.asked = Some(wanted);
                self.asked_at = Some(now);
            }
        }
        let secs = self
            .last
            .replace(now)
            .map(|last| now.duration_since(last).as_secs_f64())
            .filter(|secs| *secs > 0.);
        for process in processes {
            let [remote, local] = totals.get(&process.pid).copied().unwrap_or_default();
            let rate = |bytes: u64| secs.map_or(0, |secs| (bytes as f64 / secs) as u64);
            process.net_sent = rate(remote.sent);
            process.net_received = rate(remote.received);
            process.net_loopback_sent = Some(rate(local.sent));
            process.net_loopback_received = Some(rate(local.received));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(cookie: u64, sent: u64, received: u64) -> Connection {
        Connection {
            cookie,
            inode: cookie * 10,
            loopback: false,
            bytes: Bytes { sent, received },
        }
    }

    #[test]
    fn bytes_wait_until_the_process_is_known() {
        let now = Instant::now();
        let mut traffic = Traffic::default();
        assert!(traffic.advance(vec![connection(1, 500, 900)]).is_empty());
        let asked = traffic.without_owner(now);
        assert_eq!(asked, HashSet::from([10]));
        // The second connection opened since, with all of its bytes.
        traffic.advance(vec![connection(1, 600, 900), connection(2, 7, 8)]);
        traffic.found(&asked, HashMap::from([(10, 42)]), now);
        let totals = traffic.advance(vec![connection(1, 650, 1000), connection(2, 7, 8)]);
        let expected = Bytes {
            sent: 150,
            received: 100,
        };
        assert_eq!(totals[&42], [expected, Bytes::default()]);
        assert_eq!(totals.len(), 1);
        traffic.found(&HashSet::from([20]), HashMap::from([(20, 43)]), now);
        let totals = traffic.advance(vec![connection(2, 7, 8)]);
        assert_eq!(
            totals[&43][0],
            Bytes {
                sent: 7,
                received: 8
            }
        );
        assert!(!totals.contains_key(&42));
    }

    #[test]
    fn a_connection_nobody_owns_is_not_looked_for_every_time() {
        let now = Instant::now();
        let mut traffic = Traffic::default();
        traffic.advance(vec![connection(1, 0, 0)]);
        traffic.found(&HashSet::from([10]), HashMap::new(), now);
        assert!(traffic.without_owner(now).is_empty());
        assert_eq!(traffic.without_owner(now + RETRY_AFTER).len(), 1);
        // Found at last: what it carried meanwhile is no burst.
        traffic.advance(vec![connection(1, 1 << 30, 0)]);
        traffic.found(&HashSet::from([10]), HashMap::from([(10, 5)]), now);
        let totals = traffic.advance(vec![connection(1, (1 << 30) + 9, 0)]);
        assert_eq!(totals[&5][0].sent, 9);
    }

    #[test]
    fn a_connection_to_this_computer_is_loopback() {
        let mut message = vec![0u8; 72];
        message[0] = libc::AF_INET as u8;
        message[8..12].copy_from_slice(&[192, 0, 2, 1]);
        message[24..28].copy_from_slice(&[198, 51, 100, 7]);
        message[44..52].copy_from_slice(&77u64.to_ne_bytes());
        message[68..72].copy_from_slice(&5u32.to_ne_bytes());
        let mut info = vec![0u8; 232];
        info[120..128].copy_from_slice(&11u64.to_ne_bytes());
        info[128..136].copy_from_slice(&22u64.to_ne_bytes());
        crate::netlink::put_attribute(&mut message, INET_DIAG_INFO, &info);
        let remote = parse(&message).unwrap();
        assert_eq!((remote.cookie, remote.inode), (77, 5));
        assert_eq!((remote.bytes.sent, remote.bytes.received), (11, 22));
        assert!(!remote.loopback);
        message[24..28].copy_from_slice(&[192, 0, 2, 1]);
        assert!(parse(&message).unwrap().loopback);
        assert_eq!(parse(&message[..60]), None);
    }
}
