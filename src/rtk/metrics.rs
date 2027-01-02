//! Process-local metrics for native RTK filtering.
//!
//! Records raw/filtered byte counts, filtering latency, and a coarse model-token
//! estimate per filter kind. Everything stays in memory: no RTK telemetry, no
//! global database, and no command contents are persisted.

use crate::rtk::plan::CommandKind;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

/// One filter application's observable measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FilterMetricsSample {
    pub raw_bytes: u64,
    pub filtered_bytes: u64,
    pub elapsed_micros: u64,
    pub elided: bool,
}

impl FilterMetricsSample {
    /// Coarse token estimate: bytes / 4, matching common English/code averages.
    pub fn raw_tokens(&self) -> u64 {
        self.raw_bytes / 4
    }

    pub fn filtered_tokens(&self) -> u64 {
        self.filtered_bytes / 4
    }

    pub fn saved_tokens(&self) -> u64 {
        self.raw_tokens().saturating_sub(self.filtered_tokens())
    }
}

/// Aggregated counters for one filter kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FilterMetricsEntry {
    pub applications: u64,
    pub raw_bytes: u64,
    pub filtered_bytes: u64,
    pub elapsed_micros: u64,
    pub elided: u64,
}

impl FilterMetricsEntry {
    pub fn saved_bytes(&self) -> u64 {
        self.raw_bytes.saturating_sub(self.filtered_bytes)
    }

    pub fn raw_tokens(&self) -> u64 {
        self.raw_bytes / 4
    }

    pub fn filtered_tokens(&self) -> u64 {
        self.filtered_bytes / 4
    }

    pub fn saved_tokens(&self) -> u64 {
        self.raw_tokens().saturating_sub(self.filtered_tokens())
    }

    pub fn saved_ratio(&self) -> f64 {
        if self.raw_bytes == 0 {
            0.0
        } else {
            self.saved_bytes() as f64 / self.raw_bytes as f64
        }
    }
}

/// In-memory, process-local metrics registry keyed by filter kind name.
#[derive(Debug, Default)]
pub struct FilterMetrics {
    entries: RwLock<BTreeMap<String, FilterMetricsEntry>>,
    total_applications: AtomicU64,
}

impl FilterMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one filter application for `kind`.
    pub fn record_sample(&self, kind: CommandKind, sample: FilterMetricsSample) {
        self.record_named(kind.as_str(), sample);
    }

    /// Record one filter application under an arbitrary filter name (for
    /// declarative TOML rules like `toml:make`).
    pub fn record_named(&self, name: &str, sample: FilterMetricsSample) {
        let mut entries = self
            .entries
            .write()
            .expect("lock poisoned: RTK filter metrics");
        let entry = entries.entry(name.to_string()).or_default();
        entry.applications = entry.applications.saturating_add(1);
        entry.raw_bytes = entry.raw_bytes.saturating_add(sample.raw_bytes);
        entry.filtered_bytes = entry.filtered_bytes.saturating_add(sample.filtered_bytes);
        entry.elapsed_micros = entry.elapsed_micros.saturating_add(sample.elapsed_micros);
        if sample.elided {
            entry.elided = entry.elided.saturating_add(1);
        }
        self.total_applications.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a duration measured around the filter call.
    pub fn record_duration(
        &self,
        kind: CommandKind,
        sample: FilterMetricsSample,
        elapsed: Duration,
    ) {
        let sample = FilterMetricsSample {
            elapsed_micros: elapsed.as_micros().min(u64::MAX as u128) as u64,
            ..sample
        };
        self.record_sample(kind, sample);
    }

    /// Snapshot all per-filter entries.
    pub fn snapshot(&self) -> BTreeMap<String, FilterMetricsEntry> {
        self.entries
            .read()
            .expect("lock poisoned: RTK filter metrics")
            .clone()
    }

    /// Snapshot a single filter's counters.
    pub fn entry(&self, name: &str) -> Option<FilterMetricsEntry> {
        self.entries
            .read()
            .expect("lock poisoned: RTK filter metrics")
            .get(name)
            .copied()
    }

    /// Total number of recorded filter applications.
    pub fn total_applications(&self) -> u64 {
        self.total_applications.load(Ordering::Relaxed)
    }

    pub fn clear(&self) {
        self.entries
            .write()
            .expect("lock poisoned: RTK filter metrics")
            .clear();
        self.total_applications.store(0, Ordering::Relaxed);
    }
}

static GLOBAL_METRICS: OnceLock<Arc<FilterMetrics>> = OnceLock::new();

/// Process-global metrics registry used by the tool adapters.
pub fn global_metrics() -> &'static Arc<FilterMetrics> {
    GLOBAL_METRICS.get_or_init(|| Arc::new(FilterMetrics::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_bytes_latency_and_tokens_per_filter() {
        let metrics = FilterMetrics::new();
        metrics.record_duration(
            CommandKind::CargoTest,
            FilterMetricsSample {
                raw_bytes: 400,
                filtered_bytes: 100,
                elided: true,
                ..Default::default()
            },
            Duration::from_micros(250),
        );
        metrics.record_sample(
            CommandKind::CargoTest,
            FilterMetricsSample {
                raw_bytes: 200,
                filtered_bytes: 200,
                elided: false,
                ..Default::default()
            },
        );
        let entry = metrics.entry("cargo test").expect("entry");
        assert_eq!(entry.applications, 2);
        assert_eq!(entry.raw_bytes, 600);
        assert_eq!(entry.filtered_bytes, 300);
        assert_eq!(entry.elided, 1);
        assert_eq!(entry.elapsed_micros, 250);
        assert_eq!(entry.raw_tokens(), 150);
        assert_eq!(entry.filtered_tokens(), 75);
        assert_eq!(entry.saved_tokens(), 75);
        assert!(entry.saved_ratio() > 0.49 && entry.saved_ratio() < 0.51);
        assert_eq!(metrics.total_applications(), 2);
    }

    #[test]
    fn named_filters_and_snapshots_are_separate() {
        let metrics = FilterMetrics::new();
        metrics.record_named(
            "toml:make",
            FilterMetricsSample {
                raw_bytes: 100,
                filtered_bytes: 40,
                ..Default::default()
            },
        );
        assert!(metrics.entry("cargo test").is_none());
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot["toml:make"].saved_bytes(), 60);
        metrics.clear();
        assert_eq!(metrics.total_applications(), 0);
        assert!(metrics.snapshot().is_empty());
    }
}
