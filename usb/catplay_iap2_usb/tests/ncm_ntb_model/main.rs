//! Offline, deterministic NCM/NTB latency and throughput model for the
//! car-facing USB link (Orch #780).
//!
//! This is a host-only analytical model. It does not touch USB, a device, a
//! firmware image or the network, and its outputs are not V851SE/AX1800
//! measurements. A modelled request completion is the USB request boundary
//! (S2), not head-unit or application receipt (H0).
//!
//! Run with: `cargo test -p catplay_iap2_usb --test ncm_ntb_model -- --nocapture`

mod model;
mod traces;

use model::{Class, Config, Engine, Flow, NS_PER_SEC, Run};
use traces::MS;

fn audio_metrics(run: &Run) -> model::ClassMetrics {
    run.class_metrics(Class::Audio)
}

fn assert_metrics_accounting(metrics: &model::ClassMetrics) {
    assert_eq!(
        metrics.offered,
        metrics.delivered + metrics.dropped_queue_full + metrics.dropped_oversize
    );
    if metrics.delivered > 0 {
        assert_eq!(metrics.s0_s2.as_ref().unwrap().samples as u64, metrics.delivered);
    }
}

#[test]
fn matched_load_matrix_accounts_for_every_datagram() {
    let cases = [
        ("L0 idle/control", traces::control_only(10)),
        ("L1 audio", traces::audio_only(10)),
        ("L2 video", traces::video_only(10)),
        ("L3 audio+video", traces::audio_video(10)),
        ("L4 audio+video+control", traces::audio_video_control(10)),
    ];
    println!("matched-load matrix (model outputs; not target measurements)");
    println!(
        "{:<24} {:<8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>8}",
        "case", "class", "offered", "delivered", "s0-s1 p50", "s0-s1 p99", "s0-s2 p99", "maxq"
    );
    for (name, cfg) in cases {
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        for class in Class::ALL {
            let m = run.class_metrics(class);
            assert_metrics_accounting(&m);
            let (p50, p99, e2e) = match (&m.s0_s1, &m.s0_s2) {
                (Some(a), Some(b)) => (a.p50, a.p99, b.p99),
                _ => (0, 0, 0),
            };
            println!(
                "{:<24} {:<8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>8}",
                name,
                class.label(),
                m.offered,
                m.delivered,
                p50,
                p99,
                e2e,
                run.max_queue_depth
            );
        }
    }

    let audio_only = Engine::new(traces::audio_only(10)).run();
    let video_only = Engine::new(traces::video_only(10)).run();
    assert_eq!(audio_only.class_metrics(Class::Video).offered, 0);
    assert_eq!(video_only.class_metrics(Class::Audio).offered, 0);
    assert!(audio_only.class_metrics(Class::Audio).delivered > 0);
    assert!(video_only.class_metrics(Class::Video).delivered > 0);
}

#[test]
fn identical_input_replays_identically() {
    let first = Engine::new(traces::audio_video_control(5)).run();
    let second = Engine::new(traces::audio_video_control(5)).run();
    assert_eq!(first, second);
}

#[test]
fn video_load_delays_audio_tail() {
    let alone = Engine::new(traces::constrained(traces::audio_only(10), 10_000_000)).run();
    let mixed = Engine::new(traces::constrained(traces::audio_video_control(10), 10_000_000)).run();
    alone.assert_invariants();
    mixed.assert_invariants();
    let alone_p99 = audio_metrics(&alone).s0_s2.unwrap().p99;
    let mixed_p99 = audio_metrics(&mixed).s0_s2.unwrap().p99;
    println!("audio s0-s2 p99: audio-only={alone_p99} ns, audio+video+control={mixed_p99} ns");
    assert!(mixed_p99 > alone_p99, "video head-of-line must delay the audio tail in this model");
}

#[test]
fn control_tail_worsens_under_video_load() {
    let alone = Engine::new(traces::constrained(traces::control_only(10), 10_000_000)).run();
    let mixed = Engine::new(traces::constrained(traces::audio_video_control(10), 10_000_000)).run();
    let alone_p99 = alone.class_metrics(Class::Control).s0_s2.unwrap().p99;
    let mixed_p99 = mixed.class_metrics(Class::Control).s0_s2.unwrap().p99;
    println!("control s0-s2 p99: control-only={alone_p99} ns, audio+video+control={mixed_p99} ns");
    assert!(mixed_p99 > alone_p99, "sparse control must wait behind bursty video in this model");
}

#[test]
fn sweep_aggregation_deadline_reports_one_variable_at_a_time() {
    println!("aggregation deadline sweep (10 s audio, all other parameters fixed)");
    println!("{:>10} {:>10} {:>14} {:>14}", "deadline_us", "requests", "s0-s1 p50", "s0-s1 p99");
    let mut rows = Vec::new();
    for deadline_us in [100u64, 300, 500, 1000, 2000, 5000, 10_000] {
        let cfg = Config {
            aggregation_deadline: deadline_us * 1_000,
            ..traces::audio_only(10)
        };
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        let m = audio_metrics(&run);
        let (p50, p99) = (m.s0_s1.as_ref().unwrap().p50, m.s0_s1.as_ref().unwrap().p99);
        println!("{:>10} {:>10} {:>14} {:>14}", deadline_us, run.requests.len(), p50, p99);
        rows.push((deadline_us, run.requests.len(), p50));
    }
    // A deadline shorter than the 7.33 ms audio period cannot aggregate two
    // datagrams; one longer than it must.
    assert!(rows.last().unwrap().1 < rows.first().unwrap().1);
    assert!(rows.last().unwrap().2 > rows.first().unwrap().2);
}

#[test]
fn sweep_ntb_byte_cap_reports_one_variable_at_a_time() {
    println!("NTB byte cap sweep (10 s video, all other parameters fixed)");
    println!("{:>10} {:>10}", "cap_bytes", "requests");
    let mut requests = Vec::new();
    for cap in [2048u64, 4096, 8192, 16_384, 32_768] {
        let cfg = Config {
            ntb_max_bytes: cap,
            ..traces::video_only(10)
        };
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        println!("{:>10} {:>10}", cap, run.requests.len());
        requests.push(run.requests.len());
    }
    assert!(
        requests.windows(2).all(|w| w[0] >= w[1]),
        "larger NTB caps cannot need more requests: {requests:?}"
    );
    assert!(requests[0] > *requests.last().unwrap());
}

#[test]
fn sweep_service_rate_reports_one_variable_at_a_time() {
    println!("service rate sweep (10 s audio, all other parameters fixed)");
    println!("{:>12} {:>14} {:>14}", "bytes/s", "s1-s2 p50", "expected");
    for rate in [5_000_000u64, 10_000_000, 20_000_000, 40_000_000] {
        let cfg = Config {
            service_bytes_per_sec: rate,
            ..traces::audio_only(10)
        };
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        let p50 = audio_metrics(&run).s1_s2.unwrap().p50;
        let expected =
            (traces::AUDIO_DATAGRAM_BYTES as u128 * NS_PER_SEC as u128).div_ceil(rate as u128) as u64 + Config::default().request_overhead;
        println!("{:>12} {:>14} {:>14}", rate, p50, expected);
        assert_eq!(p50, expected, "audio-only requests carry one datagram, so service is exact");
    }
}

#[test]
fn sweep_queue_capacity_trades_drops_without_changing_offered_load() {
    println!("queue capacity sweep (5 s audio+video+control, 8 MB/s modelled service)");
    println!("{:>10} {:>8} {:>10} {:>10}", "capacity", "drops", "maxq", "delivered");
    let mut drops = Vec::new();
    for capacity in [1u32, 4, 16, 64, 256, 1024] {
        let cfg = Config {
            queue_capacity: capacity,
            ..traces::constrained(traces::audio_video_control(5), 8_000_000)
        };
        let run = Engine::new(cfg).run();
        run.assert_invariants();
        assert!(run.max_queue_depth <= capacity);
        let total_drops = run.drops.len();
        println!(
            "{:>10} {:>8} {:>10} {:>10}",
            capacity,
            total_drops,
            run.max_queue_depth,
            run.samples.len()
        );
        drops.push(total_drops);
    }
    assert!(
        drops.windows(2).all(|w| w[0] >= w[1]),
        "a larger FIFO cannot increase drops: {drops:?}"
    );
}

#[test]
fn fixture_trace_matches_hand_calculated_aggregation() {
    // One 100-byte audio datagram every 1 ms for 1 s; 1000-byte NTB cap (ten
    // datagrams); 20 ms deadline, longer than the 9 ms a group needs to fill;
    // 1 MB/s modelled service with no overhead. Every group therefore seals
    // by capacity at 9 + 10k ms and occupies the bus for exactly 1 ms:
    // service_start = 9 + 10k ms, completed = 10 + 10k ms.
    let cfg = Config {
        aggregation_deadline: 20 * MS,
        ntb_max_bytes: 1000,
        ntb_max_datagrams: 100,
        service_bytes_per_sec: 1_000_000,
        request_overhead: 0,
        max_inflight_requests: 1,
        queue_capacity: 1000,
        flows: vec![Flow::periodic(Class::Audio, 100, MS, 1000)],
    };
    let run = Engine::new(cfg).run();
    run.assert_invariants();
    assert_eq!(run.samples.len(), 1000);
    assert_eq!(run.requests.len(), 100);
    assert!(
        run.requests
            .iter()
            .all(|r| r.bytes == 1000 && r.datagrams == 10)
    );
    for (i, request) in run.requests.iter().enumerate() {
        assert_eq!(request.sealed, 9 * MS + i as u64 * 10 * MS);
        assert_eq!(request.service_start, 9 * MS + i as u64 * 10 * MS);
        assert_eq!(request.completed, 10 * MS + i as u64 * 10 * MS);
    }
    // Within a group the first datagram waits the whole 9 ms and the tenth
    // waits none; with ten equal buckets the nearest-rank p99 is 9 ms, and the
    // end-to-end p99 adds the 1 ms service = 10 ms.
    let audio = audio_metrics(&run);
    assert_eq!(audio.s0_s1.unwrap().p99, 9 * MS);
    assert_eq!(audio.s0_s2.unwrap().p99, 10 * MS);
}
