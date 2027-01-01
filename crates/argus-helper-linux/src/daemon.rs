//! The socket, who may use it, and the fixed set of requests.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use argus_helper_linux::{
    BINARY_NAME, CONFIG_PATH, MAX_CORE_WORDS, MAX_FILES, MAX_INODES, MAX_PATHS, MAX_PIDS,
    MAX_REQUEST, PROTOCOL_VERSION, SOCKET_PATH,
};
use serde_json::{Value, json};

use crate::reply::{errno_failure, failure};
use crate::{connections, energy, files, flag, processes};

/// Connections served at once; more wait in the listen queue.
const MAX_CONNECTIONS: usize = 16;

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

pub fn serve(args: &[String]) -> i32 {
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

fn answer(request: &Value) -> Value {
    let number = |key: &str| request.get(key).and_then(Value::as_i64);
    let text = |key: &str| request.get(key).and_then(Value::as_str);
    let list = |key: &str, most: usize| {
        request
            .get(key)
            .and_then(Value::as_array)
            .filter(|values| values.len() <= most)
    };
    match text("op") {
        Some("ping") => json!({
            "ok": true,
            "version": PROTOCOL_VERSION,
            "build": env!("CARGO_PKG_VERSION"),
        }),
        Some("dmi") => dmi(),
        Some("proc") => match list("pids", MAX_PIDS) {
            Some(pids) => processes::read(pids),
            _ => failure("invalid"),
        },
        Some("sockets") => match list("inodes", MAX_INODES) {
            Some(inodes) => processes::socket_owners(inodes),
            _ => failure("invalid"),
        },
        Some("holders") => match (list("pids", MAX_PIDS), list("paths", MAX_PATHS)) {
            (Some(pids), Some(paths)) => files::holders(pids, paths),
            _ => failure("invalid"),
        },
        Some("graphics") => match list("pids", MAX_PIDS) {
            Some(pids) => files::graphics(pids),
            _ => failure("invalid"),
        },
        Some("graphicsUsage") => match list("files", MAX_FILES) {
            Some(files) => files::graphics_usage(files),
            _ => failure("invalid"),
        },
        Some("inspect") => match (number("pid"), number("start"), text("what")) {
            (Some(pid), Some(start), Some(what)) => files::inspect(pid, start, what),
            _ => failure("invalid"),
        },
        Some("closeConnection") => {
            let end = |address: &str, port: &str| {
                let port = number(port).and_then(|port| u16::try_from(port).ok())?;
                Some((text(address)?.parse().ok()?, port))
            };
            match (end("local", "localPort"), end("remote", "remotePort")) {
                (Some(local), Some(remote)) => connections::close(local, remote),
                _ => failure("invalid"),
            }
        }
        Some("energy") => energy::read(),
        Some("signal") => match (number("pid"), number("start"), number("signal")) {
            (Some(pid), Some(start), Some(signal)) => processes::signal(pid, start, signal),
            _ => failure("invalid"),
        },
        Some("nice") => match (number("pid"), number("start"), number("nice")) {
            (Some(pid), Some(start), Some(nice)) => processes::renice(pid, start, nice),
            _ => failure("invalid"),
        },
        Some("ioPriority") => match (number("pid"), number("start"), number("value")) {
            (Some(pid), Some(start), Some(value)) => processes::set_io_priority(pid, start, value),
            _ => failure("invalid"),
        },
        Some("cores") => match (
            number("pid"),
            number("start"),
            list("words", MAX_CORE_WORDS),
        ) {
            (Some(pid), Some(start), Some(words)) => processes::set_cores(pid, start, words),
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
        Err(error) => errno_failure(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_outside_the_fixed_operations_are_refused() {
        for request in [
            json!({"op":"exec","cmd":"id"}),
            json!({"op":"signal","pid":"1","start":0,"signal":9}),
            json!({"op":"nice","pid":2}),
            json!({"op":"proc","pids":vec![1; MAX_PIDS + 1]}),
            json!({"op":"sockets","inodes":"all"}),
            json!({"op":"holders","pids":[1],"paths":"/"}),
            json!({"op":"graphicsUsage","files":vec![1; MAX_FILES + 1]}),
            json!({"op":"ioPriority","pid":2,"start":0}),
            json!({"op":"cores","pid":2,"start":0,"words":1}),
            json!({"op":"inspect","pid":2,"start":0}),
            json!({"op":"inspect","pid":2,"start":0,"what":"environ"}),
            json!({"op":"closeConnection","local":"192.0.2.1","localPort":70000,
                "remote":"192.0.2.2","remotePort":1}),
            json!({"op":"closeConnection","local":"localhost","localPort":1,
                "remote":"192.0.2.2","remotePort":1}),
            json!([]),
        ] {
            assert_eq!(answer(&request)["error"], "invalid");
        }
    }

    #[test]
    fn the_socket_answers_its_own_account_and_nobody_else() {
        let path = std::env::temp_dir().join(format!("argus-helper-{}", std::process::id()));
        let path = path.to_str().unwrap().to_owned();
        let me = unsafe { libc::getuid() };
        let ask = |allowed: u32, socket: String| {
            let args = ["--socket", &socket, "--allow-uid", &allowed.to_string()]
                .map(str::to_owned)
                .to_vec();
            std::thread::spawn(move || serve(&args));
            let stream = (0..200).find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                UnixStream::connect(&socket).ok()
            });
            let mut stream = stream.unwrap();
            let _ = stream.write_all(b"{\"op\":\"ping\"}\n");
            let mut reply = String::new();
            let _ = BufReader::new(stream).read_line(&mut reply);
            let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            std::fs::remove_file(&socket).unwrap();
            reply
        };
        let reply: Value = serde_json::from_str(&ask(me, format!("{path}-a"))).unwrap();
        assert_eq!(reply["version"], PROTOCOL_VERSION);
        if me != 0 {
            assert_eq!(ask(me + 1, format!("{path}-b")), "");
        }
    }
}
