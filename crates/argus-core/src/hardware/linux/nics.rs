//! Network adapters, from `/sys/class/net`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{device_display_name, read};
use crate::hardware::{NicInfo, NicStats};
use crate::netlink::{DUMP, Netlink, attribute, put_attribute, u32_at};

const DESCRIBE_EVERY: Duration = Duration::from_secs(10);

// Generic netlink and nl80211, `linux/genetlink.h` and `linux/nl80211.h`.
const CTRL: u16 = 16;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CMD_GET_STATION: u8 = 17;
const ATTR_IFINDEX: u16 = 3;
const ATTR_STA_INFO: u16 = 21;
const STA_INFO_TX_BITRATE: u16 = 8;
const STA_INFO_RX_BITRATE: u16 = 14;
const RATE_INFO_BITRATE32: u16 = 5;

/// The rates Wi-Fi adapters agreed on with their access points.
struct Wireless {
    netlink: Netlink,
    family: u16,
}

impl Wireless {
    fn open() -> Option<Self> {
        let mut netlink = Netlink::open(libc::NETLINK_GENERIC).ok()?;
        let mut request = vec![CTRL_CMD_GETFAMILY, 1, 0, 0];
        put_attribute(&mut request, CTRL_ATTR_FAMILY_NAME, b"nl80211\0");
        let mut family = None;
        netlink
            .request(CTRL, 0, &request, |message| {
                family = message
                    .get(4..)
                    .and_then(|attributes| attribute(attributes, CTRL_ATTR_FAMILY_ID))
                    .and_then(|id| Some(u16::from_ne_bytes(id.try_into().ok()?)));
            })
            .ok()?;
        Some(Self {
            netlink,
            family: family?,
        })
    }

    /// Bits per second received and sent.
    fn speeds(&mut self, interface: u32) -> Option<(u64, u64)> {
        let mut request = vec![CMD_GET_STATION, 0, 0, 0];
        put_attribute(&mut request, ATTR_IFINDEX, &interface.to_ne_bytes());
        let mut speeds = None;
        self.netlink
            .request(self.family, DUMP, &request, |message| {
                if speeds.is_none() {
                    speeds = station_speeds(message);
                }
            })
            .ok()?;
        speeds
    }
}

fn station_speeds(message: &[u8]) -> Option<(u64, u64)> {
    let station = attribute(message.get(4..)?, ATTR_STA_INFO)?;
    let rate = |direction: u16| {
        // In units of 100 kbit/s.
        let rate = attribute(attribute(station, direction)?, RATE_INFO_BITRATE32)?;
        Some(u64::from(u32_at(rate, 0)?) * 100_000)
    };
    let (received, sent) = (rate(STA_INFO_RX_BITRATE), rate(STA_INFO_TX_BITRATE));
    (received.is_some() || sent.is_some())
        .then(|| (received.unwrap_or_default(), sent.unwrap_or_default()))
}

fn addresses() -> HashMap<String, (Vec<String>, Vec<String>)> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let mut out: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut current = head;
    while !current.is_null() {
        // SAFETY: getifaddrs built this list; freed below, after the loop.
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_name.is_null() || entry.ifa_addr.is_null() {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let (v4, v6) = out.entry(name).or_default();
        match i32::from(unsafe { (*entry.ifa_addr).sa_family }) {
            libc::AF_INET => {
                let address = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in>() };
                v4.push(Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()).to_string());
            }
            libc::AF_INET6 => {
                let address = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in6>() };
                v6.push(Ipv6Addr::from(address.sin6_addr.s6_addr).to_string());
            }
            _ => {}
        }
    }
    unsafe { libc::freeifaddrs(head) };
    out
}

/// Adapters that are up, without the ones whose traffic another one carries
/// too: loopback, and a container's end of a bridge.
fn wanted(folder: &Path, name: &str, moved: u64) -> bool {
    let hardware = folder.join("device").exists();
    let state = read(folder, "operstate");
    let up = match state.as_deref() {
        Some("up") => true,
        // Tunnels do not say.
        Some("unknown") => !hardware,
        _ => false,
    };
    name != "lo" && up && (hardware || (moved > 0 && !folder.join("master").exists()))
}

fn describe(
    folder: &Path,
    name: &str,
    (receive_link_speed, transmit_link_speed): (u64, u64),
    (ipv4, ipv6): (Vec<String>, Vec<String>),
) -> NicInfo {
    let device = folder.join("device");
    let driver = || {
        let driver = std::fs::read_link(device.join("driver")).ok()?;
        Some(driver.file_name()?.to_str()?.to_owned())
    };
    // The name's bytes: unique on the computer, and without the dots that
    // separate the parts of a history channel's name.
    let mut id = [0u8; 16];
    for (to, from) in id.iter_mut().zip(name.bytes()) {
        *to = from;
    }
    NicInfo {
        id: name.to_owned(),
        history_guid: format!("{:032x}", u128::from_be_bytes(id)),
        name: name.to_owned(),
        description: device
            .to_str()
            .and_then(device_display_name)
            .or_else(driver)
            .unwrap_or_default(),
        kind: if !device.exists() {
            "virtual"
        } else if folder.join("phy80211").exists() || folder.join("wireless").exists() {
            "wifi"
        } else if read(folder, "type").as_deref() == Some("1") {
            "ethernet"
        } else {
            "other"
        },
        link_speed: receive_link_speed.max(transmit_link_speed),
        receive_link_speed,
        transmit_link_speed,
        mac: read(folder, "address")
            .filter(|mac| mac.len() == 17 && mac != "00:00:00:00:00:00")
            .map(|mac| mac.to_ascii_uppercase()),
        ipv4,
        ipv6,
    }
}

struct Nic {
    info: Arc<NicInfo>,
    received: u64,
    sent: u64,
}

pub(super) struct Nics {
    nics: HashMap<String, Nic>,
    addresses: HashMap<String, (Vec<String>, Vec<String>)>,
    described: Option<Instant>,
    sampled: Option<Instant>,
    wireless: Option<Wireless>,
}

impl Nics {
    pub fn new() -> Self {
        Self {
            nics: HashMap::new(),
            addresses: HashMap::new(),
            described: None,
            sampled: None,
            wireless: Wireless::open(),
        }
    }

    pub fn sample(&mut self) -> Vec<NicStats> {
        let now = Instant::now();
        let secs = self
            .sampled
            .replace(now)
            .map(|last| now.duration_since(last).as_secs_f64())
            .filter(|secs| *secs > 0.);
        let describe_again = self
            .described
            .is_none_or(|at| now.duration_since(at) >= DESCRIBE_EVERY);
        if describe_again {
            self.addresses = addresses();
            self.described = Some(now);
        }
        let mut before = std::mem::take(&mut self.nics);
        let mut out = Vec::new();
        for entry in std::fs::read_dir("/sys/class/net")
            .into_iter()
            .flatten()
            .flatten()
        {
            let (folder, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy().into_owned();
            let number = |name: &str| read(&folder, name)?.parse::<i64>().ok();
            let bytes = |name: &str| number(&format!("statistics/{name}")).unwrap_or(0) as u64;
            let (received, sent) = (bytes("rx_bytes"), bytes("tx_bytes"));
            if !wanted(&folder, &name, received.saturating_add(sent)) {
                continue;
            }
            let known = before.remove(&name);
            // Mbit/s, negative while unknown; Wi-Fi and tunnels have none.
            let wired = number("speed").filter(|mbps| *mbps > 0);
            let speeds = match (wired, &mut self.wireless) {
                (Some(mbps), _) => (mbps as u64 * 1_000_000, mbps as u64 * 1_000_000),
                (None, Some(wireless)) if folder.join("phy80211").exists() => number("ifindex")
                    .and_then(|index| wireless.speeds(index as u32))
                    .unwrap_or_default(),
                _ => (0, 0),
            };
            let info = known
                .as_ref()
                .map(|nic| nic.info.clone())
                .filter(|info| {
                    !describe_again && (info.receive_link_speed, info.transmit_link_speed) == speeds
                })
                .unwrap_or_else(|| {
                    let addresses = self.addresses.get(&name).cloned().unwrap_or_default();
                    Arc::new(describe(&folder, &name, speeds, addresses))
                });
            let rate = |now: u64, before: Option<u64>| {
                before.zip(secs).map_or(0, |(before, secs)| {
                    (now.saturating_sub(before) as f64 / secs) as u64
                })
            };
            out.push(NicStats {
                info: info.clone(),
                rx: rate(received, known.as_ref().map(|nic| nic.received)),
                tx: rate(sent, known.as_ref().map(|nic| nic.sent)),
            });
            self.nics.insert(
                name,
                Nic {
                    info,
                    received,
                    sent,
                },
            );
        }
        // Physical adapters first, the fastest first.
        out.sort_by(|a, b| {
            let key = |nic: &NicStats| {
                let virtual_one = nic.info.kind == "virtual";
                (virtual_one, std::cmp::Reverse(nic.info.link_speed))
            };
            key(a)
                .cmp(&key(b))
                .then_with(|| a.info.name.cmp(&b.info.name))
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stations_rates_are_read() {
        let rate = |tenths: u32| {
            let mut rate = Vec::new();
            put_attribute(&mut rate, RATE_INFO_BITRATE32, &tenths.to_ne_bytes());
            rate
        };
        let mut station = Vec::new();
        put_attribute(&mut station, STA_INFO_TX_BITRATE, &rate(12_010));
        put_attribute(&mut station, STA_INFO_RX_BITRATE, &rate(8_660));
        let mut message = vec![19, 1, 0, 0];
        put_attribute(&mut message, ATTR_STA_INFO, &station);
        assert_eq!(station_speeds(&message), Some((866_000_000, 1_201_000_000)));
        assert_eq!(station_speeds(&message[..4]), None);
    }
}
