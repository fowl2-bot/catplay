//! Synthetic, offline RX playback baseline (issue #782).
//!
//! Each scenario drives `RtpPlayer`, `RtpSession` or `RtpTxPacer` with a
//! `VirtualClock` and in-memory packets. No device, socket, radio, USB,
//! firmware or live stream is involved. The numbers are arithmetic results of
//! the fixed traces in this file. They are not measurements of real hardware
//! and say nothing about how any head unit behaves.
//!
//! Set `CATPLAY_SYNTHETIC_BASELINE_REPORT=1` to print one line per scenario to
//! stderr (`cargo test ... -- --nocapture`).

use std::{
    convert::Infallible,
    num::{NonZeroU32, NonZeroUsize},
    sync::{Arc, Mutex},
    time::Duration,
};

use catplay_tokio::UdpSession;

use super::{
    RtpPlayer, RtpSession,
    rtp_player::{PlaybackClock, VirtualClock},
};
use crate::{
    audio::{AudioPlayer, AudioPlayerEvent, AudioStreamBasicDescription, RingConsumer, XRunReport, codec::AudioDecoder},
    rtp::{RtpCipher, RtpHeader, RtpPacket, record::{RtpPacketMeta, RtpTxPacer}},
    rtsp_frame::RtspResult,
};

/// One packet of 480 samples at 48 kHz mono is 10 ms of audio.
const FRAME: usize = 480;

struct Decoder;

impl AudioDecoder for Decoder {
    type Error = Infallible;
    type Sample = i16;

    fn output_type(&self) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(48_000, 16, 16, 1, false)
    }

    fn decode(&mut self, data: &[u8], output: &mut [i16]) -> Result<(usize, usize), Infallible> {
        for (dst, src) in output.iter_mut().zip(data) {
            *dst = *src as i16;
        }
        Ok((data.len(), data.len()))
    }
}

#[derive(Default)]
struct Playback {
    ring: Option<RingConsumer<i16>>,
    events: Vec<AudioPlayerEvent>,
}

struct Player(Arc<Mutex<Playback>>);

impl AudioPlayer for Player {
    type Sample = i16;

    fn init(&mut self, ring: RingConsumer<i16>, _format: AudioStreamBasicDescription) -> RtspResult<()> {
        self.0.lock().unwrap().ring = Some(ring);
        Ok(())
    }

    fn on_event(&mut self, event: AudioPlayerEvent) {
        self.0.lock().unwrap().events.push(event);
    }
}

fn report(scenario: &str, fields: &str) {
    if std::env::var("CATPLAY_SYNTHETIC_BASELINE_REPORT").as_deref() == Ok("1") {
        eprintln!("synthetic_baseline scenario={scenario} {fields}");
    }
}

fn clock_at(clock: &VirtualClock, target: Duration) {
    clock.advance(target - clock.elapsed());
}

fn rtp_header(seq: u16, ts: u32) -> RtpHeader {
    let mut buf: [u8; 12] = [0x80, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    buf[2..4].copy_from_slice(&seq.to_be_bytes());
    buf[4..8].copy_from_slice(&ts.to_be_bytes());
    RtpHeader::from_buf(&buf).unwrap()
}

fn packet(seq: u16, ts: u32, payload: &[u8]) -> RtpPacket {
    RtpPacket::new(rtp_header(seq, ts), payload.to_vec())
}

fn datagram(seq: u16, ts: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = rtp_header(seq, ts).to_buf().to_vec();
    out.extend_from_slice(payload);
    out
}

fn new_player(latency_ms: u64, clock: Arc<dyn PlaybackClock>) -> (RtpPlayer<Decoder>, RingConsumer<i16>) {
    RtpPlayer::new_with_clock(
        Decoder,
        NonZeroUsize::new(48_000).unwrap(),
        NonZeroUsize::new(1).unwrap(),
        Duration::from_millis(latency_ms),
        clock,
    )
}

fn new_session(latency_ms: u64, clock: Arc<dyn PlaybackClock>, playback: Arc<Mutex<Playback>>) -> RtpSession<Decoder> {
    RtpSession::new_with_clock(
        RtpCipher::None,
        Duration::from_millis(latency_ms),
        Decoder,
        Box::new(Player(playback)),
        clock,
    )
    .unwrap()
}

fn events(playback: &Arc<Mutex<Playback>>) -> Vec<AudioPlayerEvent> {
    playback.lock().unwrap().events.clone()
}

/// Reads `samples` from the ring and returns the XRun report (zeroed when clean).
fn read_report(ring: &mut RingConsumer<i16>, samples: usize) -> XRunReport {
    let mut out = vec![0i16; samples];
    ring.read(&mut out).err().unwrap_or(XRunReport {
        overflow: 0,
        copied: samples,
        gaps: 0,
        underflow: 0,
    })
}

#[test]
fn start_gate_opens_once_at_first_decode_plus_latency() {
    for latency_ms in [250u64, 32] {
        let vc = Arc::new(VirtualClock::new());
        let playback = Arc::new(Mutex::new(Playback::default()));
        let mut session = new_session(latency_ms, vc.clone(), playback.clone());

        session.on_recv(&mut datagram(0, 0, &[1, 2, 3, 4])).unwrap();
        let stats = session.player_stats().unwrap();
        assert!(stats.started);
        assert_eq!(stats.first_decode_ms, Some(0));
        assert_eq!(stats.start_deadline_ms, Some(latency_ms));
        assert_eq!(events(&playback), [AudioPlayerEvent::Anchor, AudioPlayerEvent::AddedDataToRing]);

        // A later decode does not move the gate, which stays anchored to the first decode.
        clock_at(&vc, Duration::from_millis(10));
        session.on_recv(&mut datagram(1, 4, &[5, 6, 7, 8])).unwrap();
        assert_eq!(session.player_stats().unwrap().start_deadline_ms, Some(latency_ms));

        clock_at(&vc, Duration::from_millis(latency_ms - 1));
        session.reconcile(None).unwrap();
        assert_eq!(
            events(&playback),
            [AudioPlayerEvent::Anchor, AudioPlayerEvent::AddedDataToRing, AudioPlayerEvent::AddedDataToRing]
        );

        clock_at(&vc, Duration::from_millis(latency_ms));
        session.reconcile(None).unwrap();
        session.reconcile(None).unwrap();
        assert_eq!(
            events(&playback),
            [
                AudioPlayerEvent::Anchor,
                AudioPlayerEvent::AddedDataToRing,
                AudioPlayerEvent::AddedDataToRing,
                AudioPlayerEvent::Start
            ]
        );
        report("start_gate", &format!("latency_ms={latency_ms} first_decode_ms=0 start_deadline_ms={latency_ms}"));
    }
}

#[test]
fn occupancy_tracks_queued_audio_below_capacity_without_consumption() {
    let vc = Arc::new(VirtualClock::new());
    let (mut player, _consumer) = new_player(250, vc.clone());
    let payload = vec![0u8; FRAME];

    // 20 packets of 10 ms each, one every 10 ms, nothing read.
    for seq in 0..20u64 {
        clock_at(&vc, Duration::from_millis(10 * seq));
        player.push(&packet(seq as u16, (FRAME as u64 * seq) as u32, &payload));
    }

    let stats = player.stats();
    let ring = stats.ring.unwrap();
    // Capacity is latency + 1000 ms at 48 kHz, rounded up to a power of two (60000 -> 65536).
    let expected_capacity = (48_000usize * (250 + 1000) / 1000).next_power_of_two();
    assert_eq!(stats.decoded_packets, 20);
    assert_eq!(stats.start_deadline_ms, Some(250));
    assert_eq!(stats.first_decode_ms, Some(0));
    assert_eq!(ring.capacity, expected_capacity);
    assert_eq!(ring.written, 20 * FRAME);
    assert_eq!(ring.readable, 20 * FRAME);
    assert_eq!(ring.consumed, 0);
    assert!(ring.readable < ring.capacity);
    assert_eq!((ring.overflow, ring.underflow), (0, 0));
    report("occupancy", &format!("capacity={} written={} readable={}", ring.capacity, ring.written, ring.readable));
}

#[test]
fn clock_drift_plus_minus_100_ppm_over_60_seconds() {
    // (sender interval ns, packets sent in 60 s, samples left readable at the end)
    for (interval_ns, expected_packets, expected_readable) in [(10_001_000u64, 6_000u64, 0usize), (9_999_000u64, 6_001u64, FRAME)] {
        let vc = Arc::new(VirtualClock::new());
        let (mut player, mut ring) = new_player(250, vc.clone());
        let payload = vec![0u8; FRAME];

        // The consumer reads one frame per nominal 10 ms tick, after the packets due at that tick.
        let mut next = 0u64;
        let mut underflow = 0usize;
        for tick in 1..=6_000u64 {
            let tick_at = Duration::from_millis(10 * tick);
            while Duration::from_nanos(next * interval_ns) <= tick_at {
                clock_at(&vc, Duration::from_nanos(next * interval_ns));
                player.push(&packet(next as u16, (FRAME as u64 * next) as u32, &payload));
                next += 1;
            }
            clock_at(&vc, tick_at);
            underflow += read_report(&mut ring, FRAME).underflow;
        }

        let stats = player.stats();
        let consumer = ring.stat();
        assert_eq!(next, expected_packets);
        assert_eq!(stats.decoded_packets, expected_packets);
        assert_eq!(consumer.written, expected_packets as usize * FRAME);
        assert_eq!(consumer.consumed, 6_000 * FRAME);
        assert_eq!(consumer.readable, expected_readable);
        assert_eq!(consumer.written - consumer.consumed, consumer.readable);
        assert_eq!(underflow, 0);
        assert_eq!((stats.lost_packets, stats.late_packets), (0, 0));
        report(
            "drift",
            &format!("interval_ns={interval_ns} packets={next} written={} consumed={} readable={}", consumer.written, consumer.consumed, consumer.readable),
        );
    }
}

#[test]
fn burst_loss_late_and_duplicate_packets_advance_timeline_by_gaps() {
    let vc = Arc::new(VirtualClock::new());
    let playback = Arc::new(Mutex::new(Playback::default()));
    let mut session = new_session(32, vc, playback.clone());

    // Arrival order. seq 2 is lost, seq 4-6 are lost, seq 5 arrives late, seq 7 is duplicated.
    let arrivals: [(u16, u32, [u8; 4]); 7] = [
        (0, 0, [1, 2, 3, 4]),
        (1, 4, [5, 6, 7, 8]),
        (3, 12, [9, 10, 11, 12]),
        (7, 28, [13, 14, 15, 16]),
        (5, 20, [90, 91, 92, 93]),
        (7, 28, [13, 14, 15, 16]),
        (8, 32, [17, 18, 19, 20]),
    ];
    for (seq, ts, payload) in arrivals {
        session.on_recv(&mut datagram(seq, ts, &payload)).unwrap();
    }

    assert_eq!(
        events(&playback),
        [
            AudioPlayerEvent::Anchor,
            AudioPlayerEvent::AddedDataToRing,
            AudioPlayerEvent::AddedDataToRing,
            AudioPlayerEvent::AddedDataToRing,
            AudioPlayerEvent::AddedDataToRing,
            AudioPlayerEvent::AddedDataToRing,
        ]
    );
    let stats = session.player_stats().unwrap();
    assert_eq!(stats.decoded_packets, 5);
    assert_eq!(stats.decoded_samples_total, 20);
    assert_eq!(stats.lost_packets, 4);
    assert_eq!(stats.late_packets, 2);
    assert_eq!(stats.gap_frames_total, 16);
    assert_eq!(stats.decode_errors, 0);

    let mut pb = playback.lock().unwrap();
    let ring = pb.ring.as_mut().unwrap();
    assert_eq!(ring.stat().written, 36);
    assert_eq!(ring.stat().readable, 36);

    let mut expected: Vec<i16> = (1..=8).collect();
    expected.extend([0i16; 4]);
    expected.extend(9..=12);
    expected.extend([0i16; 12]);
    expected.extend(13..=16);
    expected.extend(17..=20);
    let mut out = vec![0i16; 36];
    let report_result = ring.read(&mut out);
    assert_eq!(
        report_result,
        Err(XRunReport {
            overflow: 0,
            copied: 20,
            gaps: 16,
            underflow: 0,
        })
    );
    assert_eq!(out, expected);
    report("burst_loss", "lost=4 late=2 gap_frames=16 decoded_samples=20 written=36");
}

#[test]
fn producer_stall_underflows_only_beyond_prefill_and_recovers_after_burst() {
    // (producer stall ms, expected underflow samples). The read is 30 ms behind the first decode.
    // Packets due during the stall are delivered together when it ends.
    for (stall_ms, expected_underflow) in [(1u64, 0usize), (5, 0), (20, 0), (50, 960)] {
        let stall_start = 50u64;
        let stall_end = stall_start + stall_ms;
        let vc = Arc::new(VirtualClock::new());
        let (mut player, mut ring) = new_player(30, vc.clone());
        let payload = vec![0u8; FRAME];

        let mut next = 0u64;
        let mut underflow = 0usize;
        let mut last_underflow_ms = None;
        for ms in 0..=300u64 {
            clock_at(&vc, Duration::from_millis(ms));
            let stalled = (stall_start..stall_end).contains(&ms);
            while !stalled && next * 10 <= ms {
                player.push(&packet(next as u16, (FRAME as u64 * next) as u32, &payload));
                next += 1;
            }
            if ms >= 30 && ms % 10 == 0 {
                let report_result = read_report(&mut ring, FRAME);
                if report_result.underflow > 0 {
                    underflow += report_result.underflow;
                    last_underflow_ms = Some(ms);
                }
            }
        }

        let stats = player.stats();
        let consumer = ring.stat();
        assert_eq!(underflow, expected_underflow, "stall_ms={stall_ms}");
        assert!(last_underflow_ms.is_none_or(|ms| ms < stall_end), "stall_ms={stall_ms}");
        assert_eq!(stats.lost_packets, 0);
        assert_eq!(stats.late_packets, 0);
        // The lead returns to the no-stall level once the burst has arrived.
        assert_eq!(consumer.readable, 1440, "stall_ms={stall_ms}");
        assert_eq!(consumer.written - consumer.consumed, consumer.readable);
        report(
            "producer_stall",
            &format!("stall_ms={stall_ms} underflow_samples={underflow} readable_end={}", consumer.readable),
        );
    }
}

#[test]
fn stop_is_emitted_once_and_later_datagrams_are_ignored() {
    let vc = Arc::new(VirtualClock::new());
    let playback = Arc::new(Mutex::new(Playback::default()));
    let mut session = new_session(32, vc.clone(), playback.clone());

    session.on_recv(&mut datagram(0, 0, &[1, 2, 3, 4])).unwrap();
    clock_at(&vc, Duration::from_millis(32));
    session.reconcile(None).unwrap();
    session.on_eof(None);
    session.on_eof(None);
    let decoded_before = session.player_stats().unwrap().decoded_packets;
    session.on_recv(&mut datagram(1, 4, &[5, 6, 7, 8])).unwrap();

    assert_eq!(
        events(&playback),
        [
            AudioPlayerEvent::Anchor,
            AudioPlayerEvent::AddedDataToRing,
            AudioPlayerEvent::Start,
            AudioPlayerEvent::Stop
        ]
    );
    assert_eq!(session.player_stats().unwrap().decoded_packets, decoded_before);
    assert_eq!(playback.lock().unwrap().ring.as_mut().unwrap().stat().written, 4);

    drop(session);
    assert_eq!(events(&playback).len(), 4);
}

#[test]
fn tx_pacer_wakeups_follow_media_and_udp_limits() {
    let vc = VirtualClock::new();
    let p0 = RtpPacketMeta { first_ts: 0, end_ts: 480 };
    let p1 = RtpPacketMeta { first_ts: 480, end_ts: 960 };

    // Media limit: with no write-ahead, p1 is due 10 ms after the anchor.
    let mut pacer = RtpTxPacer::new(
        NonZeroU32::new(48_000).unwrap(),
        Duration::ZERO,
        Duration::from_millis(1),
        NonZeroU32::new(1).unwrap(),
    );
    let anchor = vc.now();
    pacer.commit(anchor, [p0]);
    let blocked = pacer.inspect(anchor, [p1], 16);
    assert_eq!(blocked.permits, 0);
    assert_eq!(blocked.wake_at, Some(anchor + Duration::from_millis(10)));
    clock_at(&vc, Duration::from_millis(10));
    let ready = pacer.inspect(vc.now(), [p1], 16);
    assert_eq!((ready.permits, ready.wake_at), (1, None));

    // UDP limit: with 150 ms write-ahead, media is never the constraint. The 1 ms GCRA interval is.
    let mut pacer = RtpTxPacer::new(
        NonZeroU32::new(48_000).unwrap(),
        Duration::from_millis(150),
        Duration::from_millis(1),
        NonZeroU32::new(1).unwrap(),
    );
    let anchor = vc.now();
    pacer.commit(anchor, [p0]);
    let udp_blocked = pacer.inspect(anchor, [p1], 16);
    assert_eq!(udp_blocked.permits, 0);
    assert_eq!(udp_blocked.wake_at, Some(anchor + Duration::from_millis(1)));
    assert_eq!(pacer.inspect(anchor + Duration::from_millis(1), [p1], 16).permits, 1);
}
