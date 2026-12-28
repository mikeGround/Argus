//! NVIDIA cards through the driver's own library, `libnvidia-ml.so.1`: what
//! `nvidia-smi` shows, without starting it. Absent without the driver.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::time::{Duration, Instant};

#[path = "../../nvml/slowdown.rs"]
mod slowdown;

use crate::hardware::{GpuDetails, GpuPolicy};

type Device = *mut c_void;
type Return = i32;
const SUCCESS: Return = 0;

type Number = unsafe extern "C" fn(Device, *mut u32) -> Return;
type Kind = unsafe extern "C" fn(Device, u32, *mut u32) -> Return;
type Text = unsafe extern "C" fn(Device, *mut c_char, u32) -> Return;
type Pair = unsafe extern "C" fn(Device, *mut [u32; 2]) -> Return;
type Codec = unsafe extern "C" fn(Device, *mut u32, *mut u32) -> Return;
type Wide = unsafe extern "C" fn(Device, *mut u64) -> Return;
type MemoryQuery = unsafe extern "C" fn(Device, *mut Memory) -> Return;
type Versioned = unsafe extern "C" fn(Device, *mut [i32; 2]) -> Return;
type FanRpm = unsafe extern "C" fn(Device, *mut [u32; 3]) -> Return;
type Fields = unsafe extern "C" fn(Device, i32, *mut Field) -> Return;
type Running = unsafe extern "C" fn(Device, *mut u32, *mut Process) -> Return;
type Utilization = unsafe extern "C" fn(Device, *mut Sample, *mut u32, u64) -> Return;

/// `nvmlMemory_v2_t`: unlike the first version it does not count what the
/// driver keeps for itself as used.
#[repr(C)]
struct Memory {
    version: u32,
    total: u64,
    reserved: u64,
    free: u64,
    used: u64,
}

/// `nvmlProcessInfo_t`, as the `_v3` queries fill it.
#[repr(C)]
#[derive(Clone, Default)]
struct Process {
    pid: u32,
    used: u64,
    instances: [u32; 2],
}

/// `nvmlProcessUtilizationSample_t`.
#[repr(C)]
#[derive(Clone, Default)]
struct Sample {
    pid: u32,
    timestamp: u64,
    core: u32,
    memory: u32,
    encoder: u32,
    decoder: u32,
}

/// `nvmlFieldValue_t`.
#[repr(C)]
#[derive(Default)]
struct Field {
    id: u32,
    scope: u32,
    timestamp: i64,
    latency: i64,
    kind: i32,
    status: i32,
    value: u64,
}

impl Field {
    fn new(id: u32) -> Self {
        Self {
            id,
            status: -1,
            ..Default::default()
        }
    }

    /// The unsigned kinds, the only ones the fields asked for have.
    fn count(&self) -> Option<u64> {
        match (self.status, self.kind) {
            (SUCCESS, 1 | 2) => Some(u64::from(self.value as u32)),
            (SUCCESS, 3) => Some(self.value),
            _ => None,
        }
    }
}

/// `nvmlPciInfo_t`, as `nvmlDeviceGetPciInfo_v3` fills it.
#[repr(C)]
#[derive(Default)]
struct PciInfo {
    bus_id_legacy: [u8; 16],
    domain: u32,
    bus: u32,
    device: u32,
    pci_device_id: u32,
    pci_sub_system_id: u32,
    bus_id: [u8; 32],
}

/// The library, loaded once and never unloaded.
struct Library(*mut c_void);

impl Library {
    fn open() -> Option<Self> {
        let library = unsafe { libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_LAZY) };
        (!library.is_null()).then_some(Self(library))
    }

    /// An export as the function type it is documented with.
    unsafe fn export<F: Copy>(&self, name: &CStr) -> Option<F> {
        const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
        let export = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        (!export.is_null()).then(|| unsafe { std::mem::transmute_copy(&export) })
    }
}

struct Queries {
    name: Option<Text>,
    utilization: Option<Pair>,
    encoder: Option<Codec>,
    decoder: Option<Codec>,
    memory: Option<MemoryQuery>,
    temperature: Option<Kind>,
    threshold: Option<Kind>,
    margin: Option<Versioned>,
    clock: Option<Kind>,
    clock_max: Option<Kind>,
    fan_percent: Option<Number>,
    fan_rpm: Option<FanRpm>,
    power: Option<Number>,
    power_limit: Option<Number>,
    generation: Option<Number>,
    width: Option<Number>,
    replays: Option<Number>,
    reasons: Option<Wide>,
    fields: Option<Fields>,
    throughput: Option<Kind>,
    graphics: Option<Running>,
    compute: Option<Running>,
    processes: Option<Utilization>,
}

struct Card {
    /// The PCI address as sysfs spells it.
    address: String,
    device: Device,
    /// The newest process sample seen, µs.
    seen: u64,
    slowdown: slowdown::Counters,
}

/// The GPU's engines, in the order of `Reading::engines`.
pub(super) const ENGINES: [&str; 3] = ["3D", "Video Encode", "Video Decode"];

#[derive(Default)]
pub(super) struct Reading {
    pub name: Option<String>,
    pub engines: [Option<f32>; 3],
    pub memory_total: Option<u64>,
    pub memory_used: Option<u64>,
    pub temperature: Option<f32>,
    pub temperature_max: Option<f32>,
    pub clock: Option<f32>,
    pub clock_max: Option<f32>,
    pub memory_clock: Option<f32>,
    pub fan_rpm: Option<u32>,
    pub watts: Option<f32>,
    pub watts_limit: Option<f32>,
    pub details: GpuDetails,
    /// By PID: use of each engine, percent, and memory, bytes.
    pub processes: HashMap<u32, ([f32; 3], u64)>,
}

pub(super) struct Nvml {
    queries: Queries,
    cards: Vec<Card>,
    shutdown: Option<unsafe extern "C" fn() -> Return>,
    pub driver: Option<String>,
}

// NVML may be called from any thread, and its handles are process-wide.
unsafe impl Send for Nvml {}

impl Drop for Nvml {
    /// Lets the driver close the cards: open, they never power down.
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown {
            unsafe { shutdown() };
        }
    }
}

fn text(bytes: &[u8]) -> Option<String> {
    let text = CStr::from_bytes_until_nul(bytes).ok()?.to_str().ok()?;
    (!text.is_empty()).then(|| text.to_owned())
}

impl Nvml {
    /// Starts NVML, which wakes every NVIDIA card.
    pub fn start() -> Option<Self> {
        let library = Library::open()?;
        unsafe {
            let init: unsafe extern "C" fn() -> Return = library.export(c"nvmlInit_v2")?;
            let count: unsafe extern "C" fn(*mut u32) -> Return =
                library.export(c"nvmlDeviceGetCount_v2")?;
            let by_index: unsafe extern "C" fn(u32, *mut Device) -> Return =
                library.export(c"nvmlDeviceGetHandleByIndex_v2")?;
            let pci: unsafe extern "C" fn(Device, *mut PciInfo) -> Return =
                library.export(c"nvmlDeviceGetPciInfo_v3")?;
            let version: Option<unsafe extern "C" fn(*mut u8, u32) -> Return> =
                library.export(c"nvmlSystemGetDriverVersion");
            let status = init();
            if status != SUCCESS {
                crate::diagnostics::warn("gpu.nvml", format!("initialization status {status}"));
                return None;
            }
            // From here on dropping it shuts NVML down again.
            let mut nvml = Self {
                shutdown: library.export(c"nvmlShutdown"),
                cards: Vec::new(),
                driver: version.and_then(|version| {
                    let mut buffer = [0; 96];
                    (version(buffer.as_mut_ptr(), 80) == SUCCESS).then(|| text(&buffer))?
                }),
                queries: Queries {
                    name: library.export(c"nvmlDeviceGetName"),
                    utilization: library.export(c"nvmlDeviceGetUtilizationRates"),
                    encoder: library.export(c"nvmlDeviceGetEncoderUtilization"),
                    decoder: library.export(c"nvmlDeviceGetDecoderUtilization"),
                    memory: library.export(c"nvmlDeviceGetMemoryInfo_v2"),
                    temperature: library.export(c"nvmlDeviceGetTemperature"),
                    threshold: library.export(c"nvmlDeviceGetTemperatureThreshold"),
                    margin: library.export(c"nvmlDeviceGetMarginTemperature"),
                    clock: library.export(c"nvmlDeviceGetClockInfo"),
                    clock_max: library.export(c"nvmlDeviceGetMaxClockInfo"),
                    fan_percent: library.export(c"nvmlDeviceGetFanSpeed"),
                    fan_rpm: library.export(c"nvmlDeviceGetFanSpeedRPM"),
                    power: library.export(c"nvmlDeviceGetPowerUsage"),
                    power_limit: library.export(c"nvmlDeviceGetEnforcedPowerLimit"),
                    generation: library.export(c"nvmlDeviceGetCurrPcieLinkGeneration"),
                    width: library.export(c"nvmlDeviceGetCurrPcieLinkWidth"),
                    replays: library.export(c"nvmlDeviceGetPcieReplayCounter"),
                    reasons: library
                        .export(c"nvmlDeviceGetCurrentClocksEventReasons")
                        .or_else(|| library.export(c"nvmlDeviceGetCurrentClocksThrottleReasons")),
                    fields: library.export(c"nvmlDeviceGetFieldValues"),
                    throughput: library.export(c"nvmlDeviceGetPcieThroughput"),
                    graphics: library.export(c"nvmlDeviceGetGraphicsRunningProcesses_v3"),
                    compute: library.export(c"nvmlDeviceGetComputeRunningProcesses_v3"),
                    processes: library.export(c"nvmlDeviceGetProcessUtilization"),
                },
            };
            let mut cards = 0;
            if count(&mut cards) != SUCCESS || cards > 64 {
                return None;
            }
            for index in 0..cards {
                let mut device = std::ptr::null_mut();
                let mut info = PciInfo::default();
                if by_index(index, &mut device) != SUCCESS || pci(device, &mut info) != SUCCESS {
                    continue;
                }
                let Some(function) = text(&info.bus_id)
                    .and_then(|id| u32::from_str_radix(id.rsplit_once('.')?.1, 16).ok())
                else {
                    continue;
                };
                nvml.cards.push(Card {
                    address: format!(
                        "{:04x}:{:02x}:{:02x}.{function:x}",
                        info.domain, info.bus, info.device
                    ),
                    device,
                    seen: 0,
                    slowdown: Default::default(),
                });
            }
            Some(nvml)
        }
    }

    pub fn read(&mut self, address: &str) -> Option<Reading> {
        let card = self.cards.iter_mut().find(|card| card.address == address)?;
        let (device, q) = (card.device, &self.queries);
        let number = |query: Option<Number>| {
            let mut value = 0;
            (unsafe { query?(device, &mut value) } == SUCCESS).then_some(value)
        };
        let of = |query: Option<Kind>, kind: u32| {
            let mut value = 0;
            (unsafe { query?(device, kind, &mut value) } == SUCCESS).then_some(value)
        };
        let codec = |query: Option<Codec>| {
            let (mut value, mut period) = (0, 0);
            (unsafe { query?(device, &mut value, &mut period) } == SUCCESS && value <= 100)
                .then_some(value as f32)
        };
        let celsius =
            |value: Option<u32>| value.filter(|c| (1..=160).contains(c)).map(|c| c as f32);
        let mhz = |value: Option<u32>| value.map(|mhz| mhz as f32);
        let watts = |value: Option<u32>| {
            value
                .filter(|mw| *mw <= 2_000_000)
                .map(|mw| mw as f32 / 1000.)
        };
        let mut rates = [0; 2];
        let rates = q
            .utilization
            .filter(|query| unsafe { query(device, &mut rates) } == SUCCESS)
            .map(|_| rates.map(|percent| percent.min(100) as f32));
        let mut memory = Memory {
            version: size_of::<Memory>() as u32 | 2 << 24,
            total: 0,
            reserved: 0,
            free: 0,
            used: 0,
        };
        let memory = q
            .memory
            .filter(|query| unsafe { query(device, &mut memory) } == SUCCESS)
            .map(|_| memory);
        let mut mask = 0;
        let mask = q
            .reasons
            .filter(|query| unsafe { query(device, &mut mask) } == SUCCESS)
            .map(|_| mask);
        let mut reading = Reading {
            name: q.name.and_then(|query| {
                let mut buffer = [0u8; 97];
                (unsafe { query(device, buffer.as_mut_ptr().cast(), 96) } == SUCCESS)
                    .then(|| text(&buffer))?
            }),
            engines: [
                rates.map(|[core, _]| core),
                codec(q.encoder),
                codec(q.decoder),
            ],
            memory_total: memory.as_ref().map(|memory| memory.total),
            memory_used: memory.as_ref().map(|memory| memory.used),
            temperature: celsius(of(q.temperature, 0)),
            temperature_max: celsius(of(q.threshold, 3)),
            clock: mhz(of(q.clock, 0)),
            clock_max: mhz(of(q.clock_max, 0)),
            memory_clock: mhz(of(q.clock, 2)),
            fan_rpm: q.fan_rpm.and_then(|query| {
                // `nvmlFanSpeedInfo_v1_t`: version, fan, speed.
                let mut fan = [12 | 1 << 24, 0, 0];
                (unsafe { query(device, &mut fan) } == SUCCESS).then_some(fan[2])
            }),
            watts: watts(number(q.power)),
            watts_limit: watts(number(q.power_limit)).filter(|watts| *watts > 0.),
            details: GpuDetails {
                fan_percent: number(q.fan_percent).map(|percent| percent as f32),
                memory_activity: rates.map(|[_, memory]| memory),
                policy: mask.map(GpuPolicy::Nvml),
                generation: number(q.generation).filter(|n| (1..=7).contains(n)),
                lanes: number(q.width).filter(|lanes| (1..=32).contains(lanes)),
                replays: number(q.replays),
                thermal_margin_c: q.margin.and_then(|query| {
                    // `nvmlMarginTemperature_v1_t`: version, degrees.
                    let mut margin = [8 | 1 << 24, 0];
                    (unsafe { query(device, &mut margin) } == SUCCESS)
                        .then_some(margin[1] as f32)
                        .filter(|c| (-50.0..=150.).contains(c))
                }),
                ..Default::default()
            },
            processes: HashMap::new(),
        };
        if let Some(query) = q.fields {
            // Average and instant power, memory temperature, then the time
            // each reason held the clocks down.
            let [a, b, c, d] = slowdown::FIELDS;
            let mut fields = [185, 186, 82, a, b, c, d].map(Field::new);
            if unsafe { query(device, fields.len() as i32, fields.as_mut_ptr()) } == SUCCESS {
                let details = &mut reading.details;
                let small = |field: &Field| field.count().and_then(|n| u32::try_from(n).ok());
                details.average_watts = watts(small(&fields[0]));
                details.instant_watts = watts(small(&fields[1]));
                details.memory_c = celsius(small(&fields[2]));
                details.slowdown = card.slowdown.update(
                    Instant::now(),
                    mask,
                    [3, 4, 5, 6].map(|index| fields[index].count()),
                );
            }
        }
        for query in [q.graphics, q.compute].into_iter().flatten() {
            for process in running(device, query) {
                // A process that draws and computes is in both lists, with
                // all its memory in each. An unknown size is all ones.
                let used = if process.used == u64::MAX {
                    0
                } else {
                    process.used
                };
                let entry = reading.processes.entry(process.pid).or_default();
                entry.1 = entry.1.max(used);
            }
        }
        if let Some(query) = q.processes {
            let samples = samples(device, query, card.seen);
            card.seen = samples
                .iter()
                .map(|sample| sample.timestamp)
                .fold(card.seen, u64::max);
            for (pid, engines) in average(&samples) {
                reading.processes.entry(pid).or_default().0 = engines;
            }
        }
        Some(reading)
    }

    /// Kilobytes per second sent to and received from the card. The driver
    /// watches the link for 20 ms for each.
    pub fn throughput(&self, address: &str) -> Option<[Option<u32>; 2]> {
        let card = self.cards.iter().find(|card| card.address == address)?;
        let query = self.queries.throughput?;
        Some([0, 1].map(|direction| {
            let mut value = 0;
            (unsafe { query(card.device, direction, &mut value) } == SUCCESS).then_some(value)
        }))
    }
}

fn running(device: Device, query: Running) -> Vec<Process> {
    // Room for the processes that start between the two calls.
    let mut count = 0;
    unsafe { query(device, &mut count, std::ptr::null_mut()) };
    let mut list = vec![Process::default(); count.min(4096) as usize + 16];
    let mut count = list.len() as u32;
    if unsafe { query(device, &mut count, list.as_mut_ptr()) } != SUCCESS {
        return Vec::new();
    }
    list.truncate(count as usize);
    list
}

/// The samples the driver took since `seen`; the first time, those of the
/// last second.
fn samples(device: Device, query: Utilization, seen: u64) -> Vec<Sample> {
    let recent = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(Duration::from_secs(1))
        .as_micros() as u64;
    let since = if seen == 0 { recent } else { seen };
    let mut count = 0;
    unsafe { query(device, std::ptr::null_mut(), &mut count, since) };
    if count == 0 {
        return Vec::new();
    }
    let mut list = vec![Sample::default(); count.min(4096) as usize + 16];
    let mut count = list.len() as u32;
    // Without any new sample the driver answers "not found".
    if unsafe { query(device, list.as_mut_ptr(), &mut count, since) } != SUCCESS {
        return Vec::new();
    }
    list.truncate(count as usize);
    list
}

/// Each process's mean use of the engines over its samples.
fn average(samples: &[Sample]) -> HashMap<u32, [f32; 3]> {
    let mut sums: HashMap<u32, ([f32; 3], f32)> = HashMap::new();
    for sample in samples {
        let (sum, count) = sums.entry(sample.pid).or_default();
        for (sum, value) in sum
            .iter_mut()
            .zip([sample.core, sample.encoder, sample.decoder])
        {
            *sum += value.min(100) as f32;
        }
        *count += 1.;
    }
    sums.into_iter()
        .map(|(pid, (sum, count))| (pid, sum.map(|sum| sum / count)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_have_the_librarys_layout() {
        assert_eq!(size_of::<Memory>(), 40);
        assert_eq!(size_of::<Process>(), 24);
        assert_eq!(size_of::<Sample>(), 32);
        assert_eq!(size_of::<Field>(), 40);
        assert_eq!(size_of::<PciInfo>(), 68);
    }

    #[test]
    fn a_processs_samples_are_averaged() {
        let sample = |pid, core, encoder| Sample {
            pid,
            core,
            encoder,
            ..Default::default()
        };
        let use_of = average(&[sample(7, 30, 0), sample(8, 5, 90), sample(7, 50, 10)]);
        assert_eq!(use_of[&7], [40., 5., 0.]);
        assert_eq!(use_of[&8], [5., 90., 0.]);
    }
}
