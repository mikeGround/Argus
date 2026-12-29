//! The processor on Linux: `/proc/cpuinfo` for its identity, sysfs for its
//! topology, caches and frequencies.

use std::collections::{HashMap, HashSet};

use super::{read_trimmed, read_u64};
use crate::hardware::cpu::{CpuInfo, CpuThread, L3Cache};

const CPUS: &str = "/sys/devices/system/cpu";

/// The instruction sets shown, by their `flags` name (x86) or `Features`
/// name (ARM).
const INSTRUCTIONS: &[(&str, &str)] = &[
    ("sse", "SSE"),
    ("sse2", "SSE2"),
    ("pni", "SSE3"),
    ("ssse3", "SSSE3"),
    ("sse4_1", "SSE4.1"),
    ("sse4_2", "SSE4.2"),
    ("sse4a", "SSE4a"),
    ("avx", "AVX"),
    ("avx2", "AVX2"),
    ("fma", "FMA"),
    ("aes", "AES"),
    ("f16c", "F16C"),
    ("popcnt", "POPCNT"),
    ("pclmulqdq", "PCLMULQDQ"),
    ("abm", "LZCNT"),
    ("bmi1", "BMI1"),
    ("bmi2", "BMI2"),
    ("adx", "ADX"),
    ("sha_ni", "SHA"),
    ("vaes", "VAES"),
    ("vpclmulqdq", "VPCLMULQDQ"),
    ("avx_vnni", "AVX-VNNI"),
    ("avx512f", "AVX-512F"),
    ("avx512dq", "AVX-512DQ"),
    ("avx512cd", "AVX-512CD"),
    ("avx512bw", "AVX-512BW"),
    ("avx512vl", "AVX-512VL"),
    ("avx512_vnni", "AVX-512VNNI"),
    ("avx512_bf16", "AVX-512BF16"),
    ("avx512_fp16", "AVX-512FP16"),
    ("amx_tile", "AMX-TILE"),
    ("amx_bf16", "AMX-BF16"),
    ("amx_int8", "AMX-INT8"),
    ("asimd", "NEON"),
    ("crc32", "CRC32"),
    ("atomics", "LSE"),
    ("asimddp", "DotProd"),
    ("jscvt", "JSCVT"),
    ("lrcpc", "LRCPC"),
    ("sve", "SVE"),
    ("sve2", "SVE2"),
    ("sha3", "SHA3"),
    ("sha512", "SHA512"),
    ("asimdhp", "FP16"),
    ("bf16", "BF16"),
    ("i8mm", "I8MM"),
];

/// The first processor's block of `/proc/cpuinfo`.
#[derive(Default)]
struct Identity {
    name: String,
    vendor: String,
    family: u32,
    model: u32,
    stepping: u32,
    microcode: Option<u32>,
    instructions: Vec<&'static str>,
    virtualization: bool,
}

fn identity(text: &str) -> Identity {
    let mut identity = Identity::default();
    let block = text.split("\n\n").next().unwrap_or_default();
    for line in block.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "model name" => {
                identity.name = value.split_whitespace().collect::<Vec<_>>().join(" ");
            }
            "vendor_id" => identity.vendor = value.to_owned(),
            "cpu family" => identity.family = value.parse().unwrap_or(0),
            "model" => identity.model = value.parse().unwrap_or(0),
            "stepping" => identity.stepping = value.parse().unwrap_or(0),
            "microcode" => {
                identity.microcode = value
                    .strip_prefix("0x")
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok());
            }
            "flags" | "Features" => {
                let flags: HashSet<&str> = value.split_whitespace().collect();
                identity.virtualization = flags.contains("vmx") || flags.contains("svm");
                identity.instructions = INSTRUCTIONS
                    .iter()
                    .filter(|(flag, _)| flags.contains(flag))
                    .map(|&(_, name)| name)
                    .collect();
            }
            _ => {}
        }
    }
    identity
}

/// The processors of a kernel list such as `0-3,8`.
pub(crate) fn cpu_list(text: &str) -> Vec<u32> {
    let mut processors = Vec::new();
    for part in text.trim().split(',').filter(|part| !part.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(first), Ok(last)) = (first.trim().parse::<u32>(), last.trim().parse::<u32>())
            && first <= last
            && last < 8192
        {
            processors.extend(first..=last);
        }
    }
    processors
}

/// Where the model keeps a processor: 64 to a group, as Windows counts them.
pub(crate) fn processor_place(cpu: u32) -> (u16, u8) {
    ((cpu / 64) as u16, (cpu % 64) as u8)
}

fn listed(path: &str) -> Vec<u32> {
    cpu_list(&std::fs::read_to_string(path).unwrap_or_default())
}

/// Totals by level (1 to 3) and the level-3 caches one by one.
#[derive(Default)]
struct Caches {
    levels: [u64; 3],
    l3: Vec<(Vec<u32>, u64)>,
}

/// Every cache once, however many processors share it.
fn caches(cpus: &[u32]) -> Caches {
    let mut caches = Caches::default();
    for &cpu in cpus {
        for index in 0..8 {
            let dir = format!("{CPUS}/cpu{cpu}/cache/index{index}");
            let Some(level) = read_u64(&format!("{dir}/level")) else {
                break;
            };
            let shared = listed(&format!("{dir}/shared_cpu_list"));
            if !(1..=3).contains(&level) || shared.first() != Some(&cpu) {
                continue;
            }
            let bytes = read_trimmed(&format!("{dir}/size")).map_or(0, |size| parse_size(&size));
            caches.levels[level as usize - 1] += bytes;
            if level == 3 {
                caches.l3.push((shared, bytes));
            }
        }
    }
    caches
}

fn parse_size(text: &str) -> u64 {
    let (digits, unit) = if let Some(rest) = text.strip_suffix('K') {
        (rest, 1024)
    } else if let Some(rest) = text.strip_suffix('M') {
        (rest, 1024 * 1024)
    } else {
        (text, 1)
    };
    digits.trim().parse::<u64>().unwrap_or(0) * unit
}

/// The number of the socket that holds `package`: the kernel's own numbers
/// can have holes, the model counts from zero in the order of the processors.
pub(super) fn socket_number<T: PartialEq>(packages: &mut Vec<T>, package: T) -> u16 {
    let known = packages.iter().position(|known| *known == package);
    known.unwrap_or_else(|| {
        packages.push(package);
        packages.len() - 1
    }) as u16
}

pub fn cpu_info() -> CpuInfo {
    let identity = identity(&std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default());
    let cpus = listed(&format!("{CPUS}/online"));
    let caches = caches(&cpus);
    // Intel's hybrid processors register a counter device for each core type.
    let efficient = listed("/sys/devices/cpu_atom/cpus");
    let low_power = listed("/sys/devices/cpu_lowpower/cpus");
    let mut cores: HashMap<u32, u32> = HashMap::new();
    let mut packages = Vec::new();
    let mut core_sockets = Vec::new();
    let mut threads = Vec::with_capacity(cpus.len());
    let mut kinds = [0u32; 3];
    for &cpu in &cpus {
        let topology = format!("{CPUS}/cpu{cpu}/topology");
        let package = read_trimmed(&format!("{topology}/physical_package_id"));
        let socket = socket_number(&mut packages, package);
        let first = listed(&format!("{topology}/thread_siblings_list"))
            .first()
            .copied()
            .unwrap_or(cpu);
        let low_power = low_power.contains(&cpu);
        let efficient = low_power || efficient.contains(&cpu);
        let count = cores.len() as u32;
        let core = *cores.entry(first).or_insert_with(|| {
            kinds[usize::from(efficient) + usize::from(low_power)] += 1;
            core_sockets.push(socket);
            count
        });
        let (group, processor) = processor_place(cpu);
        threads.push(CpuThread {
            group,
            processor,
            core,
            efficient,
            low_power,
            l3: caches
                .l3
                .iter()
                .position(|(shared, _)| shared.contains(&cpu))
                .map(|index| index as u16),
        });
    }
    let hybrid = kinds.iter().filter(|count| **count > 0).count() > 1;
    if !hybrid {
        kinds = [0; 3];
    }
    if packages.len() < 2 {
        core_sockets.clear();
    }
    let [l1, l2, l3] = caches.levels;
    CpuInfo {
        name: identity.name,
        vendor: identity.vendor,
        family: identity.family,
        model: identity.model,
        stepping: identity.stepping,
        microcode: identity.microcode,
        instructions: identity.instructions,
        base_mhz: read_u64(&format!("{CPUS}/cpu0/cpufreq/base_frequency"))
            .map_or(0, |khz| (khz / 1000) as u32),
        hybrid,
        sockets: packages.len().max(1) as u32,
        core_sockets,
        cores: cores.len().max(1) as u32,
        performance_cores: kinds[0],
        efficiency_cores: kinds[1],
        low_power_cores: kinds[2],
        logical: cpus.len().max(1) as u32,
        l1,
        l2,
        l3,
        l3_caches: caches
            .l3
            .into_iter()
            .map(|(_, bytes)| L3Cache {
                bytes,
                ..Default::default()
            })
            .collect(),
        virtualization: identity.virtualization,
        threads,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{cpu_info, cpu_list, identity, parse_size, processor_place, socket_number};

    #[test]
    fn kernel_lists_and_sizes_are_read() {
        assert_eq!(cpu_list("0-3,8\n"), [0, 1, 2, 3, 8]);
        assert!(cpu_list("\n").is_empty());
        assert!(cpu_list("5-2,x,0-99999999").is_empty());
        assert_eq!(processor_place(130), (2, 2));
        assert_eq!(parse_size("48K"), 48 << 10);
        assert_eq!(parse_size("25M"), 25 << 20);
        assert_eq!(parse_size("bogus"), 0);
    }

    #[test]
    fn the_first_block_gives_the_identity() {
        let text = "processor\t: 0\nvendor_id\t: ContosoCpu\ncpu family\t: 6\nmodel\t\t: 151\n\
                    model name\t: Contoso  CPU 1\nstepping\t: 2\nmicrocode\t: 0x3a\n\
                    flags\t\t: sse pni vmx avx2\n\nprocessor\t: 1\nvendor_id\t: Other\n";
        let read = identity(text);
        assert_eq!((read.family, read.model, read.stepping), (6, 151, 2));
        assert_eq!(read.name, "Contoso CPU 1");
        assert_eq!(read.vendor, "ContosoCpu");
        assert_eq!(read.microcode, Some(0x3a));
        assert_eq!(read.instructions, ["SSE", "SSE3", "AVX2"]);
        assert!(read.virtualization);
    }

    #[test]
    fn sockets_are_counted_in_the_order_of_their_processors() {
        let mut packages = Vec::new();
        let sockets = [3, 3, 0, 3, 0].map(|package| socket_number(&mut packages, package));
        assert_eq!(sockets, [0, 0, 1, 0, 1]);
        assert_eq!(packages, [3, 0]);
    }

    #[test]
    fn this_machines_threads_are_sorted_and_counted() {
        let cpu = cpu_info();
        assert_eq!(cpu.threads.len(), cpu.logical as usize);
        assert!(cpu.cores >= 1 && cpu.cores <= cpu.logical);
        let owned = if cpu.sockets > 1 { cpu.cores } else { 0 };
        assert_eq!(cpu.core_sockets.len(), owned as usize);
        assert!(
            cpu.threads
                .is_sorted_by_key(|thread| (thread.group, thread.processor))
        );
        let kinds = cpu.performance_cores + cpu.efficiency_cores + cpu.low_power_cores;
        assert!(kinds == 0 || kinds == cpu.cores);
    }
}
