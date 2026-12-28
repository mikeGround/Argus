//! The end of the session, and `kill`: Argus is asked with a signal and exits
//! as it does by itself, with its settings and history saved.

use std::io::Read as _;
use std::os::fd::{AsRawFd as _, IntoRawFd as _};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering};

/// The end a signal is told through; -1 until there is one.
static TOLD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn tell(_signal: libc::c_int) {
    let end = TOLD.load(Ordering::Relaxed);
    // SAFETY: `send` may be called in a signal handler, and the byte lives
    // through the call. A full buffer means Argus was told already.
    unsafe {
        let kept = *libc::__errno_location();
        libc::send(end, [1u8].as_ptr().cast(), 1, libc::MSG_DONTWAIT);
        *libc::__errno_location() = kept;
    }
}

/// Calls `ended` once, on a thread of its own, at the first signal that asks
/// Argus to end. A second one ends it at once.
pub(crate) fn on_end(ended: impl FnOnce() + Send + 'static) {
    let Ok((mut heard, told)) = UnixStream::pair() else {
        return;
    };
    debug_assert!(told.as_raw_fd() >= 0);
    TOLD.store(told.into_raw_fd(), Ordering::Relaxed);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the structure is filled in before it is passed, and the
        // handler does only what one may.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = tell as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    let _ = std::thread::Builder::new()
        .name("argus-signals".into())
        .spawn(move || {
            if heard.read_exact(&mut [0]).is_ok() {
                ended();
            }
        });
}
