//! What other users' processes have open: who uses a file, and the graphics
//! files that tell how much of a GPU each uses.
//!
//! A path in a request is only compared with the names the kernel gives; it
//! is never opened, looked up or followed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use argus_helper_linux::{MAX_HOLDERS, MAX_INSPECTED, MAX_PATHS};
use serde_json::{Value, json};

use crate::processes::stat_of;
use crate::reply::{errno_failure, failure};

/// How long a search may take. The client waits a little longer.
const BUDGET: Duration = Duration::from_secs(2);

fn pids(values: &[Value]) -> impl Iterator<Item = u32> {
    values
        .iter()
        .filter_map(Value::as_u64)
        .filter_map(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
}

/// The numbers of the files a process has open, and what each leads to. None
/// when the process is gone or may not be read.
fn open_files(pid: u32) -> Option<impl Iterator<Item = (u32, PathBuf)>> {
    let files = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(files.flatten().filter_map(|file| {
        let number = file.file_name().to_str()?.parse().ok()?;
        Some((number, std::fs::read_link(file.path()).ok()?))
    }))
}

/// The processes that have one of `paths`, or anything below it, open.
pub fn holders(processes: &[Value], paths: &[Value]) -> Value {
    let wanted: Option<Vec<&Path>> = paths
        .iter()
        .map(|path| {
            path.as_str()
                .map(Path::new)
                .filter(|path| path.is_absolute())
        })
        .collect();
    let Some(wanted) = wanted.filter(|paths| !paths.is_empty() && paths.len() <= MAX_PATHS) else {
        return failure("invalid");
    };
    let start = Instant::now();
    let mut rows = Vec::new();
    let (mut checked, mut denied, mut truncated) = (0u64, 0u64, false);
    for pid in pids(processes) {
        if start.elapsed() > BUDGET || rows.len() >= MAX_HOLDERS {
            truncated = true;
            break;
        }
        let Some(files) = open_files(pid) else {
            denied += u64::from(Path::new(&format!("/proc/{pid}")).exists());
            continue;
        };
        let mut first = None;
        let mut count = 0u64;
        for (_, link) in files {
            checked += 1;
            let text = link.to_string_lossy();
            let name = text.strip_suffix(" (deleted)").unwrap_or(&text);
            if wanted.iter().any(|path| Path::new(name).starts_with(path)) {
                count += 1;
                first.get_or_insert_with(|| name.to_owned());
            }
        }
        if let Some(path) = first {
            rows.push(json!({ "pid": pid, "path": path, "count": count }));
        }
    }
    json!({
        "ok": true,
        "rows": rows,
        "checked": checked,
        "denied": denied,
        "truncated": truncated,
    })
}

/// The graphics files the processes have open, by process and number.
pub fn graphics(processes: &[Value]) -> Value {
    let start = Instant::now();
    let mut files = Vec::new();
    for pid in pids(processes) {
        if start.elapsed() > BUDGET {
            break;
        }
        for (number, link) in open_files(pid).into_iter().flatten() {
            if link.starts_with("/dev/dri") {
                files.push(json!([pid, number]));
            }
        }
    }
    json!({ "ok": true, "files": files })
}

/// The lines about the GPU from `fdinfo`, and nothing of any other file.
fn usage_lines(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("drm-"))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// What the kernel tells of the use made of the GPU through these files.
pub fn graphics_usage(files: &[Value]) -> Value {
    let rows: Vec<Value> = files
        .iter()
        .filter_map(|file| {
            let (pid, number) = serde_json::from_value::<(u32, u32)>(file.clone()).ok()?;
            let text = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{number}")).ok()?;
            Some(json!([pid, usage_lines(&text)?]))
        })
        .collect();
    json!({ "ok": true, "rows": rows })
}

/// How a file was opened, from the octal `flags` of its `fdinfo`.
fn access(info: &str) -> Option<i32> {
    let flags = info.lines().find_map(|line| line.strip_prefix("flags:"))?;
    Some(i32::from_str_radix(flags.trim(), 8).ok()? & libc::O_ACCMODE)
}

fn descriptors(pid: u32) -> std::io::Result<Value> {
    let mut files = Vec::new();
    let mut truncated = false;
    for file in std::fs::read_dir(format!("/proc/{pid}/fd"))?.flatten() {
        let number = file.file_name().to_str().and_then(|n| n.parse().ok());
        // Closed meanwhile.
        let (Some(number), Ok(link)) = (number, std::fs::read_link(file.path())) else {
            continue;
        };
        if files.len() == MAX_INSPECTED {
            truncated = true;
            break;
        }
        let number: u32 = number;
        let info = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{number}"));
        let access = info.ok().and_then(|info| access(&info));
        files.push(json!([number, link.to_string_lossy(), access]));
    }
    Ok(json!({ "ok": true, "files": files, "truncated": truncated }))
}

/// The lines of `maps` that name a file.
fn mapped_files(maps: &str) -> String {
    maps.lines()
        .filter(|line| {
            let path = line.split_whitespace().nth(5);
            path.is_some_and(|path| path.starts_with('/'))
        })
        .take(MAX_INSPECTED)
        .collect::<Vec<_>>()
        .join("\n")
}

/// What the process that started at `start` has open or loaded: names, and
/// nothing of what the files or its memory hold.
pub fn inspect(pid: i64, start: i64, what: &str) -> Value {
    let Some(id) = u32::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return failure("invalid");
    };
    let same = || stat_of(pid).is_some_and(|(actual, _)| i64::try_from(actual) == Ok(start));
    if !matches!(what, "descriptors" | "modules") {
        return failure("invalid");
    }
    if !same() {
        return failure("stale");
    }
    let read = if what == "descriptors" {
        descriptors(id)
    } else {
        // A path may hold any bytes.
        std::fs::read(format!("/proc/{pid}/maps")).map(
            |maps| json!({ "ok": true, "maps": mapped_files(&String::from_utf8_lossy(&maps)) }),
        )
    };
    // Its pid may have come to mean another process while it was read.
    if !same() {
        return failure("stale");
    }
    read.unwrap_or_else(|error| errno_failure(&error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn a_file_is_found_by_its_name_and_its_folder() {
        let folder = std::env::temp_dir().join(format!("argus-holders-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let folder = folder.canonicalize().unwrap();
        let path = folder.join("held");
        let file = std::fs::File::create(&path).unwrap();
        let me = [json!(std::process::id()), json!(0), json!("x")];
        let ask = |path: &Path| holders(&me, &[json!(path)]);
        for wanted in [&path, &folder] {
            let reply = ask(wanted);
            assert_eq!(reply["rows"][0]["path"], json!(path));
            assert_eq!(reply["rows"][0]["count"], 1);
            assert!(reply["checked"].as_u64().unwrap() > 0);
        }
        // Part of a name is not a folder.
        let part = folder.with_file_name("argus-holders");
        assert_eq!(ask(&part)["rows"], json!([]));
        drop(file);
        assert_eq!(ask(&path)["rows"], json!([]));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_process_is_inspected_while_its_start_time_matches() {
        let me = i64::from(std::process::id());
        let start = i64::try_from(stat_of(me).unwrap().0).unwrap();
        let file = std::fs::File::open("/dev/null").unwrap();
        let reply = inspect(me, start, "descriptors");
        let row = json!([file.as_raw_fd(), "/dev/null", 0]);
        assert!(reply["files"].as_array().unwrap().contains(&row));
        let program = std::env::current_exe().unwrap();
        let maps = inspect(me, start, "modules")["maps"].clone();
        let maps = maps.as_str().unwrap();
        assert!(maps.contains(program.to_str().unwrap()));
        assert!(!maps.contains("[stack]"));
        assert_eq!(inspect(me, start + 1, "modules")["error"], "stale");
        assert_eq!(inspect(0, start, "modules")["error"], "invalid");
    }

    #[test]
    fn only_whole_paths_are_looked_for() {
        for paths in [
            json!([]),
            json!(["relative"]),
            json!(["/tmp", 1]),
            json!(vec!["/tmp"; MAX_PATHS + 1]),
        ] {
            let reply = holders(&[json!(1)], paths.as_array().unwrap());
            assert_eq!(reply["error"], "invalid");
        }
    }

    #[test]
    fn nothing_but_gpu_use_is_told_of_a_file() {
        let text = "pos:\t0\nflags:\t02\ndrm-driver:\tamdgpu\ndrm-client-id:\t4\n";
        assert_eq!(
            usage_lines(text).unwrap(),
            "drm-driver:\tamdgpu\ndrm-client-id:\t4"
        );
        let file = std::fs::File::open("/dev/null").unwrap();
        let reply = graphics_usage(&[json!([std::process::id(), file.as_raw_fd()]), json!("x")]);
        assert_eq!(reply["rows"], json!([]));
        assert_eq!(graphics(&[json!(std::process::id())])["files"], json!([]));
    }
}
