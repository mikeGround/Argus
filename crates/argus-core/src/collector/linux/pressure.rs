//! How long programs waited for the processor, memory and disks, from the
//! kernel's pressure stall information in `/proc/pressure`.

use std::time::Instant;

use crate::system::{Pressure, Stall};

/// A longer gap starts over instead of averaging across it: the machine
/// slept, or sampling was stopped.
const MAX_INTERVAL_SECS: f64 = 35.;

/// The time lost since the system started, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
    some: u64,
    full: Option<u64>,
}

/// The totals of one file: a `some` line, and a `full` line from the kernels
/// that count it.
fn totals(text: &str) -> Option<Totals> {
    let total = |kind: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(kind)?.strip_prefix(' '))?
            .split_whitespace()
            .find_map(|field| field.strip_prefix("total="))?
            .parse()
            .ok()
    };
    Some(Totals {
        some: total("some")?,
        full: total("full"),
    })
}

/// Reading fails as well, rather than opening, when the kernel was started
/// with `psi=0`.
fn read(resource: &str) -> Option<Totals> {
    totals(&std::fs::read_to_string(format!("/proc/pressure/{resource}")).ok()?)
}

/// The shares of `secs` lost between two readings of one resource.
fn stall(before: Option<Totals>, now: Option<Totals>, secs: Option<f64>) -> Option<Stall> {
    let (before, now, secs) = (before?, now?, secs?);
    let share = |before: u64, now: u64| {
        (now.saturating_sub(before) as f64 / (secs * 1e6) * 100.).clamp(0., 100.) as f32
    };
    Some(Stall {
        some: share(before.some, now.some),
        full: before
            .full
            .zip(now.full)
            .map(|(before, now)| share(before, now)),
    })
}

#[derive(Default)]
pub(super) struct PressureReader {
    previous: Option<(Instant, [Option<Totals>; 3])>,
}

impl PressureReader {
    /// What was lost since the last call; None when the kernel does not
    /// count it.
    pub(super) fn sample(&mut self) -> Option<Pressure> {
        let now = ["cpu", "memory", "io"].map(read);
        self.advance(Instant::now(), now)
    }

    fn advance(&mut self, at: Instant, now: [Option<Totals>; 3]) -> Option<Pressure> {
        if now.iter().all(Option::is_none) {
            self.previous = None;
            return None;
        }
        let before = self.previous.replace((at, now));
        let secs = before
            .map(|(then, _)| at.duration_since(then).as_secs_f64())
            .filter(|secs| (0.001..=MAX_INTERVAL_SECS).contains(secs));
        let before = before.map_or([None; 3], |(_, totals)| totals);
        let [cpu, memory, io] = std::array::from_fn(|i| stall(before[i], now[i], secs));
        Some(Pressure {
            // The kernel writes zeros for all programs waiting for the
            // processor at once: one of them always runs.
            cpu: cpu.map(|stall| Stall {
                full: None,
                ..stall
            }),
            memory,
            io,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const IO: &str = "some avg10=0.12 avg60=0.02 avg300=0.05 total=39427942\n\
                      full avg10=0.00 avg60=0.01 avg300=0.04 total=31000000\n";

    fn all(some: u64, full: Option<u64>) -> [Option<Totals>; 3] {
        [Some(Totals { some, full }); 3]
    }

    #[test]
    fn the_totals_are_read_from_either_line() {
        assert_eq!(
            totals(IO),
            Some(Totals {
                some: 39_427_942,
                full: Some(31_000_000)
            })
        );
        // Before Linux 5.13 the processor's file had one line.
        let single = totals("some avg10=0.00 avg60=0.00 avg300=0.00 total=7\n");
        assert_eq!(
            single,
            Some(Totals {
                some: 7,
                full: None
            })
        );
        assert_eq!(totals(""), None);
        assert_eq!(totals("full avg10=0.00 total=7\n"), None);
        assert_eq!(totals("some avg10=0.00 total=x\n"), None);
    }

    #[test]
    fn shares_are_of_the_time_between_two_readings() {
        let mut reader = PressureReader::default();
        let start = Instant::now();
        let first = reader
            .advance(start, all(5_000_000, Some(1_000_000)))
            .unwrap();
        assert_eq!(first, Pressure::default());
        let second = reader
            .advance(
                start + Duration::from_secs(2),
                all(5_500_000, Some(1_100_000)),
            )
            .unwrap();
        assert_eq!(
            second.memory,
            Some(Stall {
                some: 25.,
                full: Some(5.)
            })
        );
        assert_eq!(second.io, second.memory);
        assert_eq!(
            second.cpu,
            Some(Stall {
                some: 25.,
                full: None
            })
        );
    }

    #[test]
    fn a_long_gap_or_a_missing_file_gives_no_share() {
        let mut reader = PressureReader::default();
        let start = Instant::now();
        reader.advance(start, all(0, Some(0)));
        let late = start + Duration::from_secs(60);
        assert_eq!(
            reader.advance(late, all(900, Some(0))),
            Some(Pressure::default())
        );
        // One file alone can be missing.
        let now = [
            all(1_000_900, None)[0],
            None,
            all(1_000_900, Some(2_000_000))[0],
        ];
        let sample = reader.advance(late + Duration::from_secs(1), now).unwrap();
        assert_eq!(sample.cpu.unwrap().some, 100.);
        assert_eq!(sample.memory, None);
        assert_eq!(sample.io.unwrap().full, Some(100.));
        assert_eq!(
            reader.advance(late + Duration::from_secs(2), [None; 3]),
            None
        );
        let back = reader.advance(late + Duration::from_secs(3), all(9, None));
        assert_eq!(back, Some(Pressure::default()));
    }
}
