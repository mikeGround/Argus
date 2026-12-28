//! One run of a watched program on Linux, held by its pidfd: a PID used again
//! is never taken for it.
use super::{ProgramIdentity, WatchError};
use crate::identity::{ProcessBirthMs, UnixBirthMs};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

pub(super) struct Instance {
    fd: OwnedFd,
    pid: u32,
}

impl Instance {
    pub(super) fn open(pid: u32, created: UnixBirthMs) -> Result<Self, WatchError> {
        let number = libc::pid_t::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or(WatchError::Identity)?;
        // SAFETY: takes plain numbers; the descriptor returned is ours.
        let fd = unsafe {
            let fd = libc::syscall(libc::SYS_pidfd_open, number, 0);
            if fd < 0 {
                return Err(match std::io::Error::last_os_error().raw_os_error() {
                    // Kernels before 5.3.
                    Some(libc::ENOSYS) => WatchError::UnsupportedPlatform,
                    _ => WatchError::Identity,
                });
            }
            OwnedFd::from_raw_fd(fd as libc::c_int)
        };
        let instance = Self { fd, pid };
        // Read once the descriptor is held: this run or none from here on.
        let birth = crate::collector::linux::birth_ms_of(pid).map(ProcessBirthMs::from_raw);
        if birth != Some(ProcessBirthMs::from(created)) || instance.has_exited() != Some(false) {
            return Err(WatchError::Identity);
        }
        Ok(instance)
    }

    pub(super) fn program(&self) -> Result<ProgramIdentity, WatchError> {
        let path = std::fs::read_link(format!("/proc/{}/exe", self.pid)).map_err(|error| {
            match error.kind() {
                std::io::ErrorKind::PermissionDenied => WatchError::Access,
                _ => WatchError::Identity,
            }
        })?;
        let path = path.to_str().ok_or(WatchError::Identity)?;
        // An update replaced the file under the running program.
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        let identity = ProgramIdentity {
            native_path: path.to_owned(),
            display_path: path.to_owned(),
        };
        if !identity.valid() || self.has_exited() != Some(false) {
            return Err(WatchError::Identity);
        }
        Ok(identity)
    }

    pub(super) fn has_exited(&self) -> Option<bool> {
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one entry, which lives through the call.
        match unsafe { libc::poll(&mut poll, 1, 0) } {
            0 => Some(false),
            1 if poll.revents & libc::POLLIN != 0 => Some(true),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn a_run_is_told_from_its_end_and_from_another() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // The new process runs the test's own program until it becomes sleep.
        let own = std::env::current_exe().unwrap();
        let link = format!("/proc/{}/exe", child.id());
        while std::fs::read_link(&link).is_ok_and(|path| path == own) {
            std::thread::yield_now();
        }
        let raw = crate::collector::linux::birth_ms_of(child.id()).unwrap();
        let birth = UnixBirthMs::try_from(raw).unwrap();
        let run = Instance::open(child.id(), birth).ok().unwrap();
        assert!(run.program().unwrap().native_path.starts_with('/'));
        let later = UnixBirthMs::try_from(raw + 1000).unwrap();
        assert!(matches!(
            Instance::open(child.id(), later),
            Err(WatchError::Identity)
        ));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(run.has_exited(), Some(true));
        assert!(run.program().is_err());
        assert!(Instance::open(child.id(), birth).is_err());
    }
}
