//! Requests to the kernel over netlink, and the attributes in its answers.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const HEADER: usize = 16;
const DONE: u16 = 3;
const ERROR: u16 = 2;
/// The kernel's own limit for one part of a dump is 32 KiB.
const PART: usize = 64 * 1024;

pub(crate) const REQUEST: u16 = 1;
pub(crate) const DUMP: u16 = 0x300;

pub(crate) struct Netlink {
    socket: OwnedFd,
    sequence: u32,
    part: Vec<u8>,
}

fn align(length: usize) -> usize {
    (length + 3) & !3
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

pub(crate) fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

pub(crate) fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// The attributes laid out in `bytes`: kind and contents.
pub(crate) fn attributes(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let length = usize::from(u16_at(bytes, 0)?);
        // The two highest bits are flags.
        let kind = u16_at(bytes, 2)? & 0x3fff;
        let contents = bytes.get(4..length)?;
        bytes = bytes.get(align(length)..).unwrap_or_default();
        Some((kind, contents))
    })
}

pub(crate) fn attribute(bytes: &[u8], wanted: u16) -> Option<&[u8]> {
    attributes(bytes)
        .find(|(kind, _)| *kind == wanted)
        .map(|(_, contents)| contents)
}

pub(crate) fn put_attribute(out: &mut Vec<u8>, kind: u16, contents: &[u8]) {
    out.extend(((4 + contents.len()) as u16).to_ne_bytes());
    out.extend(kind.to_ne_bytes());
    out.extend(contents);
    out.resize(align(out.len()), 0);
}

impl Netlink {
    pub fn open(protocol: libc::c_int) -> io::Result<Self> {
        let socket = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                protocol,
            )
        };
        if socket < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just opened, owned by nothing else.
        let socket = unsafe { OwnedFd::from_raw_fd(socket) };
        // The kernel answers at once; never wait for good all the same.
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
        Ok(Self {
            socket,
            sequence: 0,
            part: vec![0; PART],
        })
    }

    /// Sends one request and hands every message of the answer to `each`.
    pub fn request(
        &mut self,
        kind: u16,
        flags: u16,
        body: &[u8],
        mut each: impl FnMut(&[u8]),
    ) -> io::Result<()> {
        self.sequence = self.sequence.wrapping_add(1);
        let mut message = Vec::with_capacity(HEADER + body.len());
        message.extend(((HEADER + body.len()) as u32).to_ne_bytes());
        message.extend(kind.to_ne_bytes());
        message.extend((flags | REQUEST).to_ne_bytes());
        message.extend(self.sequence.to_ne_bytes());
        message.extend(0u32.to_ne_bytes());
        message.extend(body);
        let socket = self.socket.as_raw_fd();
        if unsafe { libc::send(socket, message.as_ptr().cast(), message.len(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        loop {
            let length =
                unsafe { libc::recv(socket, self.part.as_mut_ptr().cast(), self.part.len(), 0) };
            if length < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            let mut rest = &self.part[..length as usize];
            let mut dumping = flags & DUMP != 0;
            while let Some(length) = u32_at(rest, 0).map(|length| length as usize) {
                let (Some(message), Some(kind), Some(sequence)) =
                    (rest.get(HEADER..length), u16_at(rest, 4), u32_at(rest, 8))
                else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                rest = rest.get(align(length)..).unwrap_or_default();
                // Left from a request that timed out.
                if sequence != self.sequence {
                    dumping = true;
                    continue;
                }
                match kind {
                    DONE => return Ok(()),
                    ERROR => {
                        return match u32_at(message, 0).map(|code| code as i32) {
                            Some(0) => Ok(()),
                            Some(code) => Err(io::Error::from_raw_os_error(-code)),
                            None => Err(io::ErrorKind::InvalidData.into()),
                        };
                    }
                    _ => each(message),
                }
            }
            if !dumping {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_are_written_and_read_back() {
        let mut inner = Vec::new();
        put_attribute(&mut inner, 5, &7u32.to_ne_bytes());
        let mut bytes = Vec::new();
        put_attribute(&mut bytes, 1, b"abc");
        put_attribute(&mut bytes, 2 | 0x8000, &inner);
        assert_eq!(attribute(&bytes, 1), Some(b"abc".as_slice()));
        let nested = attribute(&bytes, 2).unwrap();
        assert_eq!(u32_at(attribute(nested, 5).unwrap(), 0), Some(7));
        assert_eq!(attribute(&bytes, 3), None);
        // Cut short in the middle of an attribute.
        assert_eq!(attributes(&bytes[..6]).count(), 0);
    }
}
