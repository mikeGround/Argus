//! Which process has a socket open. The kernel tells it only by the open
//! files of each process, and only of an account's own processes.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// Finds the processes of sockets that belong to other accounts, by inode.
/// Installed by the host; none while the privileged helper is absent.
pub type SocketOwnersFn = fn(&[u64]) -> HashMap<u64, u32>;
static SOCKET_OWNERS_FN: OnceLock<SocketOwnersFn> = OnceLock::new();

/// Installs the reader. Only the first installation counts.
pub fn set_socket_owners_fn(f: SocketOwnersFn) {
    let _ = SOCKET_OWNERS_FN.set(f);
}

/// The processes of the sockets with these inodes: the first of each, in the
/// order of `/proc`.
pub(crate) fn find(mut wanted: HashSet<u64>) -> HashMap<u64, u32> {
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
