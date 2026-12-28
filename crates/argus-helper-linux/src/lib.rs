//! The Linux privileged helper's fixed names, shared by the daemon
//! (`argus-helperd`) and the Argus host that talks to it.
//!
//! The daemon runs as root under systemd and answers newline-delimited JSON
//! requests on a Unix socket that only the installing account (and root)
//! may open. It never runs a command or opens a path a request names: the
//! operations are fixed, and their arguments are numbers it checks.
//!
//! Requests and replies (one JSON object per line):
//! - `{"op":"ping"}` -> `{"ok":true,"version":2,"build":"0.10.0"}`
//! - `{"op":"dmi"}` -> `{"ok":true,"hex":"..."}`: the SMBIOS structure table
//!   from `/sys/firmware/dmi/tables/DMI`, which only root may read. The
//!   host parses it; the daemon only copies the bytes.
//! - `{"op":"proc","pids":[u32...]}` ->
//!   `{"ok":true,"rows":[{"pid":u32,"exe":"/usr/bin/x","io":"rchar: ..."}...]}`:
//!   the `exe` link and the `/proc/<pid>/io` file, which the kernel refuses
//!   for other users' processes. Unreadable pids are left out.
//! - `{"op":"sockets","inodes":[u64...]}` -> `{"ok":true,"owners":[[inode,pid]...]}`:
//!   the first process that has each of these sockets open, which the kernel
//!   tells only of an account's own processes.
//! - `{"op":"energy"}` -> `{"ok":true,"micros":u64,"zones":[{"zone":"intel-rapl:0",
//!   "name":"package-0","millijoules":u64,"range":u64}...]}`: the processor's
//!   energy counters, at which value they start over, and when they were read.
//!   They are read at most every half a second.
//! - `{"op":"signal","pid":u32,"start":u64,"signal":i32}` and
//!   `{"op":"nice","pid":u32,"start":u64,"nice":i32}` -> `{"ok":true}`, or
//!   `{"ok":false,"errno":i32}` / `{"ok":false,"error":"refused"|"stale"|"invalid"}`.
//!   `start` is the process's start time in clock ticks (`/proc/<pid>/stat`
//!   field 22), compared while the process is held by a pidfd, so a reused pid
//!   is never touched. The signal is one of
//!   SIGTERM, SIGKILL, SIGSTOP and SIGCONT; nice is -20..=19. Pid 1, kernel
//!   threads and the daemon itself are refused.

/// The socket the daemon listens on (systemd creates its directory).
pub const SOCKET_PATH: &str = "/run/argus-helper/helper.sock";
/// The systemd unit.
pub const UNIT_NAME: &str = "argus-helper.service";
pub const UNIT_PATH: &str = "/etc/systemd/system/argus-helper.service";
/// Where `install` copies the daemon, so the service never runs a binary
/// in a user's home.
pub const INSTALL_BIN: &str = "/usr/local/libexec/argus-helperd";
/// The account allowed to connect: `allowed_uid=<uid>` lines.
pub const CONFIG_PATH: &str = "/etc/argus-helper.conf";
/// The daemon's file name next to the Argus executable.
pub const BINARY_NAME: &str = "argus-helperd";
pub const PROTOCOL_VERSION: u64 = 2;
/// The longest request line the daemon reads.
pub const MAX_REQUEST: usize = 1 << 20;
/// The most pids one `proc` request may name.
pub const MAX_PIDS: usize = 65_536;
/// The most sockets one `sockets` request may name.
pub const MAX_INODES: usize = 65_536;
