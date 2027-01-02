//! Bounded, privacy-safe per-backend Bluetooth metrics.
//!
//! Hot-path updates take a single bounded mutex and perform no allocation:
//! every counter and latency statistic is a fixed-size `u64` inside one
//! [`Mutex`], so the module builds on targets without 64-bit atomics (such as
//! MIPS32) and snapshots are point-in-time consistent. Snapshots expose only
//! the backend discriminator and numeric aggregates; they never carry device
//! addresses, phone names, adapter paths, or any other identifier.

use crate::BluetoothBackend;
use serde::Serialize;
use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    time::Instant,
};

/// Convert a monotonic start instant to whole elapsed milliseconds for metrics.
pub(crate) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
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

/// Fixed-size latency summary (count/sum/min/max/last).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LatencyStats {
    count: u64,
    sum: u64,
    min: Option<u64>,
    max: Option<u64>,
    last: Option<u64>,
}

impl LatencyStats {
    const fn new() -> Self {
        Self {
            count: 0,
            sum: 0,
            min: None,
            max: None,
            last: None,
        }
    }

    fn record(&mut self, latency_ms: u64) {
        self.count = self.count.saturating_add(1);
        self.sum = self.sum.saturating_add(latency_ms);
        self.min = Some(self.min.map_or(latency_ms, |min| min.min(latency_ms)));
        self.max = Some(self.max.map_or(latency_ms, |max| max.max(latency_ms)));
        self.last = Some(latency_ms);
    }

    fn snapshot(&self) -> LatencySnapshot {
        LatencySnapshot {
            count: self.count,
            min_ms: self.min,
            max_ms: self.max,
            sum_ms: self.sum,
            average_ms: (self.count > 0).then(|| self.sum as f64 / self.count as f64),
            last_ms: self.last,
        }
    }
}

#[derive(Debug)]
struct BtMetricsState {
    connect_attempts: u64,
    connect_successes: u64,
    connect_failures: u64,
    reconnect_attempts: u64,
    reconnect_successes: u64,
    reconnect_failures: u64,
    pairing_attempts: u64,
    pairing_successes: u64,
    pairing_failures: u64,
    unexpected_drops: u64,
    connect_latency_ms: LatencyStats,
    time_to_carplay_ms: LatencyStats,
    pairing_latency_ms: LatencyStats,
}

impl BtMetricsState {
    const fn new() -> Self {
        Self {
            connect_attempts: 0,
            connect_successes: 0,
            connect_failures: 0,
            reconnect_attempts: 0,
            reconnect_successes: 0,
            reconnect_failures: 0,
            pairing_attempts: 0,
            pairing_successes: 0,
            pairing_failures: 0,
            unexpected_drops: 0,
            connect_latency_ms: LatencyStats::new(),
            time_to_carplay_ms: LatencyStats::new(),
            pairing_latency_ms: LatencyStats::new(),
        }
    }
}

/// Per-backend Bluetooth counters and latency summaries.
#[derive(Debug)]
pub struct BtMetrics {
    backend: BluetoothBackend,
    state: Mutex<BtMetricsState>,
}

impl BtMetrics {
    pub const fn new(backend: BluetoothBackend) -> Self {
        Self {
            backend,
            state: Mutex::new(BtMetricsState::new()),
        }
    }

    pub fn backend(&self) -> BluetoothBackend {
        self.backend
    }

    fn lock(&self) -> MutexGuard<'_, BtMetricsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record one connection attempt and its latency in milliseconds.
    pub fn record_connect(&self, success: bool, latency_ms: u64) {
        let mut state = self.lock();
        Self::record_connect_counts(&mut state, success);
        state.connect_latency_ms.record(latency_ms);
    }

    /// Record a passive inbound connection attempt without adding its
    /// near-zero callback latency to the outbound connect latency summary.
    pub fn record_connect_without_latency(&self, success: bool) {
        let mut state = self.lock();
        Self::record_connect_counts(&mut state, success);
    }

    fn record_connect_counts(state: &mut BtMetricsState, success: bool) {
        state.connect_attempts = state.connect_attempts.saturating_add(1);
        if success {
            state.connect_successes = state.connect_successes.saturating_add(1);
        } else {
            state.connect_failures = state.connect_failures.saturating_add(1);
        }
    }

    /// Record one reconnect attempt.
    pub fn record_reconnect(&self, success: bool) {
        let mut state = self.lock();
        state.reconnect_attempts = state.reconnect_attempts.saturating_add(1);
        if success {
            state.reconnect_successes = state.reconnect_successes.saturating_add(1);
        } else {
            state.reconnect_failures = state.reconnect_failures.saturating_add(1);
        }
    }

    /// Record one pairing attempt and its latency in milliseconds.
    pub fn record_pairing(&self, success: bool, latency_ms: u64) {
        let mut state = self.lock();
        Self::record_pairing_counts(&mut state, success);
        state.pairing_latency_ms.record(latency_ms);
    }

    /// Record an immediate refused/legacy pairing outcome without adding a
    /// meaningless near-zero sample to the pairing latency summary.
    pub fn record_pairing_without_latency(&self, success: bool) {
        let mut state = self.lock();
        Self::record_pairing_counts(&mut state, success);
    }

    fn record_pairing_counts(state: &mut BtMetricsState, success: bool) {
        state.pairing_attempts = state.pairing_attempts.saturating_add(1);
        if success {
            state.pairing_successes = state.pairing_successes.saturating_add(1);
        } else {
            state.pairing_failures = state.pairing_failures.saturating_add(1);
        }
    }

    /// Record the elapsed time from connection start to CarPlay readiness.
    pub fn record_time_to_carplay(&self, latency_ms: u64) {
        self.lock().time_to_carplay_ms.record(latency_ms);
    }

    /// Record an unexpected link drop.
    pub fn record_drop(&self) {
        let mut state = self.lock();
        state.unexpected_drops = state.unexpected_drops.saturating_add(1);
    }

    /// Take a point-in-time consistent copy of all metrics.
    pub fn snapshot(&self) -> BtMetricsSnapshot {
        let state = self.lock();
        BtMetricsSnapshot {
            backend: self.backend,
            connect_attempts: state.connect_attempts,
            connect_successes: state.connect_successes,
            connect_failures: state.connect_failures,
            reconnect_attempts: state.reconnect_attempts,
            reconnect_successes: state.reconnect_successes,
            reconnect_failures: state.reconnect_failures,
            pairing_attempts: state.pairing_attempts,
            pairing_successes: state.pairing_successes,
            pairing_failures: state.pairing_failures,
            unexpected_drops: state.unexpected_drops,
            connect_latency_ms: state.connect_latency_ms.snapshot(),
            time_to_carplay_ms: state.time_to_carplay_ms.snapshot(),
            pairing_latency_ms: state.pairing_latency_ms.snapshot(),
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

static BLUEZ_METRICS: BtMetrics = BtMetrics::new(BluetoothBackend::Bluez);
static KERNEL_METRICS: BtMetrics = BtMetrics::new(BluetoothBackend::Kernel);

/// Process-wide metrics tagged with the selected backend.
pub fn backend_metrics(backend: BluetoothBackend) -> &'static BtMetrics {
    match backend {
        BluetoothBackend::Bluez => &BLUEZ_METRICS,
        BluetoothBackend::Kernel => &KERNEL_METRICS,
    }
}

/// Records one outbound connection attempt on completion, or as a failed
/// attempt if the caller cancels/drops the future before it completes.
pub(crate) struct ConnectAttemptGuard {
    backend: BluetoothBackend,
    started: Instant,
    reconnect: bool,
    finished: bool,
}

impl ConnectAttemptGuard {
    pub(crate) fn new(backend: BluetoothBackend, started: Instant, reconnect: bool) -> Self {
        Self {
            backend,
            started,
            reconnect,
            finished: false,
        }
    }

    pub(crate) fn finish(mut self, success: bool) {
        self.finished = true;
        let metrics = backend_metrics(self.backend);
        metrics.record_connect(success, elapsed_ms(self.started));
        if self.reconnect {
            metrics.record_reconnect(success);
        }
    }
}

impl Drop for ConnectAttemptGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let metrics = backend_metrics(self.backend);
        metrics.record_connect(false, elapsed_ms(self.started));
        if self.reconnect {
            metrics.record_reconnect(false);
        }
    }
}

/// Serialize tests that assert deltas on the process-wide metrics.
#[cfg(test)]
pub(crate) fn lock_metrics_tests() -> MutexGuard<'static, ()> {
    static METRICS_TEST_LOCK: Mutex<()> = Mutex::new(());
    METRICS_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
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
    fn inbound_connect_without_latency_does_not_pollute_latency_summary() {
        let metrics = BtMetrics::new(BluetoothBackend::Bluez);
        metrics.record_connect_without_latency(true);
        metrics.record_connect_without_latency(false);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.connect_attempts, 2);
        assert_eq!(snapshot.connect_successes, 1);
        assert_eq!(snapshot.connect_failures, 1);
        assert_eq!(snapshot.connect_latency_ms.count, 0);
        assert_eq!(snapshot.connect_latency_ms.min_ms, None);
    }

    #[test]
    fn pairing_without_latency_records_outcome_only() {
        let metrics = BtMetrics::new(BluetoothBackend::Kernel);
        metrics.record_pairing_without_latency(false);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.pairing_attempts, 1);
        assert_eq!(snapshot.pairing_failures, 1);
        assert_eq!(snapshot.pairing_latency_ms.count, 0);
        assert_eq!(snapshot.pairing_latency_ms.min_ms, None);
    }

    #[test]
    fn dropped_connect_guard_records_cancelled_attempt_only_for_own_backend() {
        let _guard = lock_metrics_tests();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        {
            let _attempt = ConnectAttemptGuard::new(BluetoothBackend::Kernel, Instant::now(), true);
        }
        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(kernel.connect_attempts, kernel_before.connect_attempts + 1);
        assert_eq!(kernel.connect_failures, kernel_before.connect_failures + 1);
        assert_eq!(kernel.connect_successes, kernel_before.connect_successes);
        assert_eq!(kernel.connect_latency_ms.count, kernel_before.connect_latency_ms.count + 1);
        assert_eq!(kernel.reconnect_attempts, kernel_before.reconnect_attempts + 1);
        assert_eq!(kernel.reconnect_failures, kernel_before.reconnect_failures + 1);
        assert_eq!(bluez, bluez_before);
    }

    #[test]
    fn finished_connect_guard_records_once() {
        let _guard = lock_metrics_tests();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        ConnectAttemptGuard::new(BluetoothBackend::Bluez, Instant::now(), true).finish(true);
        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(bluez.connect_attempts, bluez_before.connect_attempts + 1);
        assert_eq!(bluez.connect_successes, bluez_before.connect_successes + 1);
        assert_eq!(bluez.connect_failures, bluez_before.connect_failures);
        assert_eq!(bluez.reconnect_attempts, bluez_before.reconnect_attempts + 1);
        assert_eq!(bluez.reconnect_successes, bluez_before.reconnect_successes + 1);
        assert_eq!(kernel, kernel_before);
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
            for latency in [
                snapshot.connect_latency_ms,
                snapshot.time_to_carplay_ms,
                snapshot.pairing_latency_ms,
            ] {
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
        for backend in [BluetoothBackend::Bluez, BluetoothBackend::Kernel] {
            let m = BtMetrics::new(backend);
            {
                let mut state = m.lock();
                state.connect_attempts = u64::MAX;
                state.connect_successes = u64::MAX;
                state.connect_failures = u64::MAX;
                state.reconnect_attempts = u64::MAX;
                state.reconnect_successes = u64::MAX;
                state.reconnect_failures = u64::MAX;
                state.pairing_attempts = u64::MAX;
                state.pairing_successes = u64::MAX;
                state.pairing_failures = u64::MAX;
                state.unexpected_drops = u64::MAX;
                state.connect_latency_ms.count = u64::MAX;
                state.connect_latency_ms.sum = u64::MAX - 1;
                state.time_to_carplay_ms.count = u64::MAX;
                state.time_to_carplay_ms.sum = u64::MAX - 1;
                state.pairing_latency_ms.count = u64::MAX;
                state.pairing_latency_ms.sum = u64::MAX - 1;
            }

            m.record_connect(true, 100);
            m.record_connect(false, 100);
            m.record_reconnect(true);
            m.record_reconnect(false);
            m.record_pairing(true, 100);
            m.record_pairing(false, 100);
            m.record_time_to_carplay(100);
            m.record_drop();

            let snapshot = m.snapshot();
            assert_eq!(snapshot.connect_attempts, u64::MAX);
            assert_eq!(snapshot.connect_successes, u64::MAX);
            assert_eq!(snapshot.connect_failures, u64::MAX);
            assert_eq!(snapshot.reconnect_attempts, u64::MAX);
            assert_eq!(snapshot.reconnect_successes, u64::MAX);
            assert_eq!(snapshot.reconnect_failures, u64::MAX);
            assert_eq!(snapshot.pairing_attempts, u64::MAX);
            assert_eq!(snapshot.pairing_successes, u64::MAX);
            assert_eq!(snapshot.pairing_failures, u64::MAX);
            assert_eq!(snapshot.unexpected_drops, u64::MAX);
            for latency in [
                snapshot.connect_latency_ms,
                snapshot.time_to_carplay_ms,
                snapshot.pairing_latency_ms,
            ] {
                assert_eq!(latency.count, u64::MAX);
                assert_eq!(latency.sum_ms, u64::MAX);
            }
        }
    }

    #[test]
    fn near_saturation_increment_clamps_to_max() {
        let m = BtMetrics::new(BluetoothBackend::Bluez);
        m.lock().unexpected_drops = u64::MAX - 1;
        m.record_drop();
        m.record_drop();
        m.record_drop();
        assert_eq!(m.snapshot().unexpected_drops, u64::MAX);

        m.lock().connect_latency_ms.sum = u64::MAX - 3;
        m.record_connect(true, 10);
        let latency = m.snapshot().connect_latency_ms;
        assert_eq!(latency.sum_ms, u64::MAX);
        assert_eq!(latency.last_ms, Some(10));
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
    fn concurrent_updates_are_lossless_and_snapshots_stay_consistent() {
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
        let reader_metrics = Arc::clone(&metrics);
        let reader = std::thread::spawn(move || {
            for _ in 0..2000 {
                let latency = reader_metrics.snapshot().connect_latency_ms;
                if let (Some(average), Some(max), Some(min)) = (latency.average_ms, latency.max_ms, latency.min_ms) {
                    assert!(average <= max as f64, "average {average} exceeded max {max}");
                    assert!(average >= min as f64, "average {average} below min {min}");
                }
            }
        });
        for handle in handles {
            handle.join().unwrap();
        }
        reader.join().unwrap();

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
        assert!(latency.average_ms.unwrap() <= latency.max_ms.unwrap() as f64);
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

        let top_level: BTreeSet<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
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
