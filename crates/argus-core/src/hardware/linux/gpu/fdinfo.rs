//! What each process uses of a GPU, as the kernel's open DRM files tell it
//! (`/proc/<pid>/fdinfo`, "DRM client usage stats"): amdgpu, i915, xe,
//! nouveau and others. Other accounts' processes are read through the
//! privileged helper, when it is installed.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The engines of the model, by the names drivers give theirs.
pub(super) const ENGINES: [&str; 5] = ["3D", "Copy", "Compute", "Video Decode", "Video Encode"];
/// Finding the open DRM files means looking at every open file.
const SCAN_EVERY: Duration = Duration::from_secs(5);
const MAX_INTERVAL_SECS: f64 = 35.;

fn engine(name: &str) -> Option<usize> {
    match name {
        "render" | "gfx" | "rcs" => Some(0),
        "copy" | "dma" | "bcs" => Some(1),
        "compute" | "ccs" => Some(2),
        "video" | "dec" | "vcs" | "jpeg" | "vpe" => Some(3),
        "video-enhance" | "enc" | "enc_1" | "vecs" => Some(4),
        _ => None,
    }
}

/// A process and the number of a file it has open.
type OpenFile = (u32, u32);

/// How the privileged helper reads the processes this account may not. Both
/// answer nothing while it is absent.
pub struct HelperGraphics {
    /// The DRM files the given processes have open, by process and number.
    pub files: fn(&[u32]) -> Vec<OpenFile>,
    /// What `fdinfo` tells of each of these files, by process.
    pub usage: fn(&[OpenFile]) -> Vec<(u32, String)>,
}

static HELPER: OnceLock<HelperGraphics> = OnceLock::new();

/// Installs the privileged readers. Only the first installation counts.
pub fn set_helper_graphics(helper: HelperGraphics) {
    let _ = HELPER.set(helper);
}

#[derive(Debug, Default, PartialEq)]
struct Client {
    address: String,
    id: u64,
    /// Busy time, ns, or cycles with the engine's total.
    engines: [(u64, Option<u64>); ENGINES.len()],
    /// How many of the engine there are.
    capacity: [u64; ENGINES.len()],
    dedicated: u64,
    shared: u64,
}

fn parse(text: &str) -> Option<Client> {
    let mut client = Client {
        capacity: [1; ENGINES.len()],
        ..Default::default()
    };
    let mut identified = false;
    // What is in memory now is better than all that was allocated.
    let mut resident = [None::<u64>; 2];
    let mut total = [0u64; 2];
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        let number = || value.split_whitespace().next()?.parse::<u64>().ok();
        let bytes = || {
            let unit = match value.split_whitespace().nth(1) {
                Some("KiB") => 1 << 10,
                Some("MiB") => 1 << 20,
                _ => 1,
            };
            number().unwrap_or(0).saturating_mul(unit)
        };
        // System memory a driver calls gtt, system, smem or cpu.
        let region = |name: &str| usize::from(!(name.starts_with("vram") || name == "local0"));
        match key {
            "drm-pdev" => client.address = value.to_owned(),
            "drm-client-id" => {
                client.id = number()?;
                identified = true;
            }
            _ => {
                if let Some(name) = key.strip_prefix("drm-engine-capacity-") {
                    if let Some(index) = engine(name) {
                        client.capacity[index] = number().unwrap_or(1).max(1);
                    }
                } else if let Some(name) = key.strip_prefix("drm-engine-") {
                    if let Some(index) = engine(name) {
                        client.engines[index].0 += number().unwrap_or(0);
                    }
                } else if let Some(name) = key.strip_prefix("drm-total-cycles-") {
                    if let Some(index) = engine(name) {
                        client.engines[index].1 = number();
                    }
                } else if let Some(name) = key.strip_prefix("drm-cycles-") {
                    if let Some(index) = engine(name) {
                        client.engines[index].0 = number().unwrap_or(0);
                    }
                } else if let Some(name) = key.strip_prefix("drm-resident-") {
                    *resident[region(name)].get_or_insert(0) += bytes();
                } else if let Some(name) = key.strip_prefix("drm-memory-") {
                    total[region(name)] += bytes();
                }
            }
        }
    }
    client.dedicated = resident[0].unwrap_or(total[0]);
    client.shared = resident[1].unwrap_or(total[1]);
    (identified && !client.address.is_empty()).then_some(client)
}

/// The percentage each engine was used between two readings.
fn usage(before: &Client, now: &Client, secs: f64) -> [f32; ENGINES.len()] {
    std::array::from_fn(|index| {
        let ((from, from_total), (to, to_total)) = (before.engines[index], now.engines[index]);
        let busy = to.saturating_sub(from) as f64;
        let whole = match from_total.zip(to_total) {
            Some((from, to)) => to.saturating_sub(from) as f64,
            None => secs * 1e9,
        } * now.capacity[index] as f64;
        if whole > 0. {
            (busy / whole * 100.).min(100.) as f32
        } else {
            0.
        }
    })
}

pub(super) struct ClientUsage {
    pub pid: u32,
    pub address: String,
    pub engines: [f32; ENGINES.len()],
    pub dedicated: u64,
    pub shared: u64,
}

#[derive(Default)]
pub(super) struct Clients {
    /// Process and file number of each open DRM file.
    files: Vec<(u32, String)>,
    /// The same of the processes only the helper may read.
    foreign: Vec<OpenFile>,
    scanned: Option<Instant>,
    previous: HashMap<(u32, String, u64), Client>,
    previous_at: Option<Instant>,
}

/// The open DRM files, and the processes that may not be looked into.
fn drm_files() -> (Vec<(u32, String)>, Vec<u32>) {
    let mut files = Vec::new();
    let mut denied = Vec::new();
    for process in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|pid| pid.parse().ok())
        else {
            continue;
        };
        let open = match std::fs::read_dir(process.path().join("fd")) {
            Ok(open) => open,
            Err(error) => {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    denied.push(pid);
                }
                continue;
            }
        };
        for file in open.flatten() {
            if std::fs::read_link(file.path()).is_ok_and(|to| to.starts_with("/dev/dri")) {
                files.push((pid, file.file_name().to_string_lossy().into_owned()));
            }
        }
    }
    (files, denied)
}

impl Clients {
    pub fn sample(&mut self, now: Instant) -> Vec<ClientUsage> {
        if self
            .scanned
            .is_none_or(|at| now.duration_since(at) >= SCAN_EVERY)
        {
            let (files, denied) = drm_files();
            self.files = files;
            self.foreign = match HELPER.get() {
                Some(helper) if !denied.is_empty() => (helper.files)(&denied),
                _ => Vec::new(),
            };
            self.scanned = Some(now);
        }
        let secs = self
            .previous_at
            .map(|at| now.duration_since(at).as_secs_f64())
            .filter(|secs| *secs > 0. && *secs <= MAX_INTERVAL_SECS);
        let mut current = HashMap::new();
        let mut out: Vec<ClientUsage> = Vec::new();
        // A client's file can be open more than once, in more than one process.
        let mut seen = HashSet::new();
        let own = self.files.iter().filter_map(|(pid, file)| {
            let text = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{file}")).ok()?;
            Some((*pid, text))
        });
        let foreign = match HELPER.get() {
            Some(helper) if !self.foreign.is_empty() => (helper.usage)(&self.foreign),
            _ => Vec::new(),
        };
        for (pid, text) in own.chain(foreign) {
            let Some(client) = parse(&text) else {
                continue;
            };
            if !seen.insert((client.address.clone(), client.id)) {
                continue;
            }
            let key = (pid, client.address.clone(), client.id);
            let engines = self
                .previous
                .get(&key)
                .zip(secs)
                .map_or([0.; ENGINES.len()], |(before, secs)| {
                    usage(before, &client, secs)
                });
            match out
                .iter_mut()
                .find(|usage| usage.pid == pid && usage.address == client.address)
            {
                Some(whole) => {
                    for (sum, value) in whole.engines.iter_mut().zip(engines) {
                        *sum = (*sum + value).min(100.);
                    }
                    whole.dedicated += client.dedicated;
                    whole.shared += client.shared;
                }
                None => out.push(ClientUsage {
                    pid,
                    address: client.address.clone(),
                    engines,
                    dedicated: client.dedicated,
                    shared: client.shared,
                }),
            }
            current.insert(key, client);
        }
        self.previous = current;
        self.previous_at = Some(now);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMDGPU: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\n\
        drm-client-id:\t42\ndrm-pdev:\t0000:03:00.0\ndrm-memory-vram:\t2048 KiB\n\
        drm-memory-gtt:\t512 KiB\ndrm-engine-gfx:\t1000000000 ns\n\
        drm-engine-enc:\t500 ns\n";

    #[test]
    fn an_amdgpu_client_is_read() {
        let client = parse(AMDGPU).unwrap();
        assert_eq!((client.address.as_str(), client.id), ("0000:03:00.0", 42));
        assert_eq!((client.dedicated, client.shared), (2 << 20, 512 << 10));
        assert_eq!(client.engines[0].0, 1_000_000_000);
        assert_eq!(client.engines[4].0, 500);
    }

    #[test]
    fn use_is_time_over_the_interval_or_cycles_over_all_cycles() {
        let before = parse(AMDGPU).unwrap();
        let now = parse(&AMDGPU.replace("1000000000 ns", "1500000000 ns")).unwrap();
        assert_eq!(usage(&before, &now, 2.)[0], 25.);
        let xe = |busy: u64, all: u64| {
            parse(&format!(
                "drm-client-id: 3\ndrm-pdev: 0000:00:02.0\ndrm-total-cycles-vcs: {all}\n\
                 drm-cycles-vcs: {busy}\ndrm-engine-capacity-vcs: 2\ndrm-resident-gtt: 3 MiB\n\
                 drm-total-gtt: 9 MiB\n"
            ))
            .unwrap()
        };
        let (before, now) = (xe(100, 1000), xe(500, 2000));
        assert_eq!(usage(&before, &now, 1.)[3], 20.);
        assert_eq!((now.dedicated, now.shared), (0, 3 << 20));
    }

    #[test]
    fn an_ordinary_file_is_no_client() {
        assert_eq!(parse("pos:\t0\nflags:\t0100002\nmnt_id:\t15\n"), None);
    }
}
