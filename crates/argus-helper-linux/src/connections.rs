//! Closing a TCP connection over the kernel's socket diagnostics, which only
//! a process with `CAP_NET_ADMIN` may ask for.
//!
//! The connection is looked up first, and closed by the cookie the kernel
//! gave it: one that took its place with the same two ends is not touched.

use std::io;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use serde_json::{Value, json};

use crate::reply::{errno_failure, failure};

const SOCK_DIAG_BY_FAMILY: u16 = 20;
const SOCK_DESTROY: u16 = 21;
const ERROR: u16 = 2;
const DONE: u16 = 3;
const REQUEST: u16 = 1;
const ACKNOWLEDGE: u16 = 4;
const DUMP: u16 = 0x300;
const ESTABLISHED: u8 = 1;
/// `nlmsghdr`, and the `inet_diag_sockid` at the same place in the request
/// (`inet_diag_req_v2`, after 8 bytes) as in the answer (after 4).
const HEADER: usize = 16;
const ID: usize = 48;
const PART: usize = 64 * 1024;

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// An address as the kernel lays it out: IPv4 in the first four bytes.
fn laid_out(address: IpAddr) -> [u8; 16] {
    match address {
        IpAddr::V4(address) => {
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(&address.octets());
            bytes
        }
        IpAddr::V6(address) => address.octets(),
    }
}

fn open() -> io::Result<OwnedFd> {
    let socket = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_SOCK_DIAG,
        )
    };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor just opened, owned by nothing else.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    let wait = libc::timeval {
        tv_sec: 1,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const wait).cast(),
            size_of_val(&wait) as libc::socklen_t,
        );
    }
    Ok(socket)
}

/// Sends one request about established TCP connections of `family`, and hands
/// each message of the answer to `each`, until the kernel says it is done.
fn ask(
    kind: u16,
    flags: u16,
    family: u8,
    id: &[u8; ID],
    mut each: impl FnMut(&[u8]),
) -> io::Result<()> {
    let socket = open()?;
    let mut message = Vec::with_capacity(HEADER + 8 + ID);
    message.extend(((HEADER + 8 + ID) as u32).to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend((flags | REQUEST).to_ne_bytes());
    message.extend([0; 8]);
    message.extend([family, libc::IPPROTO_TCP as u8, 0, 0]);
    message.extend((1u32 << ESTABLISHED).to_ne_bytes());
    message.extend(id);
    let fd = socket.as_raw_fd();
    if unsafe { libc::send(fd, message.as_ptr().cast(), message.len(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut part = vec![0u8; PART];
    loop {
        let length = unsafe { libc::recv(fd, part.as_mut_ptr().cast(), part.len(), 0) };
        if length < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if length == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut rest = &part[..length as usize];
        while let Some(length) = u32_at(rest, 0).map(|length| length as usize) {
            let (Some(body), Some(kind)) = (rest.get(HEADER..length), u16_at(rest, 4)) else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            match kind {
                DONE => return Ok(()),
                ERROR => {
                    return match u32_at(body, 0).map(|code| code as i32) {
                        Some(0) => Ok(()),
                        Some(code) => Err(io::Error::from_raw_os_error(-code)),
                        None => Err(io::ErrorKind::InvalidData.into()),
                    };
                }
                _ => each(body),
            }
            rest = rest.get((length + 3) & !3..).unwrap_or_default();
        }
    }
}

/// The ends of a connection as an `inet_diag_sockid` begins with them: both
/// ports, then both addresses.
fn ends(local: (IpAddr, u16), remote: (IpAddr, u16)) -> [u8; 36] {
    let mut bytes = [0; 36];
    bytes[..2].copy_from_slice(&local.1.to_be_bytes());
    bytes[2..4].copy_from_slice(&remote.1.to_be_bytes());
    bytes[4..20].copy_from_slice(&laid_out(local.0));
    bytes[20..].copy_from_slice(&laid_out(remote.0));
    bytes
}

/// The `inet_diag_sockid` in a message of the kernel, with the interface and
/// the cookie, when it is the established connection between `ends`.
fn identified(message: &[u8], ends: &[u8; 36]) -> Option<[u8; ID]> {
    let id: [u8; ID] = message.get(4..4 + ID)?.try_into().ok()?;
    (message[1] == ESTABLISHED && id.starts_with(ends)).then_some(id)
}

/// Closes the established connection between the two ends. Both sides of it
/// see an aborted connection.
pub fn close(local: (IpAddr, u16), remote: (IpAddr, u16)) -> Value {
    if local.0.is_ipv4() != remote.0.is_ipv4() || local.1 == 0 || remote.1 == 0 {
        return failure("invalid");
    }
    let family = if local.0.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    } as u8;
    let ends = ends(local, remote);
    let mut found = None;
    let listed = ask(SOCK_DIAG_BY_FAMILY, DUMP, family, &[0; ID], |message| {
        found = found.or_else(|| identified(message, &ends));
    });
    if let Err(error) = listed {
        return errno_failure(&error);
    }
    let Some(id) = found else {
        return failure("stale");
    };
    match ask(SOCK_DESTROY, ACKNOWLEDGE, family, &id, |_| {}) {
        Ok(()) => json!({ "ok": true }),
        // It ended meanwhile, or another one has its place.
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESTALE)) => {
            failure("stale")
        }
        Err(error) => errno_failure(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    fn end(address: &str, port: u16) -> (IpAddr, u16) {
        (address.parse().unwrap(), port)
    }

    #[test]
    fn two_ends_of_one_family_are_needed() {
        let v4 = end("192.0.2.1", 50000);
        for remote in [end("2001:db8::1", 443), end("192.0.2.2", 0)] {
            assert_eq!(close(v4, remote)["error"], "invalid");
        }
    }

    #[test]
    fn only_the_established_connection_between_the_ends_is_taken() {
        let wanted = ends(end("192.0.2.1", 50000), end("198.51.100.2", 443));
        let mut message = vec![0u8; 72];
        message[1] = ESTABLISHED;
        message[4..40].copy_from_slice(&wanted);
        message[44..52].copy_from_slice(&[7; 8]);
        assert_eq!(identified(&message, &wanted).unwrap()[40..], [7; 8]);
        let other = ends(end("192.0.2.1", 50001), end("198.51.100.2", 443));
        assert_eq!(identified(&message, &other), None);
        message[1] = 10;
        assert_eq!(identified(&message, &wanted), None);
        assert_eq!(identified(&message[..40], &wanted), None);
    }

    /// Needs `CAP_NET_ADMIN`, which a network namespace of its own gives:
    /// `unshare -rn sh -c 'ip link set lo up && <test program> --ignored'`.
    #[test]
    #[ignore = "closes connections; run it in a network namespace of its own"]
    fn a_connection_is_closed_and_no_other() {
        for address in ["127.0.0.1", "::1"] {
            let listener = TcpListener::bind((address, 0)).unwrap();
            let to = listener.local_addr().unwrap();
            let mut closed = TcpStream::connect(to).unwrap();
            let kept = TcpStream::connect(to).unwrap();
            let local = closed.local_addr().unwrap();
            let ask = || close((local.ip(), local.port()), (to.ip(), to.port()));
            assert_eq!(ask(), json!({ "ok": true }));
            assert!(closed.read(&mut [0]).is_err());
            kept.set_nonblocking(true).unwrap();
            let error = (&kept).read(&mut [0]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            assert_eq!(ask()["error"], "stale");
        }
    }
}
