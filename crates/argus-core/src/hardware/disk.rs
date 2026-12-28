//! Physical disks: identity via storage IOCTLs, activity via IOCTL_DISK_PERFORMANCE.
//! Device presence is independent of performance counter support.
#[cfg(windows)]
mod access;
#[cfg(windows)]
pub(super) mod controller;
#[cfg(windows)]
mod discovery;
#[cfg(all(test, windows))]
mod tests;
#[cfg(windows)]
mod volume_probe;
#[cfg(windows)]
mod volumes;
#[cfg(windows)]
mod worker;

use std::sync::Arc;
#[cfg(windows)]
use std::{
    collections::{HashMap, HashSet},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows::Win32::Foundation::HANDLE;
#[cfg(windows)]
use windows::Win32::System::IO::DeviceIoControl;
#[cfg(windows)]
use windows::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, DISK_EXTENT, DISK_GEOMETRY_EX, DISK_PERFORMANCE,
    IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_PERFORMANCE, IOCTL_STORAGE_QUERY_PROPERTY,
    PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
    STORAGE_TEMPERATURE_DATA_DESCRIPTOR, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty,
    StorageDeviceTemperatureProperty, VOLUME_DISK_EXTENTS,
};
#[cfg(windows)]
use windows::Win32::System::Power::GetDevicePowerState;

#[cfg(windows)]
use crate::util::AlignedBuf;
#[cfg(windows)]
use access::DeviceHandle;

#[cfg(windows)]
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

#[cfg(windows)]
pub(super) fn bus_name(code: u32) -> &'static str {
    match code {
        1 => "scsi",
        3 => "ata",
        7 => "usb",
        8 => "raid",
        9 => "iscsi",
        10 => "sas",
        11 => "sata",
        12 => "sd",
        13 => "mmc",
        14 | 15 => "virtual",
        16 => "spaces",
        17 => "nvme",
        _ => "other",
    }
}
/// Whether a disk is asked for its temperature: by its bus, and by the driver
/// that serves it (`controller`, a service name from the PnP tree).
///
/// Storport hands `StorageDeviceTemperatureProperty` to the adapter's miniport
/// driver, and nothing in user mode can cancel a request the miniport never
/// completes. Microsoft's NVMe and AHCI miniports answer or decline at once.
/// Vendor miniports (Intel RST and VMD, vendor RAID) serve every disk behind
/// them, the system disk included: an Intel RST release has been seen to leave
/// the request for an NVMe drive pending forever, which stalls the controller
/// and with it Windows until the PC is powered off. The bus type does not tell
/// such a disk apart: Intel RST VMD presents the NVMe drives it passes through
/// as NVMe. A disk on another bus, behind another driver, or behind one PnP
/// does not name therefore reports no temperature rather than risk that.
#[cfg(windows)]
pub(super) fn temperature_query_allowed(bus: &str, controller: Option<&str>) -> bool {
    matches!(bus, "nvme" | "sata" | "ata") && controller::answers_temperature(controller)
}

/// Whether a disk that declines the temperature property is read from its
/// NVMe SMART / Health log instead: a native NVMe disk on Microsoft's NVMe
/// driver, the only one the NVMe protocol queries are sent to.
#[cfg(windows)]
fn health_log_allowed(bus: &str, controller: Option<&str>) -> bool {
    bus == "nvme" && controller::answers_nvme(controller)
}

/// Where a disk's temperature is read from.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Thermometer {
    /// `StorageDeviceTemperatureProperty`.
    #[default]
    Property,
    /// The SMART / Health log of an NVMe disk that declined the property,
    /// until its handle is reopened.
    HealthLog(super::disk_details::HealthLog),
}

/// (°C, warning °C), or the Win32 error, if any, of a declined query.
#[cfg(windows)]
type Reading = Result<(f32, Option<f32>), Option<u32>>;

/// Whole degrees as a reading; unreported values come back as 0 or wildly
/// out of range.
#[cfg(windows)]
fn plausible(celsius: i32, warning: Option<i32>) -> Reading {
    if celsius > 0 && celsius < 120 {
        Ok((celsius as f32, warning.filter(|w| *w > 0).map(|w| w as f32)))
    } else {
        Err(None)
    }
}

/// Asks the disk's thermometer. A drive that declines the property is asked
/// for its health log at once where that is allowed, and only for the log
/// once that has answered: some NVMe drives fail the property with
/// `ERROR_IO_DEVICE` yet answer the log, and add an entry to their error log
/// for every declined property query (GitHub issues 593 and 738). A log that
/// has never answered leaves the next query to the property again.
#[cfg(windows)]
fn read_temperature(
    thermometer: &mut Thermometer,
    health_log: bool,
    index: u32,
    raw: HANDLE,
    query: &mut impl FnMut(HANDLE, &mut Thermometer) -> Reading,
) -> Option<(f32, Option<f32>)> {
    let reading = query(raw, thermometer);
    let declined = match reading {
        Err(code) if health_log && *thermometer == Thermometer::Property => code,
        reading => return reading.ok(),
    };
    *thermometer = Thermometer::HealthLog(Default::default());
    let reading = query(raw, thermometer);
    let describe =
        |code: Option<u32>| code.map_or_else(|| "no reading".into(), crate::diagnostics::code);
    match reading {
        Ok(_) => log::info!(
            target: "argus_diagnostics",
            "disk temperature read from the NVMe health log; disk={index}; property: {}",
            describe(declined)
        ),
        Err(code) => {
            if !matches!(thermometer, Thermometer::HealthLog(log) if log.answered()) {
                *thermometer = Thermometer::Property;
            }
            crate::diagnostics::warn(
                "disk.temperature",
                format!(
                    "disk={index}; property: {}; health log: {}",
                    describe(declined),
                    describe(code)
                ),
            );
        }
    }
    reading.ok()
}

#[cfg(windows)]
const DRIVE_REMOVABLE: u32 = 2;
#[cfg(windows)]
const DRIVE_FIXED: u32 = 3;
/// Zero-I/O fallback reconciliation interval when no PnP notification arrives.
#[cfg(windows)]
const TOPOLOGY_RECONCILE_EVERY: Duration = Duration::from_secs(15);
/// How often a drive that previously declined temperature queries is re-armed
/// in memory (no handles reopened, no geometry IOCTLs sent).
#[cfg(windows)]
const TEMPERATURE_REARM_EVERY: Duration = Duration::from_secs(60);
/// How many times a drive that has never answered a temperature query is
/// asked while its handle stays open. Some NVMe drives add an entry to their
/// error log for every query they refuse (GitHub issue 593).
#[cfg(windows)]
const TEMPERATURE_REFUSALS: u8 = 3;
/// Startup budget for disk and volume discovery (overlaps GPU/battery init).
#[cfg(windows)]
const INIT_WAIT_BUDGET: Duration = Duration::from_millis(400);
/// Per-sample wait budget across all active disk workers.
#[cfg(windows)]
const SAMPLE_WAIT_BUDGET: Duration = Duration::from_millis(50);
/// The drive reads its sensor for every query; temperature moves slowly anyway.
#[cfg(windows)]
const TEMPERATURE_EVERY: Duration = Duration::from_secs(5);
#[cfg(windows)]
const LEGACY_PROBE_DISKS: u32 = 32;
#[cfg(windows)]
const ERROR_SEM_TIMEOUT: u32 = 121;
#[cfg(windows)]
const SLOW_STALL_THRESHOLD: Duration = Duration::from_secs(2);
#[cfg(windows)]
const BACKOFF_STEPS: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
];

/// Exponential cooldown for a stalled disk or drive letter (`30s -> 60s -> 120s`).
#[cfg(windows)]
#[derive(Default, Clone, Copy)]
pub(super) struct Backoff {
    stalls: u8,
    until: Option<Instant>,
}

#[cfg(windows)]
impl Backoff {
    pub(super) fn active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    pub(super) fn reset(&mut self) {
        self.stalls = 0;
        self.until = None;
    }

    /// Arms exponential backoff on timeouts, slow failures (`>= 2s`), or severe
    /// stalls (`>= STALE_AFTER`). A slow-but-successful drive spin-up under
    /// `STALE_AFTER` resets backoff instead of locking out a healthy disk.
    pub(super) fn observe(
        &mut self,
        now: Instant,
        elapsed: Duration,
        error: Option<u32>,
    ) -> Option<Duration> {
        let should_backoff = error == Some(ERROR_SEM_TIMEOUT)
            || (error.is_some() && elapsed >= SLOW_STALL_THRESHOLD)
            || elapsed >= worker::STALE_AFTER;
        if should_backoff {
            let step = BACKOFF_STEPS
                .get(usize::from(self.stalls))
                .copied()
                .unwrap_or(*BACKOFF_STEPS.last().unwrap());
            self.stalls = self.stalls.saturating_add(1);
            self.until = Some(now + step);
            Some(step)
        } else if error.is_none() {
            self.reset();
            None
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskInfo {
    pub index: u32,
    /// Local lifetime of the reader, even when a disk number is reused.
    #[serde(skip)]
    pub(crate) instance: u64,
    #[serde(skip)]
    pub(crate) history_id: String,
    /// Empty when the drive does not report one.
    pub model: String,
    pub size: u64,
    /// `nvme` | `iscsi` | `sata` | `usb` | `sd` | `other`
    pub bus: &'static str,
    /// False for spinning disks; None when the drive does not say.
    pub ssd: Option<bool>,
    /// The drive's own SMART failure verdict (`Some(true)` predicts
    /// failure); None when the drive reports none. Windows reads this
    /// on demand through `DiskDetails`, not into the snapshot.
    pub smart_failed: Option<bool>,
    pub removable: bool,
    /// Drive letters on this disk, e.g. `["C:", "D:"]`.
    pub volumes: Vec<String>,
    /// Service name of the storage driver that serves the disk, in the
    /// characters of a driver name; None when PnP does not name it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
}

impl DiskInfo {
    pub fn same_device(&self, other: &Self) -> bool {
        self.index == other.index
            && self.instance == other.instance
            && self.history_id == other.history_id
            && self.model == other.model
            && self.bus == other.bus
            && self.size == other.size
            && self.driver == other.driver
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DiskInfoWire {
    index: u32,
    model: String,
    size: u64,
    bus: String,
    ssd: Option<bool>,
    smart_failed: Option<bool>,
    removable: bool,
    volumes: Vec<String>,
    driver: Option<String>,
}

impl<'de> serde::Deserialize<'de> for DiskInfo {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = <DiskInfoWire as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self {
            index: w.index,
            instance: 0,
            history_id: String::new(),
            model: w.model,
            size: w.size,
            bus: if w.bus.is_empty() {
                ""
            } else {
                crate::serde_intern::intern(&w.bus, crate::serde_intern::DISK_BUSES)
            },
            ssd: w.ssd,
            smart_failed: w.smart_failed,
            removable: w.removable,
            volumes: w.volumes,
            driver: w.driver,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DiskStats {
    pub info: Arc<DiskInfo>,
    /// Percent of time the disk was busy, 0–100; unknown without a valid interval.
    pub active: Option<f32>,
    /// Bytes per second; unavailable counters remain unknown.
    #[serde(deserialize_with = "crate::serde_intern::flex_opt_u64")]
    pub read: Option<u64>,
    #[serde(deserialize_with = "crate::serde_intern::flex_opt_u64")]
    pub write: Option<u64>,
    /// Average time per transfer, ms.
    pub response_ms: Option<f32>,
    /// °C, for drives that report it (most NVMe and SATA SSDs).
    pub temperature: Option<f32>,
    /// The drive's own warning threshold, °C.
    pub temperature_warning: Option<f32>,
    /// Mounted-volume coverage when physical-device counters are unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_volumes: Option<Vec<String>>,
}

#[cfg(windows)]
struct Disk {
    handle: Option<DeviceHandle>,
    generation: u64,
    info: Arc<DiskInfo>,
    /// Service name of the driver that serves the disk, when PnP names it.
    controller: Option<String>,
    prev: Option<DISK_PERFORMANCE>,
    fallback: volumes::Counters,
    fallback_reported: bool,
    /// Last reading as (°C, warning °C); None once the drive declines.
    temperature: Option<(f32, Option<f32>)>,
    temperature_at: Option<Instant>,
    temperature_supported: bool,
    /// Queries declined since the handle opened, until the first answer; None
    /// once the drive has answered.
    temperature_refusals: Option<u8>,
    /// Read and write counts at the last temperature query; None before one.
    temperature_transfers: Option<(u32, u32)>,
    thermometer: Thermometer,
}

#[cfg(windows)]
impl Disk {
    fn new(handle: Option<DeviceHandle>, info: DiskInfo, controller: Option<String>) -> Self {
        Self {
            handle,
            generation: 0,
            temperature_supported: temperature_query_allowed(info.bus, controller.as_deref()),
            info: Arc::new(info),
            controller,
            prev: None,
            fallback: volumes::Counters::default(),
            fallback_reported: false,
            temperature: None,
            temperature_at: None,
            temperature_refusals: Some(0),
            temperature_transfers: None,
            thermometer: Thermometer::Property,
        }
    }

    fn temperature_allowed(&self) -> bool {
        temperature_query_allowed(self.info.bus, self.controller.as_deref())
            && self
                .temperature_refusals
                .is_none_or(|refusals| refusals < TEMPERATURE_REFUSALS)
    }

    /// Lets a drive that declined the temperature query be asked again, only
    /// where the query is sent at all and has not been refused for good.
    fn arm_temperature(&mut self) {
        self.temperature_supported = self.temperature_allowed();
        if !self.temperature_supported {
            self.temperature = None;
        }
    }

    #[cfg(test)]
    fn sample_with(
        &mut self,
        read: impl FnOnce(HANDLE) -> Result<DISK_PERFORMANCE, u32>,
    ) -> Option<DISK_PERFORMANCE> {
        self.sample_with_queries(read, thermometer)
    }

    #[cfg(test)]
    fn sample_with_queries(
        &mut self,
        read: impl FnOnce(HANDLE) -> Result<DISK_PERFORMANCE, u32>,
        temperature: impl FnMut(HANDLE, &mut Thermometer) -> Reading,
    ) -> Option<DISK_PERFORMANCE> {
        self.sample_with_power(read, temperature, working)
    }

    /// The temperature query is the only request here that reaches the
    /// miniport driver and the drive itself. Like any command sent to a drive,
    /// it starts one that has powered down and counts as activity towards the
    /// idle time after which Windows turns a hard disk off. A drive that is
    /// not in its working state is therefore not asked, and a hard disk is
    /// asked only after transfers that others caused: an idle one keeps its
    /// last reading and can spin down.
    #[cfg(test)]
    fn sample_with_power(
        &mut self,
        read: impl FnOnce(HANDLE) -> Result<DISK_PERFORMANCE, u32>,
        temperature: impl FnMut(HANDLE, &mut Thermometer) -> Reading,
        working: impl FnOnce(HANDLE) -> bool,
    ) -> Option<DISK_PERFORMANCE> {
        self.sample_with_power_result(read, temperature, working, true)
            .ok()
    }

    fn sample_with_power_result(
        &mut self,
        read: impl FnOnce(HANDLE) -> Result<DISK_PERFORMANCE, u32>,
        mut temperature: impl FnMut(HANDLE, &mut Thermometer) -> Reading,
        working: impl FnOnce(HANDLE) -> bool,
        log_failure: bool,
    ) -> Result<DISK_PERFORMANCE, Option<u32>> {
        let Some(handle) = self.handle.as_ref() else {
            return Err(None);
        };
        let result = handle.read(|raw, generation| {
            if self.generation != generation {
                self.generation = generation;
                self.prev = None;
                self.fallback.clear();
                self.temperature_at = None;
                self.temperature_transfers = None;
                self.temperature_refusals = Some(0);
                self.thermometer = Thermometer::Property;
                // Field by field: the closure must not borrow all of `self`.
                self.temperature_supported =
                    temperature_query_allowed(self.info.bus, self.controller.as_deref());
            }
            // The counters come from the partition manager, not the drive.
            let now = read(raw);
            if self.temperature_supported
                && self
                    .temperature_at
                    .is_none_or(|t| t.elapsed() > TEMPERATURE_EVERY)
            {
                self.temperature_at = Some(Instant::now());
                let transfers = now.as_ref().ok().map(|p| (p.ReadCount, p.WriteCount));
                if !working(raw) {
                    self.temperature = None;
                    // Awake again, it is asked once whatever woke it.
                    self.temperature_transfers = None;
                } else if self.info.ssd != Some(false)
                    || transfers.is_none()
                    || transfers != self.temperature_transfers
                {
                    // Leave a durable record before it when startup is traced.
                    let health_log =
                        health_log_allowed(self.info.bus, self.controller.as_deref());
                    self.temperature = crate::diagnostics::startup_query(
                        "hardware.disk-temperature",
                        u64::from(self.info.index),
                        0,
                        || {
                            read_temperature(
                                &mut self.thermometer,
                                health_log,
                                self.info.index,
                                raw,
                                &mut temperature,
                            )
                        },
                    );
                    self.temperature_supported = self.temperature.is_some();
                    self.temperature_transfers = transfers;
                    if self.temperature_supported {
                        self.temperature_refusals = None;
                    } else if let Some(refusals) = &mut self.temperature_refusals {
                        *refusals = refusals.saturating_add(1);
                        if *refusals == TEMPERATURE_REFUSALS {
                            log::info!(
                                target: "argus_diagnostics",
                                "disk temperature query refused, not asked again until reopened; disk={}",
                                self.info.index
                            );
                        }
                    }
                }
            }
            now
        });
        match result {
            Ok(now) => Ok(now),
            Err(code) => {
                if handle.suspended() || handle.removed() {
                    self.temperature = None;
                    self.temperature_at = None;
                    Err(None)
                } else {
                    if log_failure {
                        failure("disk.performance", self.info.index, code);
                    }
                    Err(Some(code))
                }
            }
        }
    }

    /// Samples one disk's physical counters, falling back to volume counters
    /// inside the physical device's read guard when the storage stack rejects
    /// `IOCTL_DISK_PERFORMANCE`.
    pub(super) fn sample_one(
        &mut self,
        mut primary: impl FnMut(HANDLE) -> Result<DISK_PERFORMANCE, u32>,
        mut volume: impl FnMut(u32, &str) -> Result<volumes::Reading, u32>,
        fallback_volumes: Option<&[String]>,
        before_temperature: Option<&dyn Fn()>,
    ) -> worker::SampleOutput {
        let index = self.info.index;
        let mut fallback_result = None;
        let mut before_temperature = before_temperature;
        let result = self.sample_with_power_result(
            |handle| {
                let res = primary(handle);
                if matches!(res, Err(1 | 5 | 13 | 50 | 87))
                    && let Some(paths) = fallback_volumes
                {
                    // The physical read guard covers every child volume query.
                    // Removal waits until these scoped handles have all closed.
                    fallback_result = Some(volumes::read_set(index, paths, &mut volume));
                }
                res
            },
            |raw, source: &mut Thermometer| {
                // Physical and fallback counters have already been read.
                // Keep the same guard and device-power checks for the sensor.
                if let Some(ready) = before_temperature.take() {
                    ready();
                }
                thermometer(raw, source)
            },
            working,
            false,
        );
        let mut output = worker::SampleOutput {
            capacity: None,
            active: None,
            read: None,
            write: None,
            response_ms: None,
            temperature: self.temperature.map(|t| t.0),
            temperature_warning: self.temperature.and_then(|t| t.1),
            performance_volumes: None,
            error: None,
        };
        match result {
            Ok(now) => {
                self.fallback.clear();
                if let Some(prev) = self.prev
                    && let Some(r) = rates(&prev, &now)
                {
                    output.apply(r);
                }
                self.prev = Some(now);
            }
            Err(primary_err) => {
                // Failure resets the baseline, so recovery never averages across
                // a missing interval or reports an old sample as current activity.
                self.prev = None;
                match fallback_result {
                    Some(Ok(readings)) => {
                        let reading = self.fallback.update(readings);
                        if !self.fallback_reported {
                            log::info!(target: "argus::disk", "disk performance compatibility path active; disk={}; volume_counters={}", index, reading.volumes.is_some());
                            self.fallback_reported = true;
                        }
                        output.performance_volumes = reading.volumes;
                        if let Some(r) = reading.rates {
                            output.apply(r);
                        }
                    }
                    Some(Err(code)) => {
                        self.fallback.clear();
                        failure("disk.performance.volume", index, code);
                        output.error = Some(code);
                    }
                    None => {
                        self.fallback.clear();
                        if let Some(code) = primary_err {
                            failure("disk.performance", index, code);
                            output.error = Some(code);
                        }
                    }
                }
            }
        }
        output
    }
}

#[cfg(windows)]
enum DiskEvent {
    Volume(volume_probe::VolumeReply),
    Worker {
        slot_id: u64,
        message: worker::WorkerMessage,
    },
}

#[cfg(windows)]
trait TopologySource: Send {
    fn interfaces(&mut self) -> Option<Vec<discovery::InterfaceEntry>>;
    fn dos_physical_drives(&mut self) -> Vec<(u32, String)>;
    fn make_worker(&mut self, target: &worker::DiskTarget) -> Box<dyn worker::DiskWorkerOps>;
}

#[cfg(windows)]
struct NativeTopology;

#[cfg(windows)]
impl TopologySource for NativeTopology {
    fn interfaces(&mut self) -> Option<Vec<discovery::InterfaceEntry>> {
        discovery::enumerate_interfaces()
    }

    fn dos_physical_drives(&mut self) -> Vec<(u32, String)> {
        discovery::dos_physical_drives()
    }

    fn make_worker(&mut self, target: &worker::DiskTarget) -> Box<dyn worker::DiskWorkerOps> {
        Box::new(worker::NativeDiskOps::new(target.clone()))
    }
}

/// Non-blocking coordinator for physical disks and drive-letter mappings.
///
/// Discovery and sampling run on isolated per-disk workers and per-letter
/// volume probes so a stalled USB or SATA drive never stalls the sampler,
/// startup readiness, or healthy disks.
#[cfg(windows)]
pub(crate) struct DiskTracker {
    event_tx: Sender<DiskEvent>,
    event_rx: Receiver<DiskEvent>,
    slots: Vec<worker::DiskSlot>,
    next_slot_id: u64,
    volumes: volume_probe::VolumeMapper,
    watcher: Option<discovery::InterfaceWatcher>,
    topology: Box<dyn TopologySource>,
    created_at: Instant,
    reconciled_at: Instant,
    recheck_topology: bool,
    priming: bool,
    temperature_deadline: Option<Instant>,
    init_budget: Duration,
    sample_budget: Duration,
}

#[cfg(windows)]
impl DiskTracker {
    pub fn new() -> Self {
        Self::with_sources(
            Box::new(NativeTopology),
            volume_probe::VolumeMapper::new(),
            Some(discovery::InterfaceWatcher::new()),
            INIT_WAIT_BUDGET,
            SAMPLE_WAIT_BUDGET,
        )
    }

    fn with_sources(
        topology: Box<dyn TopologySource>,
        volumes: volume_probe::VolumeMapper,
        watcher: Option<discovery::InterfaceWatcher>,
        init_budget: Duration,
        sample_budget: Duration,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        let now = Instant::now();
        let mut tracker = Self {
            event_tx,
            event_rx,
            slots: Vec::new(),
            next_slot_id: 1,
            volumes,
            watcher,
            topology,
            created_at: now,
            reconciled_at: now,
            recheck_topology: false,
            priming: true,
            temperature_deadline: None,
            init_budget,
            sample_budget,
        };
        tracker.reconcile_interfaces(now, false);
        tracker
            .volumes
            .sync(now, false, false, &tracker.event_tx, DiskEvent::Volume);
        tracker
    }

    fn spawn_slot(&mut self, target: worker::DiskTarget) {
        let id = self.next_slot_id;
        self.next_slot_id = self.next_slot_id.wrapping_add(1);
        let ops = self.topology.make_worker(&target);
        match worker::DiskSlot::spawn(
            id,
            target,
            ops,
            self.event_tx.clone(),
            |slot_id, message| DiskEvent::Worker { slot_id, message },
        ) {
            Ok(slot) => self.slots.push(slot),
            Err(error) => {
                crate::diagnostics::warn("disk.worker", crate::diagnostics::io(&error));
            }
        }
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            self.apply_event(event);
        }
    }

    fn apply_event(&mut self, event: DiskEvent) -> Option<u64> {
        match event {
            DiskEvent::Volume(reply) => {
                self.volumes.apply(reply);
                None
            }
            DiskEvent::Worker { slot_id, message } => {
                let slot = self.slots.iter_mut().find(|s| s.id == slot_id)?;
                match message {
                    worker::WorkerMessage::Init(reply) => slot.apply_init(reply),
                    worker::WorkerMessage::Describe(reply) => slot.apply_describe(reply),
                    // End only the prime wait. The slot remains in flight until
                    // its ordinary Sample reply delivers the temperature.
                    worker::WorkerMessage::PrimingTemperature => {}
                    worker::WorkerMessage::Sample(reply) => slot.apply_sample(reply),
                }
                Some(slot_id)
            }
        }
    }

    fn retire_removed(&mut self, now: Instant) {
        let before = self.slots.len();
        let mut recheck = false;
        self.slots.retain(|slot| {
            if slot.removed() {
                if slot.pnp_seen_while_delayed {
                    recheck = true;
                }
                false
            } else {
                true
            }
        });
        if self.slots.len() != before {
            // Finish removal before the next regular zero-I/O reconciliation,
            // unless a PnP event arrived while this slot was blocked in I/O.
            self.reconciled_at = now;
            if recheck {
                self.recheck_topology = true;
            }
        }
    }

    /// Zero-I/O SetupDi + `QueryDosDeviceW` reconciliation: spawns workers only
    /// for newly arrived interfaces or genuine non-PnP legacy drives.
    fn reconcile_interfaces(&mut self, now: Instant, pnp_changed: bool) {
        if let Some(entries) = self.topology.interfaces() {
            let live_keys: HashSet<&str> = entries.iter().map(|e| e.key.as_str()).collect();
            self.slots.retain(|slot| match &slot.target {
                worker::DiskTarget::Interface { key, .. } => {
                    live_keys.contains(key.as_str()) || slot.suspended()
                }
                worker::DiskTarget::Legacy { .. } => true,
            });
            for entry in entries {
                if let Some(existing) = self.slots.iter_mut().find(|s| s.key == entry.key) {
                    if pnp_changed {
                        existing.reset_cooldown();
                        if matches!(
                            existing.state,
                            worker::SlotPhase::InitDelayed | worker::SlotPhase::Delayed
                        ) {
                            existing.pnp_seen_while_delayed = true;
                        }
                    }
                    continue;
                }
                self.spawn_slot(worker::DiskTarget::Interface {
                    key: entry.key,
                    path: entry.path,
                    controller: entry.controller,
                });
            }
        }
        // During cold-start priming, defer legacy probing until SetupDi workers
        // resolve their indices (or init_budget expires) so pigeonhole matching
        // does not double-probe SetupDi disks when a legacy drive also exists.
        if !self.priming {
            self.reconcile_legacy(pnp_changed);
        }
        self.reconciled_at = now;
    }

    /// Spawns legacy `PhysicalDriveN` workers only when `\GLOBAL??` exposes
    /// more unclaimed drives than SetupDi interfaces still awaiting an index
    /// (pigeonhole rule: prevents double-probing a stalled SetupDi disk when no
    /// legacy drive is present; if a legacy drive does coexist with a hung
    /// SetupDi disk, all unclaimed drives are probed and the SetupDi entry
    /// replaces any duplicate once resolved).
    fn reconcile_legacy(&mut self, pnp_changed: bool) {
        let dos_drives = self.topology.dos_physical_drives();
        let dos_map: HashMap<u32, String> = dos_drives.iter().cloned().collect();
        let setupdi_indices: HashSet<u32> = self
            .slots
            .iter()
            .filter(|s| matches!(s.target, worker::DiskTarget::Interface { .. }))
            .filter_map(|s| s.index)
            .collect();
        let mut replaced_legacy = Vec::new();
        self.slots.retain(|slot| match &slot.target {
            worker::DiskTarget::Legacy { index, dos_target } => {
                if setupdi_indices.contains(index) {
                    return false;
                }
                if slot.suspended() {
                    return true;
                }
                match dos_map.get(index) {
                    Some(current) if current == dos_target => true,
                    Some(current) => {
                        replaced_legacy.push((*index, current.clone()));
                        false
                    }
                    None => false,
                }
            }
            worker::DiskTarget::Interface { .. } => true,
        });
        for slot in &mut self.slots {
            if pnp_changed && matches!(slot.target, worker::DiskTarget::Legacy { .. }) {
                slot.reset_cooldown();
                if matches!(
                    slot.state,
                    worker::SlotPhase::InitDelayed | worker::SlotPhase::Delayed
                ) {
                    slot.pnp_seen_while_delayed = true;
                }
            }
        }
        for (index, dos_target) in replaced_legacy {
            self.spawn_slot(worker::DiskTarget::Legacy { index, dos_target });
        }
        let claimed: HashSet<u32> = self.slots.iter().filter_map(|s| s.index).collect();
        let unresolved_interfaces = self
            .slots
            .iter()
            .filter(|s| matches!(s.target, worker::DiskTarget::Interface { .. }) && s.unresolved())
            .count();
        let unclaimed: Vec<(u32, String)> = dos_drives
            .into_iter()
            .filter(|(index, _)| !claimed.contains(index))
            .collect();
        if unclaimed.len() > unresolved_interfaces {
            for (index, dos_target) in unclaimed {
                self.spawn_slot(worker::DiskTarget::Legacy { index, dos_target });
            }
        }
    }

    fn sync_volumes_and_log(&mut self) {
        let vol_map = self.volumes.volumes().clone();
        for slot in &mut self.slots {
            if let Some(index) = slot.index {
                let vols = vol_map.get(&index).map_or(&[][..], Vec::as_slice);
                slot.sync_volumes(vols);
            }
            if !slot.logged
                && let Some(info) = slot.info.as_deref()
                && !no_media(info, slot.geometry_error)
            {
                // Names the storage driver in a report, and answers "why is
                // there no temperature" for an internal drive.
                log::info!(
                    target: "argus::disk",
                    "disk: {}; bus={}; storage driver={}; temperature query: {}",
                    info.index,
                    info.bus,
                    controller::label(slot.controller.as_deref()),
                    if slot.temperature_supported { "yes" } else { "no" }
                );
                slot.logged = true;
            }
        }
    }

    pub fn sample(&mut self) -> Vec<DiskStats> {
        let poll_started = Instant::now();
        self.drain_events();
        if let Some(deadline) = self.temperature_deadline.take() {
            // Usually already done during the first rate interval. For slow
            // drives keep exactly the original prime deadline, never renew it.
            while self
                .slots
                .iter()
                .any(|s| s.state == worker::SlotPhase::InFlight)
            {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let Ok(event) = self.event_rx.recv_timeout(rem) else {
                    break;
                };
                self.apply_event(event);
            }
            for slot in &mut self.slots {
                if slot.state == worker::SlotPhase::InFlight {
                    slot.state = worker::SlotPhase::Delayed;
                    slot.delay_logged = true;
                    let disk = diagnostic_index(slot.index);
                    crate::diagnostics::warn(
                        "disk.temperature",
                        format!("disk={disk}; temperature continuing asynchronously"),
                    );
                }
            }
        }
        self.retire_removed(poll_started);
        let paused = self.slots.iter().any(worker::DiskSlot::suspended);
        let pnp_changed = !paused
            && self
                .watcher
                .as_ref()
                .is_some_and(discovery::InterfaceWatcher::take_changed);
        if !paused {
            self.volumes.sync(
                poll_started,
                false,
                pnp_changed,
                &self.event_tx,
                DiskEvent::Volume,
            );
            let reconcile_due = pnp_changed
                || std::mem::take(&mut self.recheck_topology)
                || poll_started.saturating_duration_since(self.reconciled_at)
                    >= TOPOLOGY_RECONCILE_EVERY;
            if reconcile_due {
                self.reconcile_interfaces(poll_started, pnp_changed);
            }
        }

        let was_priming = self.priming;
        let init_deadline =
            (self.created_at + self.init_budget).max(poll_started + self.sample_budget);
        if self.priming {
            let mut legacy_checked = false;
            loop {
                let init_pending = self
                    .slots
                    .iter()
                    .filter(|s| s.state == worker::SlotPhase::InitInFlight)
                    .count();
                if init_pending == 0 && !legacy_checked && !paused {
                    legacy_checked = true;
                    self.reconcile_legacy(false);
                    if self
                        .slots
                        .iter()
                        .any(|s| s.state == worker::SlotPhase::InitInFlight)
                    {
                        continue;
                    }
                }
                let vol_pending = self.volumes.pending_initial();
                if init_pending == 0 && vol_pending == 0 {
                    break;
                }
                let Some(rem) = init_deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.event_rx.recv_timeout(rem) {
                    Ok(event) => {
                        self.apply_event(event);
                    }
                    Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
                }
            }
            let mut delayed_disks = 0usize;
            for slot in &mut self.slots {
                if slot.state == worker::SlotPhase::InitInFlight {
                    slot.state = worker::SlotPhase::InitDelayed;
                    delayed_disks += 1;
                }
            }
            if delayed_disks > 0 {
                crate::diagnostics::warn_with_detail(
                    "disk.probe",
                    format!("pending={delayed_disks}; continuing asynchronously"),
                    format!("; budget_ms={}", self.init_budget.as_millis()),
                );
            }
            if !legacy_checked && !paused {
                self.reconcile_legacy(false);
            }
            let delayed_vols = self.volumes.pending_initial();
            if delayed_vols > 0 {
                crate::diagnostics::warn_with_detail(
                    "disk.volume",
                    format!("pending={delayed_vols}; continuing asynchronously"),
                    format!("; budget_ms={}", self.init_budget.as_millis()),
                );
            }
            self.priming = false;
        }

        self.retire_removed(Instant::now());
        let paused = self.slots.iter().any(worker::DiskSlot::suspended);
        self.sync_volumes_and_log();

        let exclusive =
            volumes::exclusive_paths(self.slots.iter().filter_map(|s| s.info.as_deref()));
        let dispatch_at = Instant::now();
        let mut waiting: HashMap<u64, &'static str> = HashMap::new();
        for slot in &mut self.slots {
            if slot.suspended() || slot.removed() || slot.backoff.active(dispatch_at) {
                continue;
            }
            match slot.state {
                worker::SlotPhase::InitFailed => {
                    if !paused
                        && slot.next_retry.is_none_or(|t| dispatch_at >= t)
                        && slot.dispatch(worker::WorkerCommand::RefreshDescribe)
                    {
                        waiting.insert(slot.id, "disk.describe");
                    }
                }
                worker::SlotPhase::Idle => {
                    if slot.needs_describe {
                        if !paused
                            && slot.next_retry.is_none_or(|t| dispatch_at >= t)
                            && slot.dispatch(worker::WorkerCommand::RefreshDescribe)
                        {
                            waiting.insert(slot.id, "disk.describe");
                        }
                    } else if !slot
                        .info
                        .as_deref()
                        .is_some_and(|i| no_media(i, slot.geometry_error))
                    {
                        let arm = dispatch_at.saturating_duration_since(slot.last_armed_at)
                            >= TEMPERATURE_REARM_EVERY;
                        if arm {
                            slot.last_armed_at = dispatch_at;
                        }
                        let fallback_volumes =
                            slot.index.and_then(|index| exclusive.get(&index).cloned());
                        if slot.dispatch(worker::WorkerCommand::Sample {
                            fallback_volumes,
                            arm_temperature: arm,
                            priming: was_priming,
                        }) {
                            waiting.insert(slot.id, "disk.sample");
                        }
                    }
                }
                worker::SlotPhase::InitInFlight
                | worker::SlotPhase::InitDelayed
                | worker::SlotPhase::InFlight
                | worker::SlotPhase::Delayed
                | worker::SlotPhase::Stopped => {}
            }
        }

        if !waiting.is_empty() {
            let sample_deadline = if was_priming {
                let deadline = init_deadline.max(dispatch_at + self.sample_budget);
                self.temperature_deadline = Some(deadline);
                deadline
            } else {
                dispatch_at + self.sample_budget
            };
            let wait_budget = sample_deadline.saturating_duration_since(dispatch_at);
            while !waiting.is_empty() {
                let Some(rem) = sample_deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.event_rx.recv_timeout(rem) {
                    Ok(event) => {
                        if let Some(done) = self.apply_event(event) {
                            waiting.remove(&done);
                        }
                    }
                    Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
                }
            }
            for slot in &mut self.slots {
                if let Some(&event) = waiting.get(&slot.id) {
                    slot.state = match slot.state {
                        worker::SlotPhase::InitInFlight => worker::SlotPhase::InitDelayed,
                        worker::SlotPhase::InFlight => worker::SlotPhase::Delayed,
                        other => other,
                    };
                    if !slot.delay_logged {
                        let disk = diagnostic_index(slot.index);
                        crate::diagnostics::warn_with_detail(
                            event,
                            format!("disk={disk}; continuing asynchronously"),
                            format!("; budget_ms={}", wait_budget.as_millis()),
                        );
                        slot.delay_logged = true;
                    }
                }
            }
        }

        self.sync_volumes_and_log();
        let now = Instant::now();
        let mut by_index: HashMap<u32, (bool, DiskStats)> = HashMap::new();
        for slot in &self.slots {
            let Some(stats) = slot.snapshot(now) else {
                continue;
            };
            let index = stats.info.index;
            let preferred = matches!(slot.target, worker::DiskTarget::Interface { .. });
            match by_index.get(&index) {
                Some((true, _)) if !preferred => {}
                _ => {
                    by_index.insert(index, (preferred, stats));
                }
            }
        }
        // Preserve volume-only disks when opening the physical device fails.
        for (&index, vols) in self.volumes.volumes() {
            if by_index.contains_key(&index) || index > 4095 || vols.is_empty() {
                continue;
            }
            let info = Arc::new(DiskInfo {
                index,
                instance: 0,
                model: String::new(),
                history_id: String::new(),
                size: 0,
                bus: "other",
                ssd: None,
                smart_failed: None,
                removable: false,
                volumes: vols.clone(),
                driver: None,
            });
            by_index.insert(index, (false, worker::empty_stats(info)));
        }
        let mut out: Vec<DiskStats> = by_index.into_values().map(|(_, s)| s).collect();
        out.sort_by_key(|d| d.info.index);
        out
    }
}

#[cfg(all(test, windows))]
struct SyncDisks {
    disks: Vec<Disk>,
}

#[cfg(all(test, windows))]
impl SyncDisks {
    fn collect_with_fallback(
        &mut self,
        mut primary: impl FnMut(HANDLE) -> Result<DISK_PERFORMANCE, u32>,
        mut volume: impl FnMut(u32, &str) -> Result<volumes::Reading, u32>,
    ) -> Vec<DiskStats> {
        let paths = volumes::exclusive_paths(self.disks.iter().map(|disk| &*disk.info));
        self.disks
            .iter_mut()
            .map(|d| {
                let index = d.info.index;
                let fallback_volumes = paths.get(&index).map(Vec::as_slice);
                d.sample_one(&mut primary, &mut volume, fallback_volumes, None)
                    .into_stats(d.info.clone())
            })
            .collect()
    }

    fn collect(
        &mut self,
        mut read: impl FnMut(&mut Disk) -> Option<DISK_PERFORMANCE>,
    ) -> Vec<DiskStats> {
        self.disks
            .iter_mut()
            .map(|d| {
                let now = read(d);
                let mut stats = DiskStats {
                    info: d.info.clone(),
                    active: None,
                    read: None,
                    write: None,
                    response_ms: None,
                    temperature: d.temperature.map(|t| t.0),
                    temperature_warning: d.temperature.and_then(|t| t.1),
                    performance_volumes: None,
                };
                if let (Some(prev), Some(now)) = (d.prev, now)
                    && let Some(rates) = rates(&prev, &now)
                {
                    stats.apply(rates);
                }
                d.prev = now;
                stats
            })
            .collect()
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
struct Rates {
    active: Option<f32>,
    read: u64,
    write: u64,
    io_time: f64,
    transfers: u64,
}

#[cfg(all(test, windows))]
impl DiskStats {
    fn apply(&mut self, rates: Rates) {
        self.active = rates.active;
        self.read = Some(rates.read);
        self.write = Some(rates.write);
        self.response_ms = Some(if rates.transfers == 0 {
            0.
        } else {
            (rates.io_time / rates.transfers as f64 / 10_000.) as f32
        });
    }
}

#[cfg(windows)]
const MAX_RATE_INTERVAL_TICKS: i64 = 35 * 10_000_000;

#[cfg(windows)]
fn rates(previous: &DISK_PERFORMANCE, now: &DISK_PERFORMANCE) -> Option<Rates> {
    if !valid_performance(previous)
        || !valid_performance(now)
        || previous.StorageDeviceNumber != now.StorageDeviceNumber
        || previous.StorageManagerName != now.StorageManagerName
        || now.QueryTime <= previous.QueryTime
        || now.QueryTime.saturating_sub(previous.QueryTime) > MAX_RATE_INTERVAL_TICKS
        || now.BytesRead < previous.BytesRead
        || now.BytesWritten < previous.BytesWritten
        || now.IdleTime < previous.IdleTime
        || now.ReadTime < previous.ReadTime
        || now.WriteTime < previous.WriteTime
    {
        return None;
    }
    let elapsed = (now.QueryTime - previous.QueryTime) as f64;
    let rate = |bytes: i64| {
        let value = bytes as f64 * 1e7 / elapsed;
        (value.is_finite() && value >= 0. && value < u64::MAX as f64).then_some(value as u64)
    };
    Some(Rates {
        active: Some(
            ((1. - (now.IdleTime - previous.IdleTime) as f64 / elapsed) * 100.).clamp(0., 100.)
                as f32,
        ),
        read: rate(now.BytesRead - previous.BytesRead)?,
        write: rate(now.BytesWritten - previous.BytesWritten)?,
        io_time: (now.ReadTime - previous.ReadTime) as f64
            + (now.WriteTime - previous.WriteTime) as f64,
        transfers: u64::from(now.ReadCount.wrapping_sub(previous.ReadCount))
            + u64::from(now.WriteCount.wrapping_sub(previous.WriteCount)),
    })
}

#[cfg(windows)]
fn unknown_disk(index: u32, volumes: Vec<String>) -> DiskInfo {
    DiskInfo {
        index,
        instance: 0,
        model: String::new(),
        history_id: String::new(),
        size: 0,
        bus: "other",
        ssd: None,
        smart_failed: None,
        removable: false,
        volumes,
        driver: None,
    }
}

#[cfg(windows)]
fn no_media(info: &DiskInfo, geometry_error: Option<u32>) -> bool {
    info.size == 0
        && info.volumes.is_empty()
        && (geometry_error == Some(1112) || (info.removable && geometry_error == Some(21)))
}

#[cfg(windows)]
fn native_code(error: windows::core::Error) -> u32 {
    let code = error.code().0 as u32;
    if code >> 16 == 0x8007 {
        code & 0xffff
    } else {
        code
    }
}

#[cfg(windows)]
fn diagnostic_index(index: Option<u32>) -> String {
    index.map_or_else(|| "unknown".into(), |i| i.to_string())
}

#[cfg(windows)]
fn failure(stage: &'static str, index: u32, code: u32) {
    crate::diagnostics::warn(
        stage,
        format!("disk={index}; {}", crate::diagnostics::code(code)),
    );
}

#[cfg(windows)]
fn ioctl(
    handle: HANDLE,
    code: u32,
    input: Option<&[u8]>,
    out: &mut AlignedBuf,
) -> Result<u32, u32> {
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            code,
            input.map(|i| i.as_ptr().cast()),
            input.map_or(0, |i| i.len() as u32),
            Some(out.as_mut_ptr()),
            out.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(native_code)
    .map(|_| returned)
}

#[cfg(windows)]
mod ops {
    use super::*;

    pub(super) fn performance(handle: HANDLE) -> Result<DISK_PERFORMANCE, u32> {
        let mut buf = AlignedBuf::with_capacity(std::mem::size_of::<DISK_PERFORMANCE>());
        let returned = ioctl(handle, IOCTL_DISK_PERFORMANCE, None, &mut buf)?;
        if returned as usize != std::mem::size_of::<DISK_PERFORMANCE>() {
            return Err(13);
        }
        let value = unsafe { std::ptr::read(buf.as_ptr() as *const DISK_PERFORMANCE) };
        if !valid_performance(&value) {
            return Err(13);
        }
        Ok(value)
    }

    pub(super) fn valid_performance(value: &DISK_PERFORMANCE) -> bool {
        value.QueryTime > 0
            && value.BytesRead >= 0
            && value.BytesWritten >= 0
            && value.IdleTime >= 0
            && value.ReadTime >= 0
            && value.WriteTime >= 0
    }

    fn query_property(
        handle: HANDLE,
        id: windows::Win32::System::Ioctl::STORAGE_PROPERTY_ID,
    ) -> Result<(AlignedBuf, usize), u32> {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: id,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let input = unsafe {
            std::slice::from_raw_parts(
                (&query as *const STORAGE_PROPERTY_QUERY).cast::<u8>(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>(),
            )
        };
        let mut buf = AlignedBuf::with_capacity(1024);
        let returned = ioctl(handle, IOCTL_STORAGE_QUERY_PROPERTY, Some(input), &mut buf)? as usize;
        if returned > buf.len() {
            return Err(13);
        }
        Ok((buf, returned))
    }

    /// The power manager answers without sending a request to the drive.
    pub(super) fn power_state(handle: HANDLE) -> Option<bool> {
        let mut on = windows::core::BOOL(0);
        unsafe { GetDevicePowerState(handle, &mut on) }
            .as_bool()
            .then(|| on.as_bool())
    }

    pub(super) fn working(handle: HANDLE) -> bool {
        power_state(handle).unwrap_or(true)
    }

    /// The drive's composite temperature and warning threshold (°C).
    pub(super) fn temperature(handle: HANDLE) -> Reading {
        let (buf, returned) =
            query_property(handle, StorageDeviceTemperatureProperty).map_err(Some)?;
        if returned < std::mem::size_of::<STORAGE_TEMPERATURE_DATA_DESCRIPTOR>() {
            return Err(None);
        }
        // SAFETY: the buffer holds the descriptor the IOCTL wrote (1 KB, aligned).
        let d = unsafe { &*(buf.as_ptr() as *const STORAGE_TEMPERATURE_DATA_DESCRIPTOR) };
        if d.InfoCount == 0 {
            return Err(None);
        }
        plausible(
            i32::from(d.TemperatureInfo[0].Temperature),
            Some(i32::from(d.WarningTemperature)),
        )
    }

    /// The reading of a disk's thermometer.
    pub(super) fn thermometer(handle: HANDLE, thermometer: &mut Thermometer) -> Reading {
        match thermometer {
            Thermometer::Property => temperature(handle),
            Thermometer::HealthLog(log) => log
                .read(handle)
                .and_then(|(celsius, warning)| plausible(celsius, warning)),
        }
    }

    pub(super) fn describe(
        handle: HANDLE,
        index: u32,
        mut volumes: Vec<String>,
        capacity: &mut worker::Capacity,
    ) -> (DiskInfo, Option<u32>) {
        volumes.sort();
        let mut info = DiskInfo {
            index,
            instance: 0,
            model: String::new(),
            history_id: String::new(),
            size: 0,
            bus: "other",
            ssd: None,
            smart_failed: None,
            removable: false,
            volumes,
            driver: None,
        };

        if let Ok((buf, returned)) = query_property(handle, StorageDeviceProperty)
            .and_then(|(buf, returned)| {
                if returned >= std::mem::offset_of!(STORAGE_DEVICE_DESCRIPTOR, RawDeviceProperties)
                {
                    Ok((buf, returned))
                } else {
                    Err(13)
                }
            })
            .inspect_err(|code| failure("disk.identity", index, *code))
        {
            let desc = unsafe { &*(buf.as_ptr() as *const STORAGE_DEVICE_DESCRIPTOR) };
            let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr(), returned) };
            let string_at = |offset: u32| -> String {
                let o = offset as usize;
                if o == 0 || o >= raw.len() {
                    return String::new();
                }
                let end = raw[o..]
                    .iter()
                    .position(|&b| b == 0)
                    .map_or(raw.len(), |p| o + p);
                String::from_utf8_lossy(&raw[o..end]).trim().to_owned()
            };
            info.history_id = string_at(desc.SerialNumberOffset);
            let vendor = string_at(desc.VendorIdOffset);
            let product = string_at(desc.ProductIdOffset);
            let model = if vendor.is_empty() || product.starts_with(&vendor) {
                product
            } else {
                format!("{vendor} {product}")
            };
            if !model.is_empty() {
                info.model = model;
            }
            info.removable = desc.RemovableMedia != 0;
            info.bus = bus_name(desc.BusType.0 as u32);
        }

        if let Ok((buf, returned)) = query_property(handle, StorageDeviceSeekPenaltyProperty)
            && returned >= std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>()
        {
            let desc = unsafe { &*(buf.as_ptr() as *const DEVICE_SEEK_PENALTY_DESCRIPTOR) };
            info.ssd = Some(desc.IncursSeekPenalty == 0);
        }
        if info.bus == "nvme" {
            info.ssd = Some(true);
        }

        let error = match capacity.query(power_state(handle), || geometry(handle)) {
            Some(Ok(size)) => {
                info.size = size;
                None
            }
            Some(Err(code)) => {
                if !no_media(&info, Some(code)) {
                    failure("disk.geometry", index, code);
                }
                Some(code)
            }
            None => None,
        };
        (info, error)
    }

    pub(super) fn geometry(handle: HANDLE) -> Result<u64, u32> {
        let mut geo = AlignedBuf::with_capacity(256);
        let returned = ioctl(handle, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, None, &mut geo)?;
        if (returned as usize) < std::mem::offset_of!(DISK_GEOMETRY_EX, DiskSize) + 8 {
            return Err(13);
        }
        let g = unsafe { &*(geo.as_ptr() as *const DISK_GEOMETRY_EX) };
        Ok(g.DiskSize.max(0) as u64)
    }

    /// Maps physical disk number to the drive letters that live on it, with a
    /// bounded wait so a stalled drive letter cannot hang callers indefinitely.
    #[cfg(test)]
    pub(crate) fn volume_map() -> HashMap<u32, Vec<String>> {
        volume_probe::volume_map_bounded(Duration::from_secs(2))
    }

    pub(super) fn volume_disks(handle: HANDLE) -> Result<Vec<u32>, u32> {
        let mut buf = AlignedBuf::with_capacity(512);
        let returned =
            ioctl(handle, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, None, &mut buf)? as usize;
        let offset = std::mem::offset_of!(VOLUME_DISK_EXTENTS, Extents);
        if returned < offset || returned > buf.len() {
            return Err(13);
        }
        let ext = unsafe { &*(buf.as_ptr() as *const VOLUME_DISK_EXTENTS) };
        let count = ext.NumberOfDiskExtents as usize;
        let available = (returned - offset) / std::mem::size_of_val(&ext.Extents[0]);
        if count == 0 || count > available {
            return Err(13);
        }
        let extents = unsafe { std::slice::from_raw_parts(ext.Extents.as_ptr(), count) };
        extent_disks(extents)
    }

    /// The disks holding a volume's extents. Virtual drives that look local
    /// answer the query too: Dokan (Google Drive's drive letter) reports one
    /// extent and fills in nothing else, which reads as an empty extent on disk
    /// 0. Space on a disk has a length, so a volume with an empty extent is on
    /// none of them.
    pub(super) fn extent_disks(extents: &[DISK_EXTENT]) -> Result<Vec<u32>, u32> {
        if extents.iter().any(|extent| extent.ExtentLength <= 0) {
            return Err(13);
        }
        let mut disks: Vec<_> = extents.iter().map(|extent| extent.DiskNumber).collect();
        disks.sort_unstable();
        disks.dedup();
        Ok(disks)
    }
}

#[cfg(all(test, windows))]
use ops::extent_disks;
#[cfg(all(test, windows))]
use ops::temperature;
#[cfg(all(test, windows))]
use ops::volume_map;
#[cfg(windows)]
use ops::{describe, performance, thermometer, valid_performance, volume_disks, working};
#[cfg(windows)]
pub(crate) use volume_probe::volume_map_bounded;

// ---------------------------------------------------------------------------
// macOS collection (user-space only).
//
// Enumeration: `kern.disks` sysctl when the OS still provides it, else the
// whole-disk identifiers from `diskutil list -plist`. Details per disk come
// from `diskutil info -plist /dev/diskN`, converted to JSON via plutil.
// ponytail: tool-exec is the v1 fallback; enumeration is cached and only
// rescanned every 60 seconds because each disk costs a process spawn.
// Ceiling: IOKit IOBlockStorageDriver properties if a helper is approved.
//
// Synthetic disks (APFS containers, disk images) report
// `VirtualOrPhysical = "Virtual"` and are excluded, like the virtual
// entries the Windows discovery drops. Read/write throughput comes from
// the `IOBlockStorageDriver` service's `Statistics` dictionary
// (`Bytes (Read)` / `Bytes (Write)` cumulative counters, verified live
// on an M4 under macOS 27); the driver is matched to a BSD disk through
// its whole-disk `IOMedia` child (`BSD Name` / `BSD Unit`). The
// `Total Time (...)` statistics are nanoseconds, verified empirically
// (`examples/macos_disklatency_probe.rs`): under saturated sync-write
// load their delta gives a plausible per-operation latency while the
// microsecond reading is off by 1000x, and lifetime averages agree.
// `active` sums both directions over the interval (clamped to 100%;
// queued operations overlap, so the raw sum can exceed the wall time)
// and `response_ms` is the operations-weighted mean latency.
// top-level diskutil key: "Verified" / "Failing") is read into
// `DiskInfo::smart_failed` during the same enumeration, and an NVMe
// SMART log `TEMPERATURE` (kelvin, nested under
// `SMARTDeviceSpecificKeysMayVaryNotGuaranteed` on the internal drive)
// is cached for `DiskStats::temperature`; a missing or implausible
// value stays unknown, never guessed. `volumes` holds mount points (the macOS counterpart of
// drive letters) mapped from the `diskutil list` document.





/// Cumulative `IOBlockStorageDriver` `Statistics` counters for one
/// disk. Byte counters are required for a reading at all; the
/// operation and total-time counters are optional so a driver that
/// publishes only bytes still reports throughput.
#[cfg(test)]
#[derive(Clone, Copy)]
struct MacDiskCounters {
    read: u64,
    write: u64,
    read_ops: Option<u64>,
    write_ops: Option<u64>,
    /// `Total Time`, nanoseconds (empirically verified; see the
    /// macOS collection note above).
    read_total: Option<u64>,
    write_total: Option<u64>,
}

/// (`active` %, `response_ms`) between two cumulative readings.
/// `Total Time` is nanoseconds: summed over both directions it
/// exceeds the wall time under queued load, so the percentage clamps
/// at 100. Any counter that went backwards, or a missing total-time
/// counter, makes the affected value unknown; the latency also needs
/// both operation counters. No operations means a 0 ms response,
/// as on Windows.
#[cfg(test)]
fn macos_active_response(
    prev: &MacDiskCounters,
    now: &MacDiskCounters,
    secs: f64,
) -> (Option<f32>, Option<f32>) {
    let delta = |before: Option<u64>, after: Option<u64>| -> Option<u64> {
        after?.checked_sub(before?)
    };
    if !(secs.is_finite() && secs > 0.0) {
        return (None, None);
    }
    let Some(read_total) = delta(prev.read_total, now.read_total) else {
        return (None, None);
    };
    let Some(write_total) = delta(prev.write_total, now.write_total) else {
        return (None, None);
    };
    let total_ns = read_total as f64 + write_total as f64;
    let active = (total_ns / (secs * 1e9) * 100.0).clamp(0.0, 100.0);
    let active = active.is_finite().then_some(active as f32);
    let response = delta(prev.read_ops, now.read_ops)
        .zip(delta(prev.write_ops, now.write_ops))
        .and_then(|(read_ops, write_ops)| {
            let ops = read_ops + write_ops;
            let latency = if ops == 0 {
                0.0
            } else {
                total_ns / ops as f64 / 1e6
            };
            latency.is_finite().then_some(latency as f32)
        });
    (active, response)
}

// --- IOKit `IOBlockStorageDriver` statistics (hand FFI, no crates). ---
// Live-verified walk (M4, macOS 27.2): the driver service carries a
// `Statistics` dictionary; it carries no BSD properties itself. Its
// direct `IOMedia` child for the whole disk carries `Whole` (boolean),
// `BSD Name` (string, e.g. `disk0`) and `BSD Unit` (number).













/// The whole-disk identifier a partition identifier belongs to:
/// `disk0s2` -> `disk0`, `disk3s3s1` (a mounted snapshot) -> `disk3`.
#[cfg(test)]
fn macos_whole_disk_of(id: &str) -> String {
    let Some(rest) = id.strip_prefix("disk") else {
        return id.to_owned();
    };
    let digits: usize = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    // `disk<N>` optionally followed by `s<M>` segments (snapshots add
    // another): the whole disk is the first segment.
    let mut tail = &rest[digits..];
    while let Some(stripped) = tail.strip_prefix('s') {
        let segment: usize = stripped.bytes().take_while(|b| b.is_ascii_digit()).count();
        if segment == 0 {
            break;
        }
        tail = &stripped[segment..];
    }
    if tail.is_empty() && digits > 0 {
        format!("disk{}", &rest[..digits])
    } else {
        id.to_owned()
    }
}

/// Mount points per whole disk from a `diskutil list -plist` document.
/// Classic partitions carry their mount point in the top-level entry's
/// `Partitions` array; APFS volumes carry theirs under the container's
/// `APFSVolumes` (plus `MountedSnapshots`), attributed to the physical
/// disk through the container's `APFSPhysicalStores`. Entries that
/// cannot be attributed to a whole disk are skipped, never guessed.
#[cfg(test)]
fn macos_volumes_by_disk(
    list: &serde_json::Value,
) -> std::collections::HashMap<String, Vec<String>> {
    use serde_json::Value;
    let mut out: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut add = |disk: &str, mount: &str| {
        let mount = mount.trim();
        if mount.is_empty() {
            return;
        }
        let volumes = out.entry(disk.to_owned()).or_default();
        if !volumes.iter().any(|v| v == mount) {
            volumes.push(mount.to_owned());
        }
    };
    let Some(entries) = list
        .get("AllDisksAndPartitions")
        .and_then(Value::as_array)
    else {
        return out;
    };
    for entry in entries {
        let device = entry
            .get("DeviceIdentifier")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(mount) = entry.get("MountPoint").and_then(Value::as_str) {
            add(&macos_whole_disk_of(device), mount);
        }
        if let Some(partitions) = entry.get("Partitions").and_then(Value::as_array) {
            for partition in partitions {
                let part_id = partition
                    .get("DeviceIdentifier")
                    .and_then(Value::as_str)
                    .unwrap_or(device);
                if let Some(mount) = partition.get("MountPoint").and_then(Value::as_str) {
                    add(&macos_whole_disk_of(part_id), mount);
                }
            }
        }
        // APFS: the container's physical stores name the partition(s)
        // on the real disk; without one there is nothing to attribute.
        let disks: Vec<String> = entry
            .get("APFSPhysicalStores")
            .and_then(Value::as_array)
            .map(|stores| {
                stores
                    .iter()
                    .filter_map(|store| store.get("DeviceIdentifier").and_then(Value::as_str))
                    .map(|id| macos_whole_disk_of(id))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(volumes) = entry.get("APFSVolumes").and_then(Value::as_array) {
            for volume in volumes {
                let mut mounts: Vec<&str> = Vec::new();
                if let Some(mount) = volume.get("MountPoint").and_then(Value::as_str) {
                    mounts.push(mount);
                }
                if let Some(snaps) =
                    volume.get("MountedSnapshots").and_then(Value::as_array)
                {
                    for snap in snaps {
                        if let Some(mount) =
                            snap.get("SnapshotMountPoint").and_then(Value::as_str)
                        {
                            mounts.push(mount);
                        }
                    }
                }
                for disk in &disks {
                    for mount in &mounts {
                        add(disk, mount);
                    }
                }
            }
        }
    }
    out
}


/// The drive's SMART verdict as diskutil words it: `"Verified"` is not
/// failing, `"Failing"` predicts failure; anything else (unsupported,
/// absent) is unknown.
#[cfg(test)]
fn macos_smart_failed(status: Option<&str>) -> Option<bool> {
    match status {
        Some("Verified") => Some(false),
        Some("Failing") => Some(true),
        _ => None,
    }
}

/// Composite temperature °C from the NVMe SMART/Health log diskutil
/// nests under `SMARTDeviceSpecificKeysMayVaryNotGuaranteed`: its
/// `TEMPERATURE` field is in kelvin. An absent key, a non-number, or a
/// value outside a plausible range stays unknown.
#[cfg(test)]
fn macos_smart_temperature_c(info: &serde_json::Value) -> Option<f32> {
    let kelvin = info
        .get("SMARTDeviceSpecificKeysMayVaryNotGuaranteed")?
        .get("TEMPERATURE")?
        .as_u64()? as f32;
    let celsius = kelvin - 273.15;
    (celsius > 0.0 && celsius < 120.0).then_some(celsius)
}

/// `disk0` -> `Some(0)`; partitions (`disk0s1`) and other names -> `None`.
#[cfg(test)]
fn whole_disk_index(id: &str) -> Option<u32> {
    let digits = id.strip_prefix("disk")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// Maps a diskutil `BusProtocol` string onto the model's bus names.
/// ponytail: "Apple Fabric" is the internal Apple SSD transport, which
/// carries NVMe storage; mapping it to `nvme` is an inference from the
/// platform, the only mapping here that is not a literal name match.
#[cfg(test)]
fn protocol_bus(protocol: &str) -> &'static str {
    let p = protocol.to_ascii_lowercase();
    if p.contains("nvme") || p.contains("pci") || p.contains("apple fabric") {
        "nvme"
    } else if p.contains("usb") {
        "usb"
    } else if p.contains("sata") {
        "sata"
    } else if p.contains("scsi") {
        "scsi"
    } else if p.contains("ata") {
        "ata"
    } else if p.contains("secure digital") || p == "sd" {
        "sd"
    } else if p.contains("mmc") {
        "mmc"
    } else {
        "other"
    }
}

#[cfg(test)]
mod macos_tests {
    use super::{
        MacDiskCounters, macos_active_response, macos_smart_failed, macos_smart_temperature_c,
        macos_volumes_by_disk, macos_whole_disk_of, protocol_bus, whole_disk_index,
    };

    #[test]
    fn whole_disk_identifiers_parse_and_partitions_do_not() {
        assert_eq!(whole_disk_index("disk0"), Some(0));
        assert_eq!(whole_disk_index("disk12"), Some(12));
        assert_eq!(whole_disk_index("disk0s1"), None);
        assert_eq!(whole_disk_index("disk"), None);
        assert_eq!(whole_disk_index(""), None);
    }

    #[test]
    fn mount_points_map_to_their_whole_disk() {
        assert_eq!(macos_whole_disk_of("disk0s2"), "disk0");
        assert_eq!(macos_whole_disk_of("disk3s3s1"), "disk3");
        assert_eq!(macos_whole_disk_of("disk12"), "disk12");
        let list = serde_json::json!({
            "AllDisksAndPartitions": [
                {"DeviceIdentifier": "disk0", "Partitions": [
                    {"DeviceIdentifier": "disk0s1", "MountPoint": "/boot"},
                    {"DeviceIdentifier": "disk0s2"}
                ]},
                {"DeviceIdentifier": "disk3",
                 "APFSPhysicalStores": [{"DeviceIdentifier": "disk0s2"}],
                 "APFSVolumes": [
                    {"DeviceIdentifier": "disk3s1", "MountPoint": "/System/Volumes/Data"},
                    {"DeviceIdentifier": "disk3s2", "MountedSnapshots": [
                        {"SnapshotMountPoint": "/"}]}
                 ]}
            ]
        });
        let volumes = macos_volumes_by_disk(&list);
        assert_eq!(
            volumes.get("disk0").cloned(),
            Some(vec![
                "/boot".to_owned(),
                "/System/Volumes/Data".to_owned(),
                "/".to_owned()
            ])
        );
        assert!(!volumes.contains_key("disk3"));
    }

    #[test]
    fn bus_protocols_map_onto_model_names() {
        assert_eq!(protocol_bus("USB"), "usb");
        assert_eq!(protocol_bus("PCI-Express"), "nvme");
        assert_eq!(protocol_bus("Apple Fabric"), "nvme");
        assert_eq!(protocol_bus("SATA"), "sata");
        assert_eq!(protocol_bus(""), "other");
        assert_eq!(protocol_bus("Thunderbolt"), "other");
    }

    #[test]
    fn smart_status_words_map_to_the_failure_verdict() {
        assert_eq!(macos_smart_failed(Some("Verified")), Some(false));
        assert_eq!(macos_smart_failed(Some("Failing")), Some(true));
        assert_eq!(macos_smart_failed(Some("Not Supported")), None);
        assert_eq!(macos_smart_failed(None), None);
    }

    #[test]
    fn total_time_deltas_give_activity_and_latency_in_nanoseconds() {
        let prev = MacDiskCounters {
            read: 0,
            write: 0,
            read_ops: Some(100),
            write_ops: Some(100),
            read_total: Some(1_000_000_000),
            write_total: Some(1_000_000_000),
        };
        // 0.25 s of total time in 1 s, over 100 operations: 25% active,
        // 2.5 ms per operation.
        let now = MacDiskCounters {
            read_total: Some(1_250_000_000),
            write_ops: Some(200),
            ..MacDiskCounters { read_total: prev.read_total, ..prev }
        };
        let (active, response) = macos_active_response(&prev, &now, 1.0);
        assert_eq!(active, Some(25.0));
        assert_eq!(response, Some(2.5));

        // Queued operations overlap: the summed total time passes the
        // wall time and the percentage clamps at 100.
        let saturated = MacDiskCounters {
            read_total: Some(3_000_000_000),
            write_total: Some(3_000_000_000),
            ..prev
        };
        let (active, _) = macos_active_response(&prev, &saturated, 1.0);
        assert_eq!(active, Some(100.0));

        // No operations: a 0 ms response with a 0% activity.
        let (active, response) = macos_active_response(&prev, &prev, 1.0);
        assert_eq!(active, Some(0.0));
        assert_eq!(response, Some(0.0));

        // A counter that went backwards (reset) is unknown, and a
        // missing operation counter keeps activity but not latency.
        let reset = MacDiskCounters {
            read_total: Some(0),
            ..now
        };
        assert_eq!(macos_active_response(&prev, &reset, 1.0), (None, None));
        let no_ops = MacDiskCounters {
            read_ops: None,
            write_ops: None,
            ..now
        };
        assert_eq!(
            macos_active_response(&prev, &no_ops, 1.0),
            (Some(25.0), None)
        );
        assert_eq!(macos_active_response(&prev, &now, 0.0), (None, None));
    }

    #[test]
    fn smart_log_temperature_converts_from_kelvin() {
        let info = serde_json::json!({
            "SMARTStatus": "Verified",
            "SMARTDeviceSpecificKeysMayVaryNotGuaranteed": {"TEMPERATURE": 319}
        });
        let celsius = macos_smart_temperature_c(&info).unwrap();
        assert!((celsius - 45.85).abs() < 0.01, "{celsius}");
        // No nested log, a zero (unavailable) reading, or a non-number
        // stays unknown rather than becoming a guessed temperature.
        assert_eq!(macos_smart_temperature_c(&serde_json::json!({})), None);
        let zero = serde_json::json!({
            "SMARTDeviceSpecificKeysMayVaryNotGuaranteed": {"TEMPERATURE": 0}
        });
        assert_eq!(macos_smart_temperature_c(&zero), None);
        let text = serde_json::json!({
            "SMARTDeviceSpecificKeysMayVaryNotGuaranteed": {"TEMPERATURE": "319"}
        });
        assert_eq!(macos_smart_temperature_c(&text), None);
    }
}
