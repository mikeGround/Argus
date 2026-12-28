//! GPUs: the cards from `/sys/class/drm`, their readings from the driver
//! (sysfs, or NVML for NVIDIA), and each process's share of them.
//!
//! One thread asks the drivers, whose calls can block. A sample waits for it
//! briefly and goes on with the previous reading when it is not done. A card
//! that has powered down is not asked anything, since that would wake it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod fdinfo;
mod nvml;

use super::{device_display_name, parse_hex, read, read_trimmed, read_u64};
use crate::gpu_process::{ProcessGpu, ProcessGpuEngine};
use crate::hardware::{GpuDetails, GpuInfo, GpuPowerSource, GpuStats, GpuUtilSource};

const NVIDIA: u32 = 0x10de;
const AMD: u32 = 0x1002;
const INTEL: u32 = 0x8086;
/// How long a sample waits for the drivers.
const WAIT: Duration = Duration::from_millis(50);
/// Past this a reading says nothing about now: the driver hangs.
const STALE_AFTER: Duration = Duration::from_secs(10);
/// Cards come and go with docks; the list is looked at this often.
const RESCAN: Duration = Duration::from_secs(10);
/// PCIe traffic takes the driver 40 ms to measure.
const THROUGHPUT_EVERY: Duration = Duration::from_secs(2);
/// How long an NVIDIA card that may power down has to be idle before Argus
/// lets go of it, and then leaves it alone.
const IDLE_BEFORE_RELEASE: Duration = Duration::from_secs(10);
const RELEASED_FOR: Duration = Duration::from_secs(20);

/// A PCI address (`0000:01:00.0`) as the number the model names an adapter by.
fn adapter_id(address: &str) -> Option<u64> {
    let (domain, rest) = address.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (device, function) = rest.split_once('.')?;
    let part = |text| u64::from_str_radix(text, 16).ok();
    Some(part(domain)? << 32 | part(bus)? << 16 | part(device)? << 8 | part(function)?)
}

struct Card {
    /// `/sys/class/drm/card0`.
    node: PathBuf,
    /// The PCI device's folder.
    device: PathBuf,
    address: String,
    id: u64,
    vendor: u32,
    info: Arc<GpuInfo>,
}

impl Card {
    fn suspended(&self) -> bool {
        read(&self.device, "power/runtime_status").is_some_and(|status| status == "suspended")
    }

    /// The kernel may power the card down while nothing uses it.
    fn may_suspend(&self) -> bool {
        read(&self.device, "power/control").is_some_and(|control| control == "auto")
    }

    /// Graphics that share the processor's memory.
    fn integrated(&self) -> bool {
        self.info.intel_integrated || (self.vendor != NVIDIA && self.info.dedicated_total == 0)
    }
}

fn number(folder: &Path, name: &str) -> Option<u64> {
    read_u64(folder.join(name).to_str()?)
}

fn cards() -> Vec<Card> {
    let mut nodes: Vec<(u32, PathBuf)> = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let index = entry.file_name().to_str()?.strip_prefix("card")?.parse();
            Some((index.ok()?, entry.path()))
        })
        .collect();
    nodes.sort_unstable();
    nodes
        .into_iter()
        .filter_map(|(_, node)| {
            // Virtual displays have no PCI device behind them.
            let device = std::fs::canonicalize(node.join("device")).ok()?;
            let address = device.file_name()?.to_str()?.to_owned();
            let id = adapter_id(&address)?;
            let vendor = parse_hex(&read(&device, "vendor")?)?;
            let model = parse_hex(&read(&device, "device")?)?;
            let driver = std::fs::read_link(device.join("driver")).ok();
            let version = driver.and_then(|driver| {
                let module = driver.file_name()?.to_str()?.replace('-', "_");
                read_trimmed(&format!("/sys/module/{module}/version"))
            });
            let dedicated = number(&device, "mem_info_vram_total").unwrap_or(0);
            let name = device_display_name(node.join("device").to_str()?).unwrap_or_else(|| {
                let vendor = match vendor {
                    NVIDIA => "NVIDIA",
                    AMD => "AMD",
                    INTEL => "Intel",
                    _ => "GPU",
                };
                format!("{vendor} {model:04X}")
            });
            let engines = match vendor {
                NVIDIA => nvml::ENGINES.as_slice(),
                _ => fdinfo::ENGINES.as_slice(),
            };
            let info = GpuInfo {
                id: id.to_string(),
                history_id: Some(format!("PCI {vendor:04X}:{model:04X} {address}")),
                name,
                dedicated_total: dedicated,
                shared_total: number(&device, "mem_info_gtt_total").unwrap_or(0),
                engines: engines.iter().map(|&engine| engine.to_owned()).collect(),
                intel_integrated: vendor == INTEL && address.ends_with(":00:02.0"),
                driver_version: version,
                ..Default::default()
            };
            Some(Card {
                node,
                device,
                address,
                id,
                vendor,
                info: Arc::new(info),
            })
        })
        .collect()
}

/// The clock in use in an amdgpu `pp_dpm_*` table (`1: 2100Mhz *`), and the
/// highest one.
fn dpm_clock(table: &str) -> (Option<f32>, Option<f32>) {
    let mhz = |line: &str| {
        let value = line.split_once(':')?.1.trim();
        let digits = value.find(|c: char| !c.is_ascii_digit())?;
        value[..digits].parse::<f32>().ok()
    };
    let current = table.lines().find(|line| line.contains('*'));
    let highest = table.lines().filter_map(mhz).max_by(f32::total_cmp);
    (current.and_then(mhz), highest)
}

fn hwmon(device: &Path) -> Option<PathBuf> {
    let mut found = std::fs::read_dir(device.join("hwmon")).ok()?;
    Some(found.next()?.ok()?.path())
}

/// What amdgpu, i915, xe and nouveau publish in the card's folders.
fn driver_reading(card: &Card) -> GpuStats {
    let mut stats = GpuStats {
        info: card.info.clone(),
        engines: vec![0.; card.info.engines.len()],
        util_source: GpuUtilSource::Linux,
        dedicated_used: number(&card.device, "mem_info_vram_used").unwrap_or(0),
        shared_used: number(&card.device, "mem_info_gtt_used").unwrap_or(0),
        ..Default::default()
    };
    if let Some(busy) = number(&card.device, "gpu_busy_percent") {
        stats.util = busy.min(100) as f32;
        stats.engines[0] = stats.util;
    }
    let mut details = GpuDetails {
        memory_activity: number(&card.device, "mem_busy_percent").map(|busy| busy as f32),
        ..Default::default()
    };
    if let Some(sensors) = hwmon(&card.device) {
        for index in 1..=4 {
            let Some(celsius) = number(&sensors, &format!("temp{index}_input"))
                .map(|milli| milli as f32 / 1000.)
                .filter(|celsius| (1.0..=160.).contains(celsius))
            else {
                continue;
            };
            match read(&sensors, &format!("temp{index}_label")).as_deref() {
                Some("junction") => details.hotspot_c = Some(celsius),
                Some("mem" | "vram") => details.memory_c = Some(celsius),
                _ if stats.temperature.is_none() => stats.temperature = Some(celsius),
                _ => {}
            }
        }
        stats.fan_rpm = number(&sensors, "fan1_input").map(|rpm| rpm as u32);
        details.fan_percent = number(&sensors, "pwm1").map(|pwm| pwm as f32 / 2.55);
        let watts = |name: &str| number(&sensors, name).map(|microwatts| microwatts as f32 / 1e6);
        if card.vendor == AMD {
            stats.board_power = watts("power1_average").or_else(|| watts("power1_input"));
            stats.board_power_limit = watts("power1_cap").filter(|limit| *limit > 0.);
            // The chip's own power: the card's other parts are not measured.
            stats.power_source = stats.board_power.map(|_| GpuPowerSource::AdlChip);
        }
        stats.voltage_mv = number(&sensors, "in0_input").map(|mv| mv as u32);
    }
    if let Some(table) = read(&card.device, "pp_dpm_sclk") {
        (stats.clock_mhz, stats.clock_max_mhz) = dpm_clock(&table);
    }
    if let Some(table) = read(&card.device, "pp_dpm_mclk") {
        stats.memory_clock_mhz = dpm_clock(&table).0;
    }
    if card.vendor == INTEL {
        // i915, then xe.
        let clock = |old: &str, new: &str| {
            number(&card.node, old)
                .or_else(|| number(&card.device, &format!("tile0/gt0/freq0/{new}")))
                .map(|mhz| mhz as f32)
        };
        stats.clock_mhz = clock("gt_act_freq_mhz", "act_freq");
        stats.clock_max_mhz = clock("gt_RP0_freq_mhz", "rp0_freq");
    }
    details.generation =
        read(&card.device, "current_link_speed").and_then(|speed| super::pcie_generation(&speed));
    details.lanes = number(&card.device, "current_link_width").map(|lanes| lanes as u32);
    if card.integrated() {
        // The link of a device inside the processor is not a real one.
        (details.generation, details.lanes) = (None, None);
    }
    stats.details = Some(Arc::new(details));
    stats
}

fn nvidia_reading(card: &Card, driver: Option<&str>, reading: nvml::Reading) -> GpuStats {
    let info = GpuInfo {
        name: reading.name.unwrap_or_else(|| card.info.name.clone()),
        dedicated_total: reading.memory_total.unwrap_or(0),
        temperature_max: reading.temperature_max,
        driver_version: driver
            .map(str::to_owned)
            .or_else(|| card.info.driver_version.clone()),
        ..GpuInfo::clone(&card.info)
    };
    let engines = reading.engines.map(|engine| engine.unwrap_or(0.));
    GpuStats {
        info: Arc::new(info),
        util: engines.into_iter().fold(0., f32::max),
        util_source: GpuUtilSource::Nvml,
        engines: engines.to_vec(),
        dedicated_used: reading.memory_used.unwrap_or(0),
        temperature: reading.temperature,
        fan_rpm: reading.fan_rpm,
        power: reading
            .watts
            .zip(reading.watts_limit)
            .map(|(watts, limit)| watts / limit * 100.),
        power_source: reading.watts.map(|_| GpuPowerSource::Nvml),
        board_power: reading.watts,
        board_power_limit: reading.watts_limit,
        clock_mhz: reading.clock,
        clock_max_mhz: reading.clock_max,
        memory_clock_mhz: reading.memory_clock,
        details: Some(Arc::new(reading.details)),
        ..Default::default()
    }
}

/// The drivers' readings of one moment.
#[derive(Clone, Default)]
pub(crate) struct GpuReading {
    pub started: Option<Instant>,
    pub gpus: Vec<GpuStats>,
    pub processes: HashMap<u32, ProcessGpu>,
    /// Whether some driver tells processes' own and shared GPU memory.
    pub memory: [bool; 2],
}

fn add_usage(
    processes: &mut HashMap<u32, ProcessGpu>,
    pid: u32,
    adapter: u64,
    engines: &[(&'static str, f32)],
    [dedicated, shared]: [u64; 2],
) {
    let usage = processes.entry(pid).or_default();
    *usage.dedicated.get_or_insert(0) += dedicated;
    *usage.shared.get_or_insert(0) += shared;
    for (node, &(name, util)) in engines.iter().enumerate() {
        if util <= 0. {
            continue;
        }
        let name: Arc<str> = name.into();
        if util > usage.util {
            usage.util = util;
            usage.engine = Some((adapter, name.clone()));
        }
        usage.engines.push(ProcessGpuEngine {
            luid: adapter,
            physical: 0,
            node: node as u32,
            name,
            util,
        });
    }
}

struct Reader {
    cards: Vec<Card>,
    scanned: Instant,
    nvml: Option<nvml::Nvml>,
    /// When NVML may be started (again).
    nvml_from: Instant,
    busy_at: Instant,
    clients: fdinfo::Clients,
    throughput: HashMap<u64, [Option<u32>; 2]>,
    throughput_at: Option<Instant>,
}

impl Reader {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            cards: cards(),
            scanned: now,
            nvml: None,
            nvml_from: now,
            busy_at: now,
            clients: Default::default(),
            throughput: HashMap::new(),
            throughput_at: None,
        }
    }

    /// Starts NVML while a card is awake, and lets go of it when every card
    /// is idle and at least one could power down without Argus.
    fn hold_nvml(&mut self, now: Instant) {
        let nvidia = || self.cards.iter().filter(|card| card.vendor == NVIDIA);
        if self.nvml.is_some() {
            if now.duration_since(self.busy_at) > IDLE_BEFORE_RELEASE
                && nvidia().any(Card::may_suspend)
            {
                self.nvml = None;
                self.nvml_from = now + RELEASED_FOR;
            }
        } else if now >= self.nvml_from && nvidia().any(|card| !card.suspended()) {
            self.nvml = nvml::Nvml::start();
            self.busy_at = now;
            // Without a working driver, not again and again.
            self.nvml_from = now + Duration::from_secs(60);
        }
    }

    fn read(&mut self) -> GpuReading {
        let now = Instant::now();
        if now.duration_since(self.scanned) >= RESCAN {
            let found = cards();
            if found
                .iter()
                .map(|card| card.id)
                .ne(self.cards.iter().map(|card| card.id))
            {
                // Handles of a card that was removed are not valid any more.
                self.nvml = None;
                self.nvml_from = now;
            }
            self.cards = found;
            self.scanned = now;
        }
        self.hold_nvml(now);
        let mut out = GpuReading {
            started: Some(now),
            ..Default::default()
        };
        for card in &self.cards {
            let low_power = card.suspended();
            if low_power {
                out.gpus.push(GpuStats {
                    info: card.info.clone(),
                    engines: vec![0.; card.info.engines.len()],
                    low_power,
                    ..Default::default()
                });
                continue;
            }
            if card.vendor != NVIDIA {
                out.gpus.push(driver_reading(card));
                continue;
            }
            let Some((nvml, mut reading)) = self
                .nvml
                .as_mut()
                .and_then(|nvml| nvml.read(&card.address).map(|reading| (nvml, reading)))
            else {
                // nouveau, or a card let go of so that it can power down.
                let mut stats = driver_reading(card);
                stats.low_power = self.nvml.is_none() && card.may_suspend();
                out.gpus.push(stats);
                continue;
            };
            out.memory[0] = true;
            for (&pid, &(engines, memory)) in &reading.processes {
                let engines: Vec<_> = nvml::ENGINES.into_iter().zip(engines).collect();
                add_usage(&mut out.processes, pid, card.id, &engines, [memory, 0]);
            }
            if reading.engines.iter().flatten().any(|util| *util > 0.) {
                self.busy_at = now;
            }
            if let Some([sent, received]) = self.throughput.get(&card.id) {
                reading.details.tx_kbps = *sent;
                reading.details.rx_kbps = *received;
            }
            out.gpus
                .push(nvidia_reading(card, nvml.driver.as_deref(), reading));
        }
        let others: HashMap<&str, &Card> = self
            .cards
            .iter()
            .filter(|card| card.vendor != NVIDIA)
            .map(|card| (card.address.as_str(), card))
            .collect();
        if !others.is_empty() {
            out.memory = [true, true];
            for usage in self.clients.sample(now) {
                let Some(card) = others.get(usage.address.as_str()) else {
                    continue;
                };
                let memory = if card.integrated() {
                    [0, usage.dedicated + usage.shared]
                } else {
                    [usage.dedicated, usage.shared]
                };
                let engines: Vec<_> = fdinfo::ENGINES.into_iter().zip(usage.engines).collect();
                add_usage(&mut out.processes, usage.pid, card.id, &engines, memory);
            }
        }
        out
    }

    /// Measured after a reading was handed over: nothing waits for it.
    fn measure_throughput(&mut self) {
        let Some(nvml) = &self.nvml else {
            self.throughput.clear();
            return;
        };
        if self
            .throughput_at
            .is_some_and(|at| at.elapsed() < THROUGHPUT_EVERY)
        {
            return;
        }
        self.throughput_at = Some(Instant::now());
        self.throughput = self
            .cards
            .iter()
            .filter(|card| card.vendor == NVIDIA && !card.suspended())
            .filter_map(|card| Some((card.id, nvml.throughput(&card.address)?)))
            .collect();
    }
}

#[derive(Default)]
struct Exchange {
    asked: u64,
    answered: u64,
    reading: Arc<GpuReading>,
}

/// The thread that asks the drivers, shared by every collector.
pub(crate) struct GpuReader {
    exchange: Mutex<Exchange>,
    changed: Condvar,
}

impl GpuReader {
    pub fn shared() -> &'static Self {
        static READER: OnceLock<GpuReader> = OnceLock::new();
        static STARTED: OnceLock<()> = OnceLock::new();
        let reader = READER.get_or_init(|| Self {
            exchange: Default::default(),
            changed: Condvar::new(),
        });
        STARTED.get_or_init(|| {
            let spawned = std::thread::Builder::new()
                .name("argus-gpu".into())
                .spawn(|| reader.run());
            if let Err(error) = spawned {
                crate::diagnostics::warn("gpu reader creation", crate::diagnostics::io(&error));
            }
        });
        reader
    }

    fn run(&self) {
        let mut reader = Reader::new();
        loop {
            let asked = {
                let exchange = self.exchange.lock().unwrap();
                self.changed
                    .wait_while(exchange, |exchange| exchange.asked == exchange.answered)
                    .unwrap()
                    .asked
            };
            let reading = Arc::new(reader.read());
            {
                let mut exchange = self.exchange.lock().unwrap();
                exchange.reading = reading;
                exchange.answered = asked;
            }
            self.changed.notify_all();
            reader.measure_throughput();
        }
    }

    /// Asks for a new reading and waits a moment for it; the last one, while
    /// it is not too old, when the drivers take longer.
    pub fn read(&self) -> Arc<GpuReading> {
        let mut exchange = self.exchange.lock().unwrap();
        if exchange.asked == exchange.answered {
            exchange.asked += 1;
        }
        let wanted = exchange.asked;
        self.changed.notify_all();
        let (exchange, _) = self
            .changed
            .wait_timeout_while(exchange, WAIT, |exchange| exchange.answered < wanted)
            .unwrap();
        self.current(&exchange)
    }

    /// The last reading.
    pub fn last(&self) -> Arc<GpuReading> {
        self.current(&self.exchange.lock().unwrap())
    }

    fn current(&self, exchange: &Exchange) -> Arc<GpuReading> {
        match exchange.reading.started {
            Some(started) if started.elapsed() < STALE_AFTER => exchange.reading.clone(),
            _ => Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pci_address_makes_the_adapters_number() {
        assert_eq!(adapter_id("0000:01:00.0"), Some(0x01_0000));
        assert_eq!(adapter_id("0001:0a:02.3"), Some(0x1_000a_0203));
        assert_eq!(adapter_id("platform"), None);
    }

    #[test]
    fn the_marked_clock_is_the_one_in_use() {
        let table = "0: 500Mhz \n1: 1200Mhz *\n2: 2575Mhz \n";
        assert_eq!(dpm_clock(table), (Some(1200.), Some(2575.)));
        assert_eq!(dpm_clock(""), (None, None));
    }

    #[test]
    fn a_processs_busiest_engine_leads() {
        let mut processes = HashMap::new();
        add_usage(&mut processes, 7, 1, &[("3D", 20.), ("Copy", 0.)], [10, 1]);
        add_usage(&mut processes, 7, 2, &[("3D", 0.), ("Copy", 45.)], [5, 0]);
        let usage = &processes[&7];
        assert_eq!((usage.util, usage.engines.len()), (45., 2));
        assert_eq!(usage.engine, Some((2, "Copy".into())));
        assert_eq!((usage.dedicated, usage.shared), (Some(15), Some(1)));
    }
}
