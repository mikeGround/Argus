//! What the collector samples on Linux, from `/proc` and `/sys`. Only what
//! they report is filled in; everything else keeps its unknown default.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::gpu_process::{GpuAdapters, ProcessGpu};
use crate::hardware::Hardware;
use crate::hardware::linux::gpu::{GpuReader, GpuReading};
use crate::sessions::LogonSession;
use crate::system::{CompressionStore, MemoryLists, PageFileUsage, SystemStats};

use super::{GpuSource, HardwareSource, SystemSource};

mod network;
mod pressure;
mod processes;
pub(crate) use network::NetworkSource;
pub use processes::{HelperProcess, HelperProcessFn, LinuxProcessSource, set_helper_process_fn};

fn logical_cpus() -> u32 {
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if n > 0 {
        return n as u32;
    }
    cpu_ticks().map_or(1, |ticks| (ticks.len().max(1)) as u32)
}

/// Per-CPU tick counts `[user, system, idle, nice]` from the `cpuN`
/// lines of `/proc/stat` (guest time folds into its host field,
/// iowait into idle, irq/softirq/steal into system).
fn cpu_ticks() -> Option<Vec<[u64; 4]>> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let mut out = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else { continue };
        if !name.starts_with("cpu") || name.len() == 3 {
            continue;
        }
        let mut ticks = [0u64; 10];
        for (i, tok) in fields.enumerate().take(10) {
            ticks[i] = tok.parse().unwrap_or(0);
        }
        out.push([
            ticks[0] + ticks[8],
            ticks[2] + ticks[5] + ticks[6] + ticks[7],
            ticks[3] + ticks[4],
            ticks[1] + ticks[9],
        ]);
    }
    (!out.is_empty()).then_some(out)
}

fn meminfo() -> HashMap<String, u64> {
    let mut out = HashMap::new();
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some((key, rest)) = line.split_once(':')
                && let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
            {
                out.insert(key.trim().to_owned(), kb * 1024);
            }
        }
    }
    out
}

fn uptime_ms() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| {
            text.split_whitespace()
                .next()
                .and_then(|first| first.parse::<f64>().ok())
        })
        .map_or(0, |secs| (secs * 1000.0) as u64)
}

/// The files the whole system has open.
fn open_files() -> Option<u32> {
    let text = std::fs::read_to_string("/proc/sys/fs/file-nr").ok()?;
    text.split_whitespace().next()?.parse().ok()
}

fn memory(mem: &HashMap<String, u64>, stats: &mut SystemStats) {
    let of = |key: &str| mem.get(key).copied().unwrap_or(0);
    stats.mem_total = of("MemTotal");
    stats.mem_available = of("MemAvailable").min(stats.mem_total);
    stats.mem_used = stats.mem_total - stats.mem_available;
    // Shared memory counts as cached, but no memory can be had from it.
    stats.cached = (of("Cached") + of("Buffers") + of("SReclaimable")).saturating_sub(of("Shmem"));
    // What programs were promised, against what there is to keep it: Linux
    // promises more than that by default.
    stats.commit_used = of("Committed_AS");
    stats.commit_limit = stats.mem_total + of("SwapTotal");
    let free = of("MemFree").min(stats.mem_available);
    stats.memory_lists = Some(MemoryLists {
        modified: (of("Dirty") + of("Writeback")).min(stats.mem_used),
        standby: stats.mem_available - free,
        free,
    });
    let swap = of("SwapTotal");
    stats.page_file = (swap > 0).then(|| PageFileUsage {
        size: swap,
        in_use: swap.saturating_sub(of("SwapFree")),
        peak: 0,
    });
}

/// Pages kept compressed in memory instead of being swapped out: zswap, or
/// swap on a zram device.
fn compression(mem: &HashMap<String, u64>) -> Option<CompressionStore> {
    let of = |key: &str| mem.get(key).copied().unwrap_or(0);
    let (mut stored, mut resident) = (of("Zswapped"), of("Zswap"));
    for device in std::fs::read_dir("/sys/block")
        .into_iter()
        .flatten()
        .flatten()
    {
        if !device.file_name().to_string_lossy().starts_with("zram") {
            continue;
        }
        // orig_data_size compr_data_size mem_used_total ...
        let text = std::fs::read_to_string(device.path().join("mm_stat")).unwrap_or_default();
        let mut fields = text
            .split_whitespace()
            .map(|field| field.parse().unwrap_or(0));
        stored += fields.next().unwrap_or(0);
        resident += fields.nth(1).unwrap_or(0);
    }
    (stored > 0).then_some(CompressionStore {
        pid: 0,
        working_set: resident,
        data: stored,
        compressed: resident,
    })
}

pub struct LinuxSystemSource {
    logical: u32,
    previous: Option<Vec<[u64; 4]>>,
    precise_idle_fraction: Option<f64>,
    /// Last complete CPU totals, kept across an incomplete tick
    /// interval instead of resetting the totals to 0.
    prev_cpu: f32,
    prev_cpu_kernel: f32,
    compression: Option<CompressionStore>,
    pressure: pressure::PressureReader,
}

impl LinuxSystemSource {
    pub fn new() -> Self {
        let logical = logical_cpus();
        let previous = cpu_ticks();
        Self {
            logical,
            previous,
            precise_idle_fraction: None,
            prev_cpu: 0.,
            prev_cpu_kernel: 0.,
            compression: None,
            pressure: Default::default(),
        }
    }
}

impl Default for LinuxSystemSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemSource for LinuxSystemSource {
    fn sample(&mut self) -> SystemStats {
        let mem = meminfo();
        let mut stats = SystemStats {
            logical_cpus: self.logical,
            uptime_ms: uptime_ms(),
            handle_count: open_files().unwrap_or(0),
            pressure: self.pressure.sample(),
            ..Default::default()
        };
        memory(&mem, &mut stats);
        self.compression = compression(&mem);
        self.precise_idle_fraction = None;

        let now = cpu_ticks();
        match (&self.previous, &now) {
            (Some(prev), Some(cur)) if prev.len() == cur.len() && !cur.is_empty() => {
                let mut idle_total = 0u64;
                let mut system_total = 0u64;
                let mut total = 0u64;
                let mut complete = true;
                for (p, c) in prev.iter().zip(cur.iter()) {
                    let delta: [u64; 4] = std::array::from_fn(|i| c[i].wrapping_sub(p[i]));
                    let t: u64 = delta.iter().sum();
                    if t == 0 {
                        complete = false;
                        stats.cores.push(None);
                        stats.core_kernel.push(None);
                        continue;
                    }
                    let usage = ((t - delta[2]) as f64 / t as f64 * 100.) as f32;
                    let kernel = ((delta[1] as f64 / t as f64 * 100.) as f32).min(usage);
                    stats.cores.push(Some(usage));
                    stats.core_kernel.push(Some(kernel));
                    idle_total += delta[2];
                    system_total += delta[1];
                    total += t;
                }
                if complete && total > 0 {
                    stats.cpu = ((total - idle_total) as f64 / total as f64 * 100.) as f32;
                    stats.cpu_kernel =
                        ((system_total as f64 / total as f64 * 100.) as f32).min(stats.cpu);
                    self.prev_cpu = stats.cpu;
                    self.prev_cpu_kernel = stats.cpu_kernel;
                    self.precise_idle_fraction =
                        Some((idle_total as f64 / total as f64).clamp(0., 1.));
                } else {
                    stats.cpu = self.prev_cpu;
                    stats.cpu_kernel = self.prev_cpu_kernel;
                }
            }
            _ => {
                stats.cpu = self.prev_cpu;
                stats.cpu_kernel = self.prev_cpu_kernel;
                let n = now.as_ref().map_or(self.logical as usize, Vec::len);
                stats.cores = vec![None; n];
                stats.core_kernel = vec![None; n];
            }
        }
        if let Some(cur) = now {
            self.logical = cur.len().max(1) as u32;
            stats.logical_cpus = self.logical;
            self.previous = Some(cur);
        }
        stats
    }

    fn logical_cpus(&self) -> u32 {
        self.logical
    }

    fn precise_idle_fraction(&self) -> Option<f64> {
        self.precise_idle_fraction
    }

    fn compression_store(&self) -> Option<CompressionStore> {
        self.compression
    }

    fn sessions(&mut self) -> Vec<LogonSession> {
        processes::sessions()
    }
}

/// Each process's use of the GPUs, as the drivers count it. The reading
/// taken here is also the one the hardware source shows.
#[derive(Default)]
pub struct LinuxGpuSource {
    reading: Arc<GpuReading>,
    unknown: HashSet<u64>,
}

impl LinuxGpuSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl GpuSource for LinuxGpuSource {
    fn sample(&mut self) -> HashMap<u32, ProcessGpu> {
        self.reading = GpuReader::shared().read();
        self.reading.processes.clone()
    }

    fn reading_started(&self) -> Option<Instant> {
        self.reading.started
    }

    fn memory_available(&self) -> [bool; 2] {
        self.reading.memory
    }

    fn unknown_adapters(&self) -> &HashSet<u64> {
        &self.unknown
    }

    /// The reader finds the cards itself.
    fn set_adapters(&mut self, _adapters: GpuAdapters) {}
}

pub struct LinuxHardwareSource {
    tracker: crate::hardware::HardwareTracker,
}

impl LinuxHardwareSource {
    pub fn new() -> Self {
        Self {
            tracker: crate::hardware::HardwareTracker::new(),
        }
    }
}

impl Default for LinuxHardwareSource {
    fn default() -> Self {
        Self::new()
    }
}

impl HardwareSource for LinuxHardwareSource {
    fn sample(&mut self, _busy_gpus: &[u64]) -> Hardware {
        self.tracker.sample()
    }

    fn gpu_node_engine(&self, _luid: u64, node: u32) -> Option<usize> {
        Some(node as usize)
    }

    /// The GPU reader looks for new cards itself.
    fn refresh_gpus(&mut self, _unknown: &HashSet<u64>) {}

    fn gpu_adapters(&self) -> GpuAdapters {
        GpuAdapters::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_split_as_the_kernel_counts_it() {
        let gb = 1 << 30;
        let mem = [
            ("MemTotal", 32),
            ("MemFree", 4),
            ("MemAvailable", 20),
            ("Cached", 17),
            ("Buffers", 1),
            ("SReclaimable", 1),
            ("Shmem", 2),
            ("Committed_AS", 40),
            ("SwapTotal", 8),
            ("SwapFree", 5),
        ];
        let mem = mem.map(|(key, value)| (key.to_owned(), value * gb)).into();
        let mut stats = SystemStats::default();
        memory(&mem, &mut stats);
        assert_eq!((stats.mem_used, stats.cached), (12 * gb, 17 * gb));
        assert_eq!((stats.commit_used, stats.commit_limit), (40 * gb, 40 * gb));
        let lists = stats.memory_lists.unwrap();
        assert_eq!((lists.standby, lists.free), (16 * gb, 4 * gb));
        assert_eq!(stats.page_file.unwrap().in_use, 3 * gb);
    }
}
