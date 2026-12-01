//! The X-ray: who answered the app's reads and how fast.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use serde::Serialize;

/// How many recent reads the latency figures are taken from.
const WINDOW: usize = 4096;

/// Who answered one read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Streamgres, from memory.
    Memory,
    /// Streamgres, from Postgres, because the query was still loading.
    Postgres,
    /// The app's own connection, because the bypass switch was on.
    Direct,
    /// Nobody: the read failed.
    Failed,
}

/// Counts every read by who answered it, and keeps recent latencies.
#[derive(Default)]
pub struct Xray {
    memory: AtomicU64,
    postgres: AtomicU64,
    direct: AtomicU64,
    failed: AtomicU64,
    // Recent latencies in microseconds; Streamgres's reads and direct reads apart.
    through_streamgres: Mutex<VecDeque<u32>>,
    around_streamgres: Mutex<VecDeque<u32>>,
}

/// The X-ray as the page shows it.
#[derive(Debug, Serialize)]
pub struct Report {
    pub memory: u64,
    pub postgres: u64,
    pub direct: u64,
    pub failed: u64,
    pub streamgres_us: Percentiles,
    pub direct_us: Percentiles,
}

/// The median and 99th percentile of recent latencies, in microseconds; `None` before any read.
#[derive(Debug, Serialize)]
pub struct Percentiles {
    pub p50: Option<u32>,
    pub p99: Option<u32>,
}

impl Xray {
    pub fn record(&self, source: Source, took: Duration) {
        let counter = match source {
            Source::Memory => &self.memory,
            Source::Postgres => &self.postgres,
            Source::Direct => &self.direct,
            Source::Failed => &self.failed,
        };
        counter.fetch_add(1, Relaxed);
        let window = if source == Source::Direct { &self.around_streamgres } else { &self.through_streamgres };
        let mut window = window.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if window.len() == WINDOW {
            window.pop_front();
        }
        window.push_back(u32::try_from(took.as_micros()).unwrap_or(u32::MAX));
    }

    pub fn report(&self) -> Report {
        Report {
            memory: self.memory.load(Relaxed),
            postgres: self.postgres.load(Relaxed),
            direct: self.direct.load(Relaxed),
            failed: self.failed.load(Relaxed),
            streamgres_us: percentiles(&self.through_streamgres),
            direct_us: percentiles(&self.around_streamgres),
        }
    }
}

fn percentiles(window: &Mutex<VecDeque<u32>>) -> Percentiles {
    let mut sorted: Vec<u32> = window.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter().copied().collect();
    sorted.sort_unstable();
    let at = |fraction: f64| sorted.get(((sorted.len() as f64 - 1.0) * fraction).round() as usize).copied();
    Percentiles { p50: at(0.50), p99: at(0.99) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads are counted by source, and direct reads keep their own latencies.
    #[test]
    fn reads_are_counted_and_timed_apart() {
        let xray = Xray::default();
        assert_eq!(xray.report().streamgres_us.p50, None);
        for micros in 1..=100 {
            xray.record(Source::Memory, Duration::from_micros(micros));
        }
        xray.record(Source::Direct, Duration::from_millis(3));
        xray.record(Source::Failed, Duration::from_micros(5));
        let report = xray.report();
        assert_eq!((report.memory, report.direct, report.failed, report.postgres), (100, 1, 1, 0));
        assert_eq!(report.streamgres_us.p50, Some(50));
        assert_eq!(report.streamgres_us.p99, Some(99));
        assert_eq!(report.direct_us.p50, Some(3000));
    }

    /// Only the latest reads count toward the latencies.
    #[test]
    fn old_latencies_fall_out_of_the_window() {
        let xray = Xray::default();
        for _ in 0..WINDOW {
            xray.record(Source::Memory, Duration::from_secs(1));
        }
        for _ in 0..WINDOW {
            xray.record(Source::Memory, Duration::from_micros(7));
        }
        assert_eq!(xray.report().streamgres_us.p99, Some(7));
    }
}
