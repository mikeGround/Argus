//! Neural processors, from `/sys/class/accel`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::{device_display_name, driver_version, read};
use crate::hardware::{NpuInfo, NpuStats};

struct Npu {
    device: PathBuf,
    id: String,
    name: String,
    info: Arc<NpuInfo>,
    /// Busy time, µs, and when it was read.
    previous: Option<(u64, Instant)>,
}

/// The unit's PCI address, as `lspci -D` writes it.
fn location(device: &Path) -> Option<String> {
    let subsystem = std::fs::read_link(device.join("subsystem")).ok()?;
    if subsystem.file_name()? != "pci" {
        return None;
    }
    Some(format!("PCI {}", device.file_name()?.to_str()?))
}

pub(super) struct Npus(Vec<Npu>);

impl Npus {
    pub fn new() -> Self {
        let mut npus: Vec<Npu> = std::fs::read_dir("/sys/class/accel")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let device = std::fs::canonicalize(entry.path().join("device")).ok()?;
                Some(Npu {
                    id: entry.file_name().into_string().ok()?,
                    name: device_display_name(device.to_str()?)?,
                    info: Arc::new(NpuInfo {
                        driver_version: driver_version(&device),
                        physical_location: location(&device),
                        ..Default::default()
                    }),
                    device,
                    previous: None,
                })
            })
            .collect();
        npus.sort_by(|a, b| a.id.cmp(&b.id));
        Self(npus)
    }

    pub fn sample(&mut self) -> Vec<NpuStats> {
        self.0
            .iter_mut()
            .map(|npu| {
                let now = Instant::now();
                // Intel's driver counts it; asking does not wake the unit.
                let busy = read(&npu.device, "npu_busy_time_us")
                    .and_then(|busy| busy.parse::<u64>().ok())
                    .map(|busy| (busy, now));
                let before = std::mem::replace(&mut npu.previous, busy);
                let util = before.zip(busy).and_then(|((before, at), (busy, _))| {
                    let whole = now.duration_since(at).as_micros() as f64;
                    let share = busy.checked_sub(before)? as f64 / whole * 100.;
                    (whole > 0.).then_some(share.min(100.) as f32)
                });
                NpuStats {
                    id: npu.id.clone(),
                    name: npu.name.clone(),
                    util,
                    info: Some(npu.info.clone()),
                    // The buffers of Intel's driver, all of them in the
                    // computer's own memory. It sets no limit for them.
                    shared_used: read(&npu.device, "npu_memory_utilization")
                        .and_then(|bytes| bytes.parse().ok()),
                    memory_used: None,
                }
            })
            .collect()
    }
}
