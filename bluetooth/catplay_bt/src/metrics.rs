//! Bounded, privacy-safe per-backend Bluetooth metrics.
//!
//! Hot-path updates are lock-free and allocation-free: every counter and
//! latency statistic lives in a fixed-size atomic. Snapshots expose only the
//! backend discriminator and numeric aggregates; they never carry device
//! addresses, phone names, adapter paths, or any other identifier.

use crate::BluetoothBackend;
use serde::Serialize;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

const RELAXED: Ordering = Ordering::Relaxed;

/// Saturating atomic increment. Never wraps and never blocks.
fn increment_saturating(counter: &AtomicU64, delta: u64) {
    let _ = counter.try_update(RELAXED, RELAXED, |current| {
        let next = current.saturating_add(delta);
        (next != current).then_some(next)
    });
}

/// Latency summary in milliseconds. `min_ms`, `max_ms`, `average_ms` and
/// `last_ms` are `None` until at least one sample has been recorded.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct LatencySnapshot {
    pub count: u64,
    pub min_ms: Option<u64>,
    pub max_ms: Option<u64>,
    pub sum_ms: u64,
    pub average_ms: Option<f64>,
    pub last_ms: Option<u64>,
}

/// Fixed-size, lock-free latency histogram.
#[derive(Debug)]
struct LatencyStats {
    count: AtomicU64,
    sum: AtomicU64,
    min: AtomicU64,
    max: AtomicU64,
    last: AtomicU64,
}

impl LatencyStats {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            sum: AtomicU64::new(0),
            min: AtomicU64::new(u64::MAX),
            max: AtomicU64::new(0),
            last: AtomicU64::new(0),
        }
    }

    fn record(&self, latency_ms: u64) {
        let _ = self
            .min
            .try_update(RELAXED, RELAXED, |current| (latency_ms < current).then_some(latency_ms));
        let _ = self
            .max
            .try_update(RELAXED, RELAXED, |current| (latency_ms > current).then_some(latency_ms));
        increment_saturating(&self.sum, latency_ms);
        self.last.store(latency_ms, RELAXED);
        // Publish count last with Release so an Acquire snapshot that observes
        // a sample also observes its sum/min/max/last updates.
        let _ = self.count.try_update(Ordering::Release, RELAXED, |current| {
            let next = current.saturating_add(1);
            (next != current).then_some(next)
        });
    }

    fn snapshot(&self) -> LatencySnapshot {
        let count = self.count.load(Ordering::Acquire);
        if count == 0 {
            return LatencySnapshot {
                count: 0,
                min_ms: None,
                max_ms: None,
                sum_ms: 0,
                average_ms: None,
                last_ms: None,
            };
        }
        let sum_ms = self.sum.load(RELAXED);
        LatencySnapshot {
            count,
            min_ms: Some(self.min.load(RELAXED)),
            max_ms: Some(self.max.load(RELAXED)),
            sum_ms,
            average_ms: Some(sum_ms as f64 / count as f64),
            last_ms: Some(self.last.load(RELAXED)),
        }
    }
}

/// Per-backend Bluetooth counters and latency summaries.
#[derive(Debug)]
pub struct BtMetrics {
    backend: BluetoothBackend,
    connect_attempts: AtomicU64,
    connect_successes: AtomicU64,
    connect_failures: AtomicU64,
    reconnect_attempts: AtomicU64,
    reconnect_successes: AtomicU64,
    reconnect_failures: AtomicU64,
    pairing_attempts: AtomicU64,
    pairing_successes: AtomicU64,
    pairing_failures: AtomicU64,
    unexpected_drops: AtomicU64,
    connect_latency_ms: LatencyStats,
    time_to_carplay_ms: LatencyStats,
    pairing_latency_ms: LatencyStats,
}

impl BtMetrics {
    pub const fn new(backend: BluetoothBackend) -> Self {
        Self {
            backend,
            connect_attempts: AtomicU64::new(0),
            connect_successes: AtomicU64::new(0),
            connect_failures: AtomicU64::new(0),
            reconnect_attempts: AtomicU64::new(0),
            reconnect_successes: AtomicU64::new(0),
            reconnect_failures: AtomicU64::new(0),
            pairing_attempts: AtomicU64::new(0),
            pairing_successes: AtomicU64::new(0),
            pairing_failures: AtomicU64::new(0),
            unexpected_drops: AtomicU64::new(0),
            connect_latency_ms: LatencyStats::new(),
            time_to_carplay_ms: LatencyStats::new(),
            pairing_latency_ms: LatencyStats::new(),
        }
    }

    pub fn backend(&self) -> BluetoothBackend {
        self.backend
    }

    /// Record one connection attempt and its latency in milliseconds.
    pub fn record_connect(&self, success: bool, latency_ms: u64) {
        increment_saturating(&self.connect_attempts, 1);
        if success {
            increment_saturating(&self.connect_successes, 1);
        } else {
            increment_saturating(&self.connect_failures, 1);
        }
        self.connect_latency_ms.record(latency_ms);
    }

    /// Record one reconnect attempt.
    pub fn record_reconnect(&self, success: bool) {
        increment_saturating(&self.reconnect_attempts, 1);
        if success {
            increment_saturating(&self.reconnect_successes, 1);
        } else {
            increment_saturating(&self.reconnect_failures, 1);
        }
    }

    /// Record one pairing attempt and its latency in milliseconds.
    pub fn record_pairing(&self, success: bool, latency_ms: u64) {
        increment_saturating(&self.pairing_attempts, 1);
        if success {
            increment_saturating(&self.pairing_successes, 1);
        } else {
            increment_saturating(&self.pairing_failures, 1);
        }
        self.pairing_latency_ms.record(latency_ms);
    }

    /// Record the elapsed time from connection start to CarPlay readiness.
    pub fn record_time_to_carplay(&self, latency_ms: u64) {
        self.time_to_carplay_ms.record(latency_ms);
    }

    /// Record an unexpected link drop.
    pub fn record_drop(&self) {
        increment_saturating(&self.unexpected_drops, 1);
    }

    /// Take a consistent-by-value point-in-time copy of all metrics.
    pub fn snapshot(&self) -> BtMetricsSnapshot {
        BtMetricsSnapshot {
            backend: self.backend,
            connect_attempts: self.connect_attempts.load(RELAXED),
            connect_successes: self.connect_successes.load(RELAXED),
            connect_failures: self.connect_failures.load(RELAXED),
            reconnect_attempts: self.reconnect_attempts.load(RELAXED),
            reconnect_successes: self.reconnect_successes.load(RELAXED),
            reconnect_failures: self.reconnect_failures.load(RELAXED),
            pairing_attempts: self.pairing_attempts.load(RELAXED),
            pairing_successes: self.pairing_successes.load(RELAXED),
            pairing_failures: self.pairing_failures.load(RELAXED),
            unexpected_drops: self.unexpected_drops.load(RELAXED),
            connect_latency_ms: self.connect_latency_ms.snapshot(),
            time_to_carplay_ms: self.time_to_carplay_ms.snapshot(),
            pairing_latency_ms: self.pairing_latency_ms.snapshot(),
        }
    }
}

/// Privacy-safe serializable snapshot. Contains only the backend tag and
/// bounded numeric aggregates; no MAC addresses, phone names or identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct BtMetricsSnapshot {
    pub backend: BluetoothBackend,
    pub connect_attempts: u64,
    pub connect_successes: u64,
    pub connect_failures: u64,
    pub reconnect_attempts: u64,
    pub reconnect_successes: u64,
    pub reconnect_failures: u64,
    pub pairing_attempts: u64,
    pub pairing_successes: u64,
    pub pairing_failures: u64,
    pub unexpected_drops: u64,
    pub connect_latency_ms: LatencySnapshot,
    pub time_to_carplay_ms: LatencySnapshot,
    pub pairing_latency_ms: LatencySnapshot,
}

/// Process-wide metrics tagged with the selected backend.
pub fn backend_metrics(backend: BluetoothBackend) -> &'static BtMetrics {
    static BLUEZ: OnceLock<BtMetrics> = OnceLock::new();
    static KERNEL: OnceLock<BtMetrics> = OnceLock::new();
    match backend {
        BluetoothBackend::Bluez => BLUEZ.get_or_init(|| BtMetrics::new(BluetoothBackend::Bluez)),
        BluetoothBackend::Kernel => KERNEL.get_or_init(|| BtMetrics::new(BluetoothBackend::Kernel)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn empty_snapshot(backend: BluetoothBackend) -> BtMetricsSnapshot {
        BtMetrics::new(backend).snapshot()
    }

    #[test]
    fn snapshots_are_tagged_by_backend() {
        assert_eq!(empty_snapshot(BluetoothBackend::Bluez).backend, BluetoothBackend::Bluez);
        assert_eq!(empty_snapshot(BluetoothBackend::Kernel).backend, BluetoothBackend::Kernel);
        assert_eq!(BtMetrics::new(BluetoothBackend::Kernel).backend(), BluetoothBackend::Kernel);
        assert_eq!(BtMetrics::new(BluetoothBackend::Bluez).backend(), BluetoothBackend::Bluez);
    }

    #[test]
    fn global_metrics_are_distinct_singletons_per_backend() {
        let bluez = backend_metrics(BluetoothBackend::Bluez);
        let kernel = backend_metrics(BluetoothBackend::Kernel);
        assert!(std::ptr::eq(bluez, backend_metrics(BluetoothBackend::Bluez)));
        assert!(std::ptr::eq(kernel, backend_metrics(BluetoothBackend::Kernel)));
        assert!(!std::ptr::eq(bluez, kernel));
        assert_eq!(bluez.backend(), BluetoothBackend::Bluez);
        assert_eq!(kernel.backend(), BluetoothBackend::Kernel);
    }

    #[test]
    fn zero_count_metrics_have_no_average_or_extreme_values() {
        for backend in [BluetoothBackend::Bluez, BluetoothBackend::Kernel] {
            let snapshot = empty_snapshot(backend);
            assert_eq!(snapshot.connect_attempts, 0);
            assert_eq!(snapshot.connect_successes, 0);
            assert_eq!(snapshot.connect_failures, 0);
            assert_eq!(snapshot.reconnect_attempts, 0);
            assert_eq!(snapshot.reconnect_successes, 0);
            assert_eq!(snapshot.reconnect_failures, 0);
            assert_eq!(snapshot.pairing_attempts, 0);
            assert_eq!(snapshot.pairing_successes, 0);
            assert_eq!(snapshot.pairing_failures, 0);
            assert_eq!(snapshot.unexpected_drops, 0);
            for latency in [snapshot.connect_latency_ms, snapshot.time_to_carplay_ms, snapshot.pairing_latency_ms] {
                assert_eq!(latency.count, 0);
                assert_eq!(latency.sum_ms, 0);
                assert_eq!(latency.min_ms, None);
                assert_eq!(latency.max_ms, None);
                assert_eq!(latency.average_ms, None);
                assert_eq!(latency.last_ms, None);
            }
        }
    }

    #[test]
    fn connect_counters_and_latency_stats() {
        for backend in [BluetoothBackend::Bluez, BluetoothBackend::Kernel] {
            let metrics = BtMetrics::new(backend);
            metrics.record_connect(true, 120);
            metrics.record_connect(false, 80);
            metrics.record_connect(true, 160);

            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.backend, backend);
            assert_eq!(snapshot.connect_attempts, 3);
            assert_eq!(snapshot.connect_successes, 2);
            assert_eq!(snapshot.connect_failures, 1);

            let latency = snapshot.connect_latency_ms;
            assert_eq!(latency.count, 3);
            assert_eq!(latency.min_ms, Some(80));
            assert_eq!(latency.max_ms, Some(160));
            assert_eq!(latency.sum_ms, 360);
            assert_eq!(latency.average_ms, Some(120.0));
            assert_eq!(latency.last_ms, Some(160));
            // Untouched latency series stay empty.
            assert_eq!(snapshot.time_to_carplay_ms.count, 0);
            assert_eq!(snapshot.pairing_latency_ms.count, 0);
        }
    }

    #[test]
    fn reconnect_counters() {
        for backend in [BluetoothBackend::Bluez, BluetoothBackend::Kernel] {
            let metrics = BtMetrics::new(backend);
            metrics.record_reconnect(true);
            metrics.record_reconnect(false);
            metrics.record_reconnect(true);
            metrics.record_reconnect(true);

            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.reconnect_attempts, 4);
            assert_eq!(snapshot.reconnect_successes, 3);
            assert_eq!(snapshot.reconnect_failures, 1);
            assert_eq!(snapshot.connect_attempts, 0);
        }
    }

    #[test]
    fn pairing_counters_and_latency_stats() {
        for backend in [BluetoothBackend::Bluez, BluetoothBackend::Kernel] {
            let metrics = BtMetrics::new(backend);
            metrics.record_pairing(true, 40);
            metrics.record_pairing(false, 10);
            metrics.record_pairing(true, 70);

            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.pairing_attempts, 3);
            assert_eq!(snapshot.pairing_successes, 2);
            assert_eq!(snapshot.pairing_failures, 1);

            let latency = snapshot.pairing_latency_ms;
            assert_eq!(latency.count, 3);
            assert_eq!(latency.min_ms, Some(10));
            assert_eq!(latency.max_ms, Some(70));
            assert_eq!(latency.sum_ms, 120);
            assert_eq!(latency.average_ms, Some(40.0));
            assert_eq!(latency.last_ms, Some(70));
        }
    }

    #[test]
    fn time_to_carplay_and_drop_metrics() {
        for backend in [BluetoothBackend::Bluez, BluetoothBackend::Kernel] {
            let metrics = BtMetrics::new(backend);
            metrics.record_time_to_carplay(500);
            metrics.record_time_to_carplay(900);
            metrics.record_time_to_carplay(700);
            metrics.record_drop();
            metrics.record_drop();

            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.unexpected_drops, 2);
            let latency = snapshot.time_to_carplay_ms;
            assert_eq!(latency.count, 3);
            assert_eq!(latency.min_ms, Some(500));
            assert_eq!(latency.max_ms, Some(900));
            assert_eq!(latency.sum_ms, 2100);
            assert_eq!(latency.average_ms, Some(700.0));
            assert_eq!(latency.last_ms, Some(700));
        }
    }

    #[test]
    fn fractional_average_and_single_sample() {
        let metrics = BtMetrics::new(BluetoothBackend::Kernel);
        metrics.record_connect(true, 5);
        let one = metrics.snapshot().connect_latency_ms;
        assert_eq!(one.min_ms, Some(5));
        assert_eq!(one.max_ms, Some(5));
        assert_eq!(one.average_ms, Some(5.0));
        assert_eq!(one.last_ms, Some(5));

        metrics.record_connect(true, 6);
        let two = metrics.snapshot().connect_latency_ms;
        assert_eq!(two.count, 2);
        assert_eq!(two.sum_ms, 11);
        assert_eq!(two.average_ms, Some(5.5));
        assert_eq!(two.min_ms, Some(5));
        assert_eq!(two.max_ms, Some(6));
        assert_eq!(two.last_ms, Some(6));
    }

    #[test]
    fn counters_saturate_instead_of_wrapping() {
        let backend_counters: [(&str, fn(&BtMetrics) -> u64); 10] = [
            ("connect_attempts", |m| m.snapshot().connect_attempts),
            ("connect_successes", |m| m.snapshot().connect_successes),
            ("connect_failures", |m| m.snapshot().connect_failures),
            ("reconnect_attempts", |m| m.snapshot().reconnect_attempts),
            ("reconnect_successes", |m| m.snapshot().reconnect_successes),
            ("reconnect_failures", |m| m.snapshot().reconnect_failures),
            ("pairing_attempts", |m| m.snapshot().pairing_attempts),
            ("pairing_successes", |m| m.snapshot().pairing_successes),
            ("pairing_failures", |m| m.snapshot().pairing_failures),
            ("unexpected_drops", |m| m.snapshot().unexpected_drops),
        ];
        assert_eq!(backend_counters.len(), 10);

        // Drive every individual counter to saturation.
        for backend in [BluetoothBackend::Bluez, BluetoothBackend::Kernel] {
            let m = BtMetrics::new(backend);
            m.connect_attempts.store(u64::MAX, RELAXED);
            m.connect_successes.store(u64::MAX, RELAXED);
            m.connect_failures.store(u64::MAX, RELAXED);
            m.reconnect_attempts.store(u64::MAX, RELAXED);
            m.reconnect_successes.store(u64::MAX, RELAXED);
            m.reconnect_failures.store(u64::MAX, RELAXED);
            m.pairing_attempts.store(u64::MAX, RELAXED);
            m.pairing_successes.store(u64::MAX, RELAXED);
            m.pairing_failures.store(u64::MAX, RELAXED);
            m.unexpected_drops.store(u64::MAX, RELAXED);
            m.connect_latency_ms.count.store(u64::MAX, RELAXED);
            m.connect_latency_ms.sum.store(u64::MAX - 1, RELAXED);
            m.time_to_carplay_ms.count.store(u64::MAX, RELAXED);
            m.time_to_carplay_ms.sum.store(u64::MAX - 1, RELAXED);
            m.pairing_latency_ms.count.store(u64::MAX, RELAXED);
            m.pairing_latency_ms.sum.store(u64::MAX - 1, RELAXED);

            m.record_connect(true, 100);
            m.record_connect(false, 100);
            m.record_reconnect(true);
            m.record_reconnect(false);
            m.record_pairing(true, 100);
            m.record_pairing(false, 100);
            m.record_time_to_carplay(100);
            m.record_drop();

            let snapshot = m.snapshot();
            for (name, field) in backend_counters {
                assert_eq!(field(&m), u64::MAX, "counter {name} wrapped");
            }
            for latency in [snapshot.connect_latency_ms, snapshot.time_to_carplay_ms, snapshot.pairing_latency_ms] {
                assert_eq!(latency.count, u64::MAX);
                assert_eq!(latency.sum_ms, u64::MAX);
            }
            assert_eq!(m.connect_attempts.load(RELAXED), u64::MAX);
            assert_eq!(m.connect_successes.load(RELAXED), u64::MAX);
            assert_eq!(m.connect_failures.load(RELAXED), u64::MAX);
            assert_eq!(m.reconnect_attempts.load(RELAXED), u64::MAX);
            assert_eq!(m.reconnect_successes.load(RELAXED), u64::MAX);
            assert_eq!(m.reconnect_failures.load(RELAXED), u64::MAX);
            assert_eq!(m.pairing_attempts.load(RELAXED), u64::MAX);
            assert_eq!(m.pairing_successes.load(RELAXED), u64::MAX);
            assert_eq!(m.pairing_failures.load(RELAXED), u64::MAX);
            assert_eq!(m.unexpected_drops.load(RELAXED), u64::MAX);
        }
    }

    #[test]
    fn near_saturation_increment_clamps_to_max() {
        let m = BtMetrics::new(BluetoothBackend::Bluez);
        m.unexpected_drops.store(u64::MAX - 1, RELAXED);
        m.record_drop();
        m.record_drop();
        m.record_drop();
        assert_eq!(m.snapshot().unexpected_drops, u64::MAX);

        m.connect_latency_ms.sum.store(u64::MAX - 3, RELAXED);
        m.record_connect(true, 10);
        assert_eq!(m.connect_latency_ms.sum.load(RELAXED), u64::MAX);
        assert_eq!(m.connect_latency_ms.last.load(RELAXED), 10);
    }

    #[test]
    fn snapshots_are_isolated_from_later_updates() {
        let metrics = BtMetrics::new(BluetoothBackend::Bluez);
        metrics.record_connect(true, 100);
        let before = metrics.snapshot();
        metrics.record_connect(false, 300);
        metrics.record_drop();

        assert_eq!(before.connect_attempts, 1);
        assert_eq!(before.connect_successes, 1);
        assert_eq!(before.connect_failures, 0);
        assert_eq!(before.connect_latency_ms.last_ms, Some(100));
        assert_eq!(before.unexpected_drops, 0);

        let after = metrics.snapshot();
        assert_eq!(after.connect_attempts, 2);
        assert_eq!(after.connect_latency_ms.last_ms, Some(300));
        assert_eq!(after.unexpected_drops, 1);
    }

    #[test]
    fn concurrent_updates_are_lossless() {
        let metrics = Arc::new(BtMetrics::new(BluetoothBackend::Kernel));
        let threads = 8;
        let per_thread = 500;
        let mut handles = Vec::new();
        for i in 0..threads {
            let metrics = Arc::clone(&metrics);
            handles.push(std::thread::spawn(move || {
                for j in 0..per_thread {
                    let success = (i + j) % 2 == 0;
                    metrics.record_connect(success, (j + 1) as u64);
                    if j % 5 == 0 {
                        metrics.record_drop();
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let snapshot = metrics.snapshot();
        let total = (threads * per_thread) as u64;
        assert_eq!(snapshot.connect_attempts, total);
        assert_eq!(snapshot.connect_successes + snapshot.connect_failures, total);
        assert_eq!(snapshot.unexpected_drops, (threads * (per_thread / 5)) as u64);
        let latency = snapshot.connect_latency_ms;
        assert_eq!(latency.count, total);
        assert_eq!(latency.min_ms, Some(1));
        assert_eq!(latency.max_ms, Some(per_thread as u64));
        let expected_sum = threads as u64 * (per_thread as u64 * (per_thread as u64 + 1) / 2);
        assert_eq!(latency.sum_ms, expected_sum);
        assert!(latency.last_ms.is_some());
    }

    #[test]
    fn snapshot_serialization_is_clean_and_contains_no_identifiers() {
        let metrics = BtMetrics::new(BluetoothBackend::Kernel);
        metrics.record_connect(true, 42);
        metrics.record_reconnect(false);
        metrics.record_pairing(true, 99);
        metrics.record_time_to_carplay(250);
        metrics.record_drop();
        let snapshot = metrics.snapshot();

        let json = serde_json::to_string(&snapshot).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["backend"], "kernel");
        assert_eq!(value["connect_attempts"], 1);
        assert_eq!(value["connect_latency_ms"]["average_ms"], 42.0);

        let top_level: BTreeSet<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
        let expected_keys: BTreeSet<&str> = [
            "backend",
            "connect_attempts",
            "connect_successes",
            "connect_failures",
            "reconnect_attempts",
            "reconnect_successes",
            "reconnect_failures",
            "pairing_attempts",
            "pairing_successes",
            "pairing_failures",
            "unexpected_drops",
            "connect_latency_ms",
            "time_to_carplay_ms",
            "pairing_latency_ms",
        ]
        .into_iter()
        .collect();
        assert_eq!(top_level, expected_keys);

        // The only string in the serialized snapshot is the backend tag.
        fn assert_only_backend_string(value: &serde_json::Value) {
            match value {
                serde_json::Value::String(s) => assert_eq!(s, "kernel"),
                serde_json::Value::Object(map) => {
                    for (key, nested) in map {
                        for forbidden in ["mac", "address", "phone", "name", "identifier", "peer", "path"] {
                            assert!(!key.to_ascii_lowercase().contains(forbidden), "unexpected sensitive key {key}");
                        }
                        assert_only_backend_string(nested);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        assert_only_backend_string(item);
                    }
                }
                _ => {}
            }
        }
        assert_only_backend_string(&value);

        let debug = format!("{:?}", snapshot);
        assert!(debug.contains("Kernel"));
        assert!(debug.contains("connect_attempts: 1"));
        assert!(!debug.contains("mac"));
        assert!(!debug.contains("phone"));
        assert!(!debug.contains("AA:BB"));
        assert_eq!(json.matches("kernel").count(), 1);

        let bluez = BtMetrics::new(BluetoothBackend::Bluez).snapshot();
        let bluez_json = serde_json::to_value(bluez).unwrap();
        assert_eq!(bluez_json["backend"], "bluez");
    }
}
