//! `argus-helperd`: the Linux privileged helper for Argus.
//!
//! `argus-helperd serve` is the daemon systemd runs as root (see the crate
//! documentation for the protocol). `install`, `uninstall` and `start` set
//! the service up; Argus runs them through `pkexec`, so an administrator
//! approves each one in the desktop's own authentication dialog.

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::main());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("argus-helperd runs only on Linux");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use argus_helper_linux::{
        BINARY_NAME, CONFIG_PATH, INSTALL_BIN, MAX_PIDS, MAX_REQUEST, PROTOCOL_VERSION,
        SOCKET_PATH, UNIT_NAME, UNIT_PATH,
    };
    use serde_json::{Value, json};

    /// Connections served at once; more wait in the listen queue.
    const MAX_CONNECTIONS: usize = 16;
    /// `PF_KTHREAD` in `/proc/<pid>/stat` field 9.
    const PF_KTHREAD: u64 = 0x0020_0000;

    pub fn main() -> i32 {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let rest = args.get(1..).unwrap_or_default();
        match args.first().map(String::as_str) {
            Some("serve") => serve(rest),
            Some("install") => install(rest),
            Some("uninstall") => uninstall(),
            Some("start") => run("systemctl", &["start", UNIT_NAME]),
            Some("version") => {
                println!("{} {}", env!("CARGO_PKG_VERSION"), PROTOCOL_VERSION);
                0
            }
            _ => {
                eprintln!(
                    "usage: {BINARY_NAME} serve [--socket PATH] [--allow-uid UID]\n       \
                     {BINARY_NAME} install [--uid UID] | uninstall | start | version"
                );
                2
            }
        }
    }

    fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|at| args.get(at + 1))
            .map(String::as_str)
    }

    // -- daemon -------------------------------------------------------------

    fn allowed_uids(args: &[String]) -> Vec<u32> {
        if let Some(uid) = flag(args, "--allow-uid").and_then(|uid| uid.parse().ok()) {
            return vec![uid];
        }
        std::fs::read_to_string(CONFIG_PATH)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().strip_prefix("allowed_uid="))
            .filter_map(|uid| uid.trim().parse().ok())
            .collect()
    }

    fn serve(args: &[String]) -> i32 {
        let socket = flag(args, "--socket").unwrap_or(SOCKET_PATH).to_owned();
        let allowed = Arc::new(allowed_uids(args));
        if allowed.is_empty() {
            eprintln!("no allowed_uid in {CONFIG_PATH}; refusing to serve");
            return 1;
        }
        let _ = std::fs::remove_file(&socket);
        let listener = match UnixListener::bind(&socket) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("cannot listen on {socket}: {error}");
                return 1;
            }
        };
        // Only the allowed account opens the socket: the kernel checks the
        // file mode before the peer check below runs.
        let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
        if unsafe { libc::geteuid() } == 0 && allowed.len() == 1 {
            let path = std::ffi::CString::new(socket.as_str()).unwrap_or_default();
            unsafe { libc::chown(path.as_ptr(), allowed[0], u32::MAX) };
        }
        eprintln!(
            "{BINARY_NAME} {} listening on {socket}; allowed uids {:?}",
            env!("CARGO_PKG_VERSION"),
            allowed
        );
        let active = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let Some(uid) = peer_uid(&stream) else {
                continue;
            };
            if uid != 0 && !allowed.contains(&uid) {
                eprintln!("refused a connection from uid {uid}");
                continue;
            }
            if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                active.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let active = active.clone();
            std::thread::spawn(move || {
                connection(stream);
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
        0
    }

    fn peer_uid(stream: &UnixStream) -> Option<u32> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        (rc == 0).then_some(cred.uid)
    }

    fn connection(stream: UnixStream) {
        let Ok(mut writer) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader
                .by_ref()
                .take(MAX_REQUEST as u64 + 1)
                .read_line(&mut line)
            {
                Ok(0) | Err(_) => return,
                Ok(_) if line.len() > MAX_REQUEST || !line.ends_with('\n') => return,
                Ok(_) => {}
            }
            let reply = match serde_json::from_str::<Value>(&line) {
                Ok(request) => answer(&request),
                Err(_) => failure("invalid"),
            };
            let mut text = reply.to_string();
            text.push('\n');
            if writer.write_all(text.as_bytes()).is_err() {
                return;
            }
        }
    }

    fn failure(reason: &str) -> Value {
        json!({ "ok": false, "error": reason })
    }

    fn errno_failure() -> Value {
        json!({ "ok": false, "errno": std::io::Error::last_os_error().raw_os_error().unwrap_or(0) })
    }

    fn answer(request: &Value) -> Value {
        let number = |key: &str| request.get(key).and_then(Value::as_i64);
        match request.get("op").and_then(Value::as_str) {
            Some("ping") => json!({
                "ok": true,
                "version": PROTOCOL_VERSION,
                "build": env!("CARGO_PKG_VERSION"),
            }),
            Some("dmi") => dmi(),
            Some("proc") => match request.get("pids").and_then(Value::as_array) {
                Some(pids) if pids.len() <= MAX_PIDS => processes(pids),
                _ => failure("invalid"),
            },
            Some("signal") => match (number("pid"), number("start"), number("signal")) {
                (Some(pid), Some(start), Some(signal)) => signal_process(pid, start, signal),
                _ => failure("invalid"),
            },
            Some("nice") => match (number("pid"), number("start"), number("nice")) {
                (Some(pid), Some(start), Some(nice)) => renice(pid, start, nice),
                _ => failure("invalid"),
            },
            _ => failure("invalid"),
        }
    }

    fn dmi() -> Value {
        let mut table = Vec::new();
        let read = std::fs::File::open("/sys/firmware/dmi/tables/DMI")
            .and_then(|file| file.take(MAX_REQUEST as u64).read_to_end(&mut table));
        match read {
            Ok(_) => {
                let hex: String = table.iter().map(|byte| format!("{byte:02x}")).collect();
                json!({ "ok": true, "hex": hex })
            }
            Err(error) => json!({ "ok": false, "errno": error.raw_os_error().unwrap_or(0) }),
        }
    }

    fn processes(pids: &[Value]) -> Value {
        let rows: Vec<Value> = pids
            .iter()
            .filter_map(Value::as_u64)
            .filter(|pid| *pid > 0 && *pid <= u64::from(u32::MAX))
            .filter_map(|pid| {
                let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
                    .ok()
                    .map(|path| path.to_string_lossy().into_owned());
                let io = std::fs::read_to_string(format!("/proc/{pid}/io")).ok();
                if exe.is_none() && io.is_none() {
                    return None;
                }
                let field = |name: &str| {
                    io.as_deref()?
                        .lines()
                        .find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
                };
                Some(json!({
                    "pid": pid,
                    "exe": exe,
                    "read": field("read_bytes:"),
                    "write": field("write_bytes:"),
                }))
            })
            .collect();
        json!({ "ok": true, "rows": rows })
    }

    /// `(start ticks, flags)` from `/proc/<pid>/stat`.
    fn stat_of(pid: i64) -> Option<(u64, u64)> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name may hold spaces and parentheses: fields start
        // after the last ')'. Field 3 (state) is the first after it.
        let rest = &text[text.rfind(')')? + 1..];
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let flags = fields.get(9 - 3)?.parse().ok()?;
        let start = fields.get(22 - 3)?.parse().ok()?;
        Some((start, flags))
    }

    /// Whether `pid` may be acted on: not pid 1, not this daemon, not a
    /// kernel thread, and still the instance that started at `start`.
    fn target(pid: i64, start: i64) -> Result<libc::pid_t, Value> {
        if pid <= 1 || pid > i64::from(i32::MAX) || pid == i64::from(std::process::id()) {
            return Err(failure("refused"));
        }
        let Some((actual, flags)) = stat_of(pid) else {
            return Err(failure("stale"));
        };
        if flags & PF_KTHREAD != 0 {
            return Err(failure("refused"));
        }
        if i64::try_from(actual).ok() != Some(start) {
            return Err(failure("stale"));
        }
        Ok(pid as libc::pid_t)
    }

    fn signal_process(pid: i64, start: i64, signal: i64) -> Value {
        let signal = match signal {
            15 => libc::SIGTERM,
            9 => libc::SIGKILL,
            19 => libc::SIGSTOP,
            18 => libc::SIGCONT,
            _ => return failure("refused"),
        };
        match target(pid, start) {
            Ok(pid) if unsafe { libc::kill(pid, signal) } == 0 => json!({ "ok": true }),
            Ok(_) => errno_failure(),
            Err(reply) => reply,
        }
    }

    fn renice(pid: i64, start: i64, nice: i64) -> Value {
        if !(-20..=19).contains(&nice) {
            return failure("refused");
        }
        match target(pid, start) {
            Ok(pid) => {
                let rc = unsafe {
                    libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, nice as libc::c_int)
                };
                if rc == 0 {
                    json!({ "ok": true })
                } else {
                    errno_failure()
                }
            }
            Err(reply) => reply,
        }
    }

    // -- setup (run as root through pkexec) -----------------------------------

    fn unit_text() -> String {
        format!(
            "# Written by Argus; `{BINARY_NAME} uninstall` removes it.\n\
             [Unit]\n\
             Description=Argus privileged helper\n\
             Documentation=https://github.com/Ray-lea/Argus\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExecStart={INSTALL_BIN} serve\n\
             Restart=on-failure\n\
             RestartSec=2\n\
             RuntimeDirectory=argus-helper\n\
             RuntimeDirectoryMode=0755\n\
             CapabilityBoundingSet=CAP_KILL CAP_SYS_NICE CAP_SYS_PTRACE CAP_DAC_READ_SEARCH CAP_CHOWN\n\
             NoNewPrivileges=yes\n\
             ProtectSystem=strict\n\
             ProtectHome=read-only\n\
             PrivateTmp=yes\n\
             PrivateDevices=yes\n\
             ProtectKernelModules=yes\n\
             ProtectControlGroups=yes\n\
             RestrictAddressFamilies=AF_UNIX\n\
             RestrictRealtime=yes\n\
             LockPersonality=yes\n\
             MemoryDenyWriteExecute=yes\n\
             SystemCallArchitectures=native\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n"
        )
    }

    fn run(program: &str, args: &[&str]) -> i32 {
        match std::process::Command::new(program).args(args).status() {
            Ok(status) => status.code().unwrap_or(1),
            Err(error) => {
                eprintln!("{program}: {error}");
                1
            }
        }
    }

    fn require_root() -> bool {
        let root = unsafe { libc::geteuid() } == 0;
        if !root {
            eprintln!("{BINARY_NAME}: this command needs root (run it through pkexec)");
        }
        root
    }

    /// Writes `text` to `path` through a temporary file in the same folder,
    /// so a reader never sees half a file.
    fn write_file(path: &str, bytes: &[u8], mode: u32) -> std::io::Result<()> {
        let temporary = format!("{path}.argus-new");
        std::fs::write(&temporary, bytes)?;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&temporary, path)
    }

    fn install(args: &[String]) -> i32 {
        if !require_root() {
            return 1;
        }
        // pkexec names the account that asked; `--uid` is for a manual
        // install from a root shell.
        let uid = std::env::var("PKEXEC_UID")
            .ok()
            .or_else(|| flag(args, "--uid").map(str::to_owned))
            .and_then(|uid| uid.trim().parse::<u32>().ok());
        let Some(uid) = uid else {
            eprintln!("{BINARY_NAME}: no account to allow (run through pkexec, or pass --uid)");
            return 2;
        };
        let source = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                eprintln!("cannot find this program: {error}");
                return 1;
            }
        };
        let steps = || -> std::io::Result<()> {
            if let Some(folder) = Path::new(INSTALL_BIN).parent() {
                std::fs::create_dir_all(folder)?;
            }
            if source != Path::new(INSTALL_BIN) {
                write_file(INSTALL_BIN, &std::fs::read(&source)?, 0o755)?;
            }
            write_file(
                CONFIG_PATH,
                format!("allowed_uid={uid}\n").as_bytes(),
                0o644,
            )?;
            write_file(UNIT_PATH, unit_text().as_bytes(), 0o644)
        };
        if let Err(error) = steps() {
            eprintln!("{BINARY_NAME}: install failed: {error}");
            return 1;
        }
        let reload = run("systemctl", &["daemon-reload"]);
        if reload != 0 {
            return reload;
        }
        let enable = run("systemctl", &["enable", UNIT_NAME]);
        if enable != 0 {
            return enable;
        }
        // A restart also replaces a running older daemon.
        run("systemctl", &["restart", UNIT_NAME])
    }

    fn uninstall() -> i32 {
        if !require_root() {
            return 1;
        }
        let _ = run("systemctl", &["disable", "--now", UNIT_NAME]);
        for path in [UNIT_PATH, INSTALL_BIN, CONFIG_PATH, SOCKET_PATH] {
            if let Err(error) = std::fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cannot remove {path}: {error}");
            }
        }
        run("systemctl", &["daemon-reload"])
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn requests_outside_the_fixed_operations_are_refused() {
            assert_eq!(answer(&json!({"op":"exec","cmd":"id"}))["error"], "invalid");
            assert_eq!(
                answer(&json!({"op":"signal","pid":1,"start":0,"signal":9}))["error"],
                "refused"
            );
            let me = std::process::id();
            assert_eq!(
                answer(&json!({"op":"signal","pid":me,"start":0,"signal":9}))["error"],
                "refused"
            );
            assert_eq!(
                answer(&json!({"op":"signal","pid":2,"start":0,"signal":1}))["error"],
                "refused"
            );
            assert_eq!(
                answer(&json!({"op":"nice","pid":2,"start":0,"nice":-21}))["error"],
                "refused"
            );
        }

        #[test]
        fn a_process_is_only_touched_while_its_start_time_matches() {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let pid = child.id();
            let (start, _) = stat_of(i64::from(pid)).unwrap();
            let wrong = json!({"op":"signal","pid":pid,"start":start + 1,"signal":15});
            assert_eq!(answer(&wrong)["error"], "stale");
            let right = json!({"op":"signal","pid":pid,"start":start,"signal":15});
            assert_eq!(answer(&right)["ok"], true);
            let _ = child.wait();
        }

        #[test]
        fn kernel_threads_are_refused() {
            // kthreadd is pid 2 on every Linux system.
            let (start, flags) = stat_of(2).unwrap();
            assert_ne!(flags & PF_KTHREAD, 0);
            let request = json!({"op":"signal","pid":2,"start":start,"signal":15});
            assert_eq!(answer(&request)["error"], "refused");
        }
    }
}
