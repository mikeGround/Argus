//! Keeps optional rendering allocations within the memory there is.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What the system can still give without swapping, asked at most ten times a
/// second.
pub(crate) fn available_memory() -> usize {
    static LAST: Mutex<Option<(Instant, usize)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if let Some((at, bytes)) = *last
        && at.elapsed() < Duration::from_millis(100)
    {
        return bytes;
    }
    let bytes = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| available(&text))
        .unwrap_or(usize::MAX);
    *last = Some((Instant::now(), bytes));
    bytes
}

fn available(meminfo: &str) -> Option<usize> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: usize = line.split_whitespace().next()?.parse().ok()?;
    kib.checked_mul(1024)
}

/// Hands memory the program has freed back to the system.
pub(crate) fn decommit_unused_heaps() {
    // glibc alone keeps freed memory and offers this.
    #[cfg(target_env = "gnu")]
    // SAFETY: the call may be made from any thread at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

pub(crate) fn release_process_memory() {
    decommit_unused_heaps();
}

pub(crate) fn reduced(headroom: usize, was_reduced: bool) -> bool {
    headroom < if was_reduced { 64 << 20 } else { 32 << 20 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_available_memory_is_read_in_bytes() {
        let text = "MemTotal:       32000000 kB\nMemAvailable:   16000000 kB\n";
        assert_eq!(super::available(text), Some(16_000_000 * 1024));
        assert_eq!(super::available("MemTotal: 1 kB\n"), None);
    }
}
