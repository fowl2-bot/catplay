//! Deterministic, host-only model of the car-facing CDC-NCM transmit path.
//!
//! The model represents one shared FIFO netdev queue, NTB aggregation with a
//! byte/datagram cap and a flush deadline, a finite pool of USB requests, and a
//! serialised USB service. It is an offline analytical tool: nothing here
//! measures a real controller or head unit, and a modelled request completion
//! is the HCD/driver boundary (S2), never head-unit receipt (H0).
//!
//! Time is integer nanoseconds and every decision is ordered by an explicit
//! `(time, rank, sequence)` key, so identical input always produces an
//! identical trace.

use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, VecDeque},
};

pub type Nanos = u64;

pub const NS_PER_SEC: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    Audio,
    Video,
    Control,
}

impl Class {
    pub const ALL: [Class; 3] = [Class::Audio, Class::Video, Class::Control];

    pub fn label(self) -> &'static str {
        match self {
            Class::Audio => "audio",
            Class::Video => "video",
            Class::Control => "control",
        }
    }
}

/// A bounded synthetic source. `count` is the number of period ticks; each tick
/// emits `burst` datagrams spaced by `burst_spacing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flow {
    pub class: Class,
    pub datagram_bytes: u64,
    pub period: Nanos,
    pub offset: Nanos,
    pub burst: u32,
    pub burst_spacing: Nanos,
    pub count: u64,
}

impl Flow {
    pub fn periodic(class: Class, datagram_bytes: u64, period: Nanos, count: u64) -> Self {
        Self {
            class,
            datagram_bytes,
            period,
            offset: 0,
            burst: 1,
            burst_spacing: 0,
            count,
        }
    }

    pub fn single(class: Class, datagram_bytes: u64, at: Nanos) -> Self {
        Self {
            class,
            datagram_bytes,
            period: 1,
            offset: at,
            burst: 1,
            burst_spacing: 0,
            count: 1,
        }
    }

    pub fn burst(class: Class, datagram_bytes: u64, period: Nanos, burst: u32, burst_spacing: Nanos, count: u64) -> Self {
        Self {
            class,
            datagram_bytes,
            period,
            offset: 0,
            burst,
            burst_spacing,
            count,
        }
    }

    pub fn arrivals(self) -> impl Iterator<Item = (Nanos, Class, u64)> {
        (0..self.count).flat_map(move |tick| {
            let base = self.offset + tick * self.period;
            (0..self.burst).map(move |n| (base + n as u64 * self.burst_spacing, self.class, self.datagram_bytes))
        })
    }
}

/// Model inputs. Every value is a modelling assumption unless a scenario
/// comment cites a source; none is a verified target setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Maximum time a datagram waits in an open NTB before it is flushed.
    pub aggregation_deadline: Nanos,
    /// NTB byte cap (NTH/NDP aggregate payload ceiling).
    pub ntb_max_bytes: u64,
    /// NTB datagram cap (NDP entry ceiling).
    pub ntb_max_datagrams: u32,
    /// Modelled sustained USB bulk service rate in bytes per second.
    pub service_bytes_per_sec: u64,
    /// Fixed per-request cost (URB submission/completion bookkeeping).
    pub request_overhead: Nanos,
    /// Number of USB requests that may be sealed or in flight at once.
    pub max_inflight_requests: u32,
    /// Datagrams the netdev queue can hold before dropping.
    pub queue_capacity: u32,
    pub flows: Vec<Flow>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            aggregation_deadline: 500_000,
            ntb_max_bytes: 16_384,
            ntb_max_datagrams: 32,
            service_bytes_per_sec: 40_000_000,
            request_overhead: 5_000,
            max_inflight_requests: 2,
            queue_capacity: 1000,
            flows: Vec::new(),
        }
    }
}

impl Config {
    fn validate(&self) {
        assert!(self.aggregation_deadline > 0, "aggregation deadline must be positive");
        assert!(self.ntb_max_bytes > 0, "NTB byte cap must be positive");
        assert!(self.ntb_max_datagrams > 0, "NTB datagram cap must be positive");
        assert!(self.service_bytes_per_sec > 0, "service rate must be positive");
        assert!(self.max_inflight_requests > 0, "request pool must be non-empty");
        assert!(self.queue_capacity > 0, "queue capacity must be positive");
        for flow in &self.flows {
            assert!(flow.datagram_bytes > 0, "datagram size must be positive");
            assert!(flow.burst > 0, "burst must be positive");
            assert!(flow.count > 0, "flow must produce at least one tick");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// The netdev queue was full (tx_queue_len exhausted).
    QueueFull,
    /// One datagram exceeded the NTB byte cap and can never be aggregated.
    Oversize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drop {
    pub class: Class,
    pub at: Nanos,
    pub bytes: u64,
    pub reason: DropReason,
}

/// Per-datagram lineage. `enqueued` is S0, `submitted` is S1 (NTB sealed and
/// bulk request submitted) and `completed` is S2 (URB completion).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub class: Class,
    pub bytes: u64,
    pub request: u32,
    pub enqueued: Nanos,
    pub sealed: Nanos,
    pub submitted: Nanos,
    pub completed: Nanos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: u32,
    pub bytes: u64,
    pub datagrams: u32,
    pub sealed: Nanos,
    pub submitted: Nanos,
    pub service_start: Nanos,
    pub completed: Nanos,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub samples: Vec<Sample>,
    pub drops: Vec<Drop>,
    pub requests: Vec<Request>,
    pub max_queue_depth: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Distribution {
    pub samples: usize,
    pub p50: Nanos,
    pub p95: Nanos,
    pub p99: Nanos,
    pub max: Nanos,
}

/// Nearest-rank percentile: the `ceil(p/100 * n)`-th smallest value, 1-based.
/// The method is fixed so fixtures can assert exact values.
pub fn distribution(mut values: Vec<Nanos>) -> Distribution {
    assert!(!values.is_empty(), "empty distribution has no percentile");
    values.sort_unstable();
    let n = values.len();
    let pick = |p: usize| values[(p * n).div_ceil(100).max(1) - 1];
    Distribution {
        samples: n,
        p50: pick(50),
        p95: pick(95),
        p99: pick(99),
        max: values[n - 1],
    }
}

fn optional_distribution(values: Vec<Nanos>) -> Option<Distribution> {
    if values.is_empty() { None } else { Some(distribution(values)) }
}

/// Stage metrics are marginal per-datagram distributions. `s0_s2` is built from
/// each datagram's own total, never by adding the stage percentiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassMetrics {
    pub class: Class,
    pub offered: u64,
    pub delivered: u64,
    pub dropped_queue_full: u64,
    pub dropped_oversize: u64,
    pub bytes_delivered: u64,
    pub s0_s1: Option<Distribution>,
    pub s1_s2: Option<Distribution>,
    pub s0_s2: Option<Distribution>,
}

pub fn class_metrics(class: Class, samples: &[Sample], drops: &[Drop]) -> ClassMetrics {
    let own: Vec<&Sample> = samples.iter().filter(|s| s.class == class).collect();
    let own_drops: Vec<&Drop> = drops.iter().filter(|d| d.class == class).collect();
    ClassMetrics {
        class,
        offered: (own.len() + own_drops.len()) as u64,
        delivered: own.len() as u64,
        dropped_queue_full: own_drops
            .iter()
            .filter(|d| d.reason == DropReason::QueueFull)
            .count() as u64,
        dropped_oversize: own_drops
            .iter()
            .filter(|d| d.reason == DropReason::Oversize)
            .count() as u64,
        bytes_delivered: own.iter().map(|s| s.bytes).sum(),
        s0_s1: optional_distribution(own.iter().map(|s| s.submitted - s.enqueued).collect()),
        s1_s2: optional_distribution(own.iter().map(|s| s.completed - s.submitted).collect()),
        s0_s2: optional_distribution(own.iter().map(|s| s.completed - s.enqueued).collect()),
    }
}

impl Run {
    pub fn class_metrics(&self, class: Class) -> ClassMetrics {
        class_metrics(class, &self.samples, &self.drops)
    }

    /// Structural checks that must hold for every run, independent of the
    /// parameter choice. These catch lineage, accounting and byte-cap errors.
    pub fn assert_invariants(&self) {
        for sample in &self.samples {
            assert!(
                sample.enqueued <= sample.sealed && sample.sealed <= sample.submitted && sample.submitted <= sample.completed,
                "sample lineage must be monotone: {sample:?}"
            );
        }
        assert_eq!(
            self.requests
                .iter()
                .enumerate()
                .filter(|(i, r)| r.id as usize == *i)
                .count(),
            self.requests.len()
        );
        let mut previous_completed = 0;
        for request in &self.requests {
            assert!(request.datagrams > 0, "request must carry a datagram");
            assert!(request.sealed <= request.submitted, "request sealed after submit");
            assert!(request.submitted <= request.service_start, "service before submit");
            assert!(request.service_start >= previous_completed, "USB service overlapped");
            assert!(request.service_start < request.completed, "zero-length service");
            let own: Vec<&Sample> = self
                .samples
                .iter()
                .filter(|s| s.request == request.id)
                .collect();
            assert_eq!(own.len() as u32, request.datagrams, "request datagram count mismatch");
            assert_eq!(
                own.iter().map(|s| s.bytes).sum::<u64>(),
                request.bytes,
                "request byte count mismatch"
            );
            assert!(
                own.iter()
                    .all(|s| s.sealed == request.sealed && s.submitted == request.submitted && s.completed == request.completed)
            );
            previous_completed = request.completed;
        }
        // Every delivered datagram belongs to exactly one request.
        assert_eq!(
            self.samples.len() as u64,
            self.requests
                .iter()
                .map(|r| r.datagrams as u64)
                .sum::<u64>()
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Arrival { class: Class, bytes: u64 },
    Timer { token: u64 },
    Complete { request: u32 },
}

/// Equal timestamps are ordered arrivals, then flush timers, then completions.
/// The order is part of the model contract and is covered by fixtures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scheduled {
    at: Nanos,
    rank: u8,
    seq: u64,
    event: Event,
}

impl Ord for Scheduled {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.at, self.rank, self.seq).cmp(&(other.at, other.rank, other.seq))
    }
}

impl PartialOrd for Scheduled {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct Pending {
    entries: Vec<(Class, u64, Nanos)>,
    bytes: u64,
    sealed: Nanos,
}

pub struct Engine {
    cfg: Config,
    now: Nanos,
    seq: u64,
    events: BinaryHeap<Reverse<Scheduled>>,
    queue: VecDeque<(Class, u64, Nanos)>,
    ntb: Vec<(Class, u64, Nanos)>,
    ntb_bytes: u64,
    timer_token: u64,
    pending: VecDeque<Pending>,
    inflight: u32,
    bus_free_at: Nanos,
    next_request: u32,
    samples: Vec<Sample>,
    drops: Vec<Drop>,
    requests: Vec<Request>,
    max_queue_depth: u32,
}

impl Engine {
    pub fn new(cfg: Config) -> Self {
        cfg.validate();
        let mut events = BinaryHeap::new();
        let mut seq = 0;
        for flow in &cfg.flows {
            for (at, class, bytes) in flow.arrivals() {
                seq += 1;
                events.push(Reverse(Scheduled {
                    at,
                    rank: 0,
                    seq,
                    event: Event::Arrival { class, bytes },
                }));
            }
        }
        Self {
            cfg,
            now: 0,
            seq,
            events,
            queue: VecDeque::new(),
            ntb: Vec::new(),
            ntb_bytes: 0,
            timer_token: 0,
            pending: VecDeque::new(),
            inflight: 0,
            bus_free_at: 0,
            next_request: 0,
            samples: Vec::new(),
            drops: Vec::new(),
            requests: Vec::new(),
            max_queue_depth: 0,
        }
    }

    fn schedule(&mut self, at: Nanos, rank: u8, event: Event) {
        self.seq += 1;
        self.events.push(Reverse(Scheduled {
            at,
            rank,
            seq: self.seq,
            event,
        }));
    }

    fn serialization(&self, bytes: u64) -> Nanos {
        (bytes as u128 * NS_PER_SEC as u128).div_ceil(self.cfg.service_bytes_per_sec as u128) as Nanos
    }

    fn flush(&mut self, now: Nanos) {
        if self.ntb.is_empty() {
            return;
        }
        self.timer_token += 1;
        let entries = std::mem::take(&mut self.ntb);
        let bytes = std::mem::replace(&mut self.ntb_bytes, 0);
        self.pending.push_back(Pending {
            entries,
            bytes,
            sealed: now,
        });
        self.try_submit(now);
    }

    fn try_submit(&mut self, now: Nanos) {
        while self.inflight < self.cfg.max_inflight_requests {
            let Some(pending) = self.pending.pop_front() else { break };
            let id = self.next_request;
            self.next_request += 1;
            let submitted = now;
            let service_start = submitted.max(self.bus_free_at);
            let completed = service_start + self.serialization(pending.bytes) + self.cfg.request_overhead;
            self.bus_free_at = completed;
            self.inflight += 1;
            self.requests.push(Request {
                id,
                bytes: pending.bytes,
                datagrams: pending.entries.len() as u32,
                sealed: pending.sealed,
                submitted,
                service_start,
                completed,
            });
            for (class, bytes, enqueued) in pending.entries {
                self.samples.push(Sample {
                    class,
                    bytes,
                    request: id,
                    enqueued,
                    sealed: pending.sealed,
                    submitted,
                    completed,
                });
            }
            self.schedule(completed, 2, Event::Complete { request: id });
        }
    }

    fn drain(&mut self, now: Nanos) {
        loop {
            let Some(&(class, bytes, enqueued)) = self.queue.front() else {
                break;
            };
            if bytes > self.cfg.ntb_max_bytes {
                self.queue.pop_front();
                self.drops.push(Drop {
                    class,
                    at: now,
                    bytes,
                    reason: DropReason::Oversize,
                });
                continue;
            }
            let ntb_full = self.ntb_bytes + bytes > self.cfg.ntb_max_bytes || self.ntb.len() >= self.cfg.ntb_max_datagrams as usize;
            if ntb_full {
                debug_assert!(!self.ntb.is_empty(), "a datagram that fits cannot be rejected by an empty NTB");
                self.flush(now);
                continue;
            }
            if self.ntb.is_empty() && self.inflight + self.pending.len() as u32 >= self.cfg.max_inflight_requests {
                break;
            }
            self.queue.pop_front();
            self.ntb.push((class, bytes, enqueued));
            self.ntb_bytes += bytes;
            if self.ntb.len() == 1 {
                self.timer_token += 1;
                let token = self.timer_token;
                self.schedule(now + self.cfg.aggregation_deadline, 1, Event::Timer { token });
            }
            if self.ntb_bytes >= self.cfg.ntb_max_bytes || self.ntb.len() >= self.cfg.ntb_max_datagrams as usize {
                self.flush(now);
            }
        }
    }

    pub fn run(mut self) -> Run {
        while let Some(Reverse(next)) = self.events.pop() {
            self.now = next.at;
            match next.event {
                Event::Arrival { class, bytes } => {
                    if self.queue.len() >= self.cfg.queue_capacity as usize {
                        self.drops.push(Drop {
                            class,
                            at: self.now,
                            bytes,
                            reason: DropReason::QueueFull,
                        });
                    } else {
                        self.queue.push_back((class, bytes, self.now));
                        self.max_queue_depth = self.max_queue_depth.max(self.queue.len() as u32);
                    }
                    self.drain(self.now);
                }
                Event::Timer { token } => {
                    if token == self.timer_token && !self.ntb.is_empty() {
                        self.flush(self.now);
                    }
                }
                Event::Complete { request: _ } => {
                    self.inflight -= 1;
                    self.try_submit(self.now);
                    self.drain(self.now);
                }
            }
        }
        assert!(self.pending.is_empty(), "run ended with unsubmitted NTBs");
        assert_eq!(self.inflight, 0, "run ended with requests in flight");
        self.samples
            .sort_by_key(|s| (s.enqueued, s.request, s.bytes));
        Run {
            samples: self.samples,
            drops: self.drops,
            requests: self.requests,
            max_queue_depth: self.max_queue_depth,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        Config {
            aggregation_deadline: 1_000_000,
            ntb_max_bytes: 10_000,
            ntb_max_datagrams: 10,
            service_bytes_per_sec: NS_PER_SEC,
            request_overhead: 0,
            max_inflight_requests: 1,
            queue_capacity: 10,
            flows: Vec::new(),
        }
    }

    #[test]
    fn fixture_one_packet_flushes_at_deadline() {
        let mut cfg = base();
        cfg.flows = vec![Flow::single(Class::Audio, 100, 0)];
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        assert_eq!(
            run.samples,
            vec![Sample {
                class: Class::Audio,
                bytes: 100,
                request: 0,
                enqueued: 0,
                sealed: 1_000_000,
                submitted: 1_000_000,
                completed: 1_000_100,
            }]
        );
        assert_eq!(
            run.requests,
            vec![Request {
                id: 0,
                bytes: 100,
                datagrams: 1,
                sealed: 1_000_000,
                submitted: 1_000_000,
                service_start: 1_000_000,
                completed: 1_000_100,
            }]
        );
        assert!(run.drops.is_empty());
    }

    #[test]
    fn fixture_aggregate_fills_before_deadline_and_cancels_timer() {
        let mut cfg = base();
        cfg.ntb_max_bytes = 200;
        cfg.flows = vec![Flow::single(Class::Audio, 100, 0), Flow::single(Class::Audio, 100, 10)];
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        assert_eq!(
            run.samples,
            vec![
                Sample {
                    class: Class::Audio,
                    bytes: 100,
                    request: 0,
                    enqueued: 0,
                    sealed: 10,
                    submitted: 10,
                    completed: 210,
                },
                Sample {
                    class: Class::Audio,
                    bytes: 100,
                    request: 0,
                    enqueued: 10,
                    sealed: 10,
                    submitted: 10,
                    completed: 210,
                },
            ]
        );
        // The 1 ms timer still fires but must be a no-op: one request only.
        assert_eq!(run.requests.len(), 1);
        assert_eq!(run.requests[0].bytes, 200);
        assert_eq!(run.requests[0].datagrams, 2);
    }

    #[test]
    fn fixture_queue_overflow_is_counted_per_class() {
        let mut cfg = base();
        cfg.aggregation_deadline = 1_000_000_000;
        cfg.ntb_max_bytes = 1000;
        cfg.ntb_max_datagrams = 1;
        cfg.max_inflight_requests = 1;
        cfg.queue_capacity = 1;
        cfg.flows = vec![
            Flow::single(Class::Audio, 100, 0),
            Flow::single(Class::Audio, 100, 1),
            Flow::single(Class::Audio, 100, 2),
            Flow::single(Class::Audio, 100, 3),
        ];
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        assert_eq!(run.samples.len(), 2);
        assert_eq!(run.samples[0].enqueued, 0);
        assert_eq!(run.samples[0].completed, 100);
        assert_eq!(run.samples[1].enqueued, 1);
        assert_eq!(run.samples[1].submitted, 100);
        assert_eq!(run.samples[1].completed, 200);
        assert_eq!(
            run.drops,
            vec![
                Drop {
                    class: Class::Audio,
                    at: 2,
                    bytes: 100,
                    reason: DropReason::QueueFull
                },
                Drop {
                    class: Class::Audio,
                    at: 3,
                    bytes: 100,
                    reason: DropReason::QueueFull
                },
            ]
        );
    }

    #[test]
    fn fixture_competing_classes_share_one_fifo_and_one_request_pool() {
        let mut cfg = base();
        cfg.ntb_max_bytes = 1000;
        cfg.service_bytes_per_sec = 1_000_000; // 1 us per byte
        cfg.max_inflight_requests = 1;
        cfg.flows = vec![
            Flow::single(Class::Video, 1000, 0),
            Flow::single(Class::Audio, 400, 1_000_000),
            Flow::single(Class::Control, 300, 2_000_000),
        ];
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        assert_eq!(run.samples.len(), 3);
        // Video fills the NTB immediately and owns the single request slot
        // for 1 ms.
        assert_eq!(
            (run.samples[0].class, run.samples[0].submitted, run.samples[0].completed),
            (Class::Video, 0, 1_000_000)
        );
        // Audio waits for the video request; control arrives at the 1 ms
        // deadline and joins the same NTB before the timer flushes it.
        assert_eq!(
            (run.samples[1].class, run.samples[1].enqueued, run.samples[1].submitted),
            (Class::Audio, 1_000_000, 2_000_000)
        );
        assert_eq!(
            (run.samples[2].class, run.samples[2].enqueued, run.samples[2].submitted),
            (Class::Control, 2_000_000, 2_000_000)
        );
        assert_eq!(run.samples[1].completed, 2_700_000);
        assert_eq!(run.samples[2].completed, 2_700_000);
    }

    #[test]
    fn fixture_oversize_datagram_is_dropped_not_looped() {
        let mut cfg = base();
        cfg.ntb_max_bytes = 100;
        cfg.flows = vec![Flow::single(Class::Video, 101, 0), Flow::single(Class::Audio, 100, 1)];
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        assert_eq!(run.samples.len(), 1);
        assert_eq!(run.samples[0].class, Class::Audio);
        assert_eq!(
            run.drops,
            vec![Drop {
                class: Class::Video,
                at: 0,
                bytes: 101,
                reason: DropReason::Oversize
            }]
        );
    }

    #[test]
    fn percentile_totals_are_per_datagram_never_stage_sums() {
        // Two datagrams whose stage delays are swapped: the end-to-end p99 is
        // 1000 ns, while adding the stage p99s would claim 2000 ns.
        let samples = vec![
            Sample {
                class: Class::Audio,
                bytes: 1,
                request: 0,
                enqueued: 0,
                sealed: 0,
                submitted: 0,
                completed: 1000,
            },
            Sample {
                class: Class::Audio,
                bytes: 1,
                request: 1,
                enqueued: 0,
                sealed: 0,
                submitted: 1000,
                completed: 1000,
            },
        ];
        let metrics = class_metrics(Class::Audio, &samples, &[]);
        let s0_s1 = metrics.s0_s1.unwrap();
        let s1_s2 = metrics.s1_s2.unwrap();
        let s0_s2 = metrics.s0_s2.unwrap();
        assert_eq!((s0_s1.p99, s1_s2.p99, s0_s2.p99), (1000, 1000, 1000));
        assert_ne!(s0_s2.p99, s0_s1.p99 + s1_s2.p99);
    }

    #[test]
    fn nearest_rank_percentiles_are_exact() {
        let d = distribution(vec![5, 1, 4, 2, 3]);
        assert_eq!((d.samples, d.p50, d.p95, d.p99, d.max), (5, 3, 5, 5, 5));
        let d = distribution(vec![10, 20]);
        assert_eq!((d.p50, d.p95, d.p99), (10, 20, 20));
    }

    #[test]
    fn equal_timestamp_order_is_arrival_then_timer_then_completion() {
        // One datagram arrives exactly when its flush timer fires: arrival is
        // processed first, so it joins the NTB and is flushed by the timer.
        let mut cfg = base();
        cfg.aggregation_deadline = 10;
        cfg.flows = vec![Flow::single(Class::Audio, 100, 0), Flow::single(Class::Audio, 100, 10)];
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        assert_eq!(run.requests.len(), 1);
        assert_eq!(run.requests[0].datagrams, 2);
        assert_eq!(run.requests[0].sealed, 10);
    }
}
