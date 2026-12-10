use std::{
    num::NonZeroUsize,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use catplay_util::ModSeq;
use log::{debug, trace, warn};

use crate::audio::{RingBuffer, RingConsumer, RingProducer, RingStats, codec::AudioDecoder};
use crate::rtp::AsRtpPacket;

/// Time source for RX playback timing (start gate and decode timestamps).
pub(crate) trait PlaybackClock: Send + Sync {
    fn now(&self) -> Instant;
}

/// Production clock backed by the system monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SystemClock;

impl PlaybackClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Test clock that only moves when advanced. The base `Instant` is captured once.
#[cfg(test)]
pub(crate) struct VirtualClock {
    base: Instant,
    offset: std::sync::Mutex<Duration>,
}

#[cfg(test)]
impl VirtualClock {
    pub(crate) fn new() -> Self {
        Self {
            base: Instant::now(),
            offset: std::sync::Mutex::new(Duration::ZERO),
        }
    }

    pub(crate) fn advance(&self, by: Duration) {
        *self.offset.lock().unwrap() += by;
    }

    /// Elapsed virtual time since construction.
    pub(crate) fn elapsed(&self) -> Duration {
        *self.offset.lock().unwrap()
    }
}

#[cfg(test)]
impl PlaybackClock for VirtualClock {
    fn now(&self) -> Instant {
        self.base + *self.offset.lock().unwrap()
    }
}

fn audio_latency_diagnostics_enabled() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("CATPLAY_AUDIO_LATENCY_DIAGNOSTICS").as_deref() == Ok("1")
            || std::env::var("CATPLAY_AUDIO_LATENCY_TRACE").as_deref() == Ok("1")
    })
}

/// Cheap, allocation-free snapshot for audio latency diagnosis (default-off logging).
///
/// Not `PartialEq`/`Eq`: the embedded `RingStats` (from `catplay_ring`) implements
/// neither, and no consumer compares whole snapshots.
#[derive(Debug, Clone, Copy, Default)]
pub struct RtpPlayerStats {
    pub buffer_ms: u64,
    pub started: bool,
    pub first_decode_ms: Option<u64>,
    pub start_deadline_ms: Option<u64>,
    pub first_ring_write_ms: Option<u64>,
    pub decoded_packets: u64,
    pub decoded_samples_total: u64,
    pub gap_frames_total: u64,
    pub late_packets: u64,
    pub lost_packets: u64,
    pub decode_errors: u64,
    pub overflow_events: u64,
    pub ring: Option<RingStats>,
}

/// Consumes RTP packets, performs de-jitter and codec decode, and manages producer side of audio ring buffer.
pub struct RtpPlayer<T: AudioDecoder> {
    ring: RingProducer<T::Sample>,
    decoder: T,
    clock: Arc<dyn PlaybackClock>,

    frame_size_in_samples: NonZeroUsize,
    last_decoded_ts: Option<ModSeq<u32>>,
    last_decoded_seq: Option<ModSeq<u16>>,
    lost_counter: u64,

    buffer_ms: Duration,
    _play: Option<Instant>,
    start: Option<Instant>,
    created_at: Instant,
    diag: bool,
    first_decode_at: Option<Instant>,
    first_ring_write_at: Option<Instant>,
    decoded_packets: u64,
    decoded_samples_total: u64,
    gap_frames_total: u64,
    late_packets: u64,
    decode_errors: u64,
    overflow_events: u64,

    is_legacy_buffering_stream: bool,
}

impl<T: AudioDecoder> RtpPlayer<T> {
    pub fn new(
        decoder: T,
        sample_rate: NonZeroUsize,
        frame_size_in_samples: NonZeroUsize,
        latency_ms: Duration,
        _start: Instant,
    ) -> (Self, RingConsumer<T::Sample>) {
        Self::new_with_clock(decoder, sample_rate, frame_size_in_samples, latency_ms, Arc::new(SystemClock))
    }

    pub(crate) fn new_with_clock(
        decoder: T,
        _sample_rate: NonZeroUsize,
        frame_size_in_samples: NonZeroUsize,
        latency_ms: Duration,
        clock: Arc<dyn PlaybackClock>,
    ) -> (Self, RingConsumer<T::Sample>) {
        let output_type = decoder.output_type(); // PCM i16 with a customized sample_rate

        // Apple was originally using latency_ms * 20 which is too aggressive and wastes as much as 4MB of ram
        // let ring_size_ms = latency_ms * 20;
        let ring_size_ms = latency_ms + Duration::from_millis(1000);

        let ring_size = output_type.ms_to_samples(ring_size_ms) as usize * frame_size_in_samples.get();
        let ring = RingBuffer::spsc(ring_size);
        let created_at = clock.now();

        let me = Self {
            ring: ring.0,
            decoder,
            clock,
            frame_size_in_samples,
            last_decoded_ts: None,
            last_decoded_seq: None,
            lost_counter: 0,
            buffer_ms: latency_ms,
            _play: None,
            start: None,
            created_at,
            diag: audio_latency_diagnostics_enabled(),
            first_decode_at: None,
            first_ring_write_at: None,
            decoded_packets: 0,
            decoded_samples_total: 0,
            gap_frames_total: 0,
            late_packets: 0,
            decode_errors: 0,
            overflow_events: 0,
            is_legacy_buffering_stream: true, // TODO
        };

        // me.write_latency_frames();
        (me, ring.1)
    }

    fn _write_latency_frames(&mut self) {
        let latency_samples = self.decoder.output_type().ms_to_samples(self.buffer_ms) * self.frame_size_in_samples.get() as u32;
        self.ring.write_default(latency_samples as _);
        self._play.replace(self.clock.now());
    }

    pub fn start_deadline(&self) -> Option<Instant> {
        self.start.map(|start| start + self.buffer_ms)
    }

    pub fn total_written(&mut self) -> usize {
        self.ring.stat().written
    }

    pub fn stats(&mut self) -> RtpPlayerStats {
        let ring = self.ring.stat();
        let ms = |i: Instant| i.saturating_duration_since(self.created_at).as_millis() as u64;
        RtpPlayerStats {
            buffer_ms: self.buffer_ms.as_millis() as u64,
            started: self.start.is_some(),
            first_decode_ms: self.first_decode_at.map(ms),
            start_deadline_ms: self.start_deadline().map(ms),
            first_ring_write_ms: self.first_ring_write_at.map(ms),
            decoded_packets: self.decoded_packets,
            decoded_samples_total: self.decoded_samples_total,
            gap_frames_total: self.gap_frames_total,
            late_packets: self.late_packets,
            lost_packets: self.lost_counter,
            decode_errors: self.decode_errors,
            overflow_events: self.overflow_events,
            ring: Some(ring),
        }
    }

    // pub fn feedback(&mut self) -> (usize, Instant) {
    //     let consumed = self.ring.total_consumed(); // TODO: is this supposed to be in samples or frames?
    //     let now = Instant::now();
    //     (consumed, now)
    // }

    pub fn push(&mut self, packet: &dyn AsRtpPacket) {
        let (header, _payload) = packet.split();
        let ts = ModSeq(header.timestamp);

        if let Some(expected) = self.last_decoded_ts {
            let delta = ts.distance(expected);
            trace!("Received packet with delta {delta} / ts {ts}");
        } else {
            trace!("Received first packet / ts {ts}");
        }

        self.push_decode(packet);
    }

    fn push_decode(&mut self, packet: &dyn AsRtpPacket) {
        let decode_start = self.clock.now(); // assumed to be a timestamp where packet was received

        let ts = ModSeq(packet.header().timestamp);
        let seq = ModSeq(packet.header().sequence_number);

        let frame_size_in_samples = self.frame_size_in_samples;
        // For supports_high_accuracy_timestamps expect ts to start with zero, for legacy streams expect random value...
        if self.last_decoded_ts.is_none() {
            trace!("Initializing RTP timestamp base at {ts}");
            self.last_decoded_ts = Some(ts);
            self.last_decoded_seq = Some(seq);
        }

        let Some(last_decoded_ts) = self.last_decoded_ts else {
            return;
        };

        let ts_delta = ts.distance(last_decoded_ts);

        if ts < last_decoded_ts {
            // This is informative for modern streams (supports_high_accuracy_timestamps) but super spammy for legacy streams
            // where iOS spams us with retransmissions constantly as a redundancy
            self.late_packets = self.late_packets.saturating_add(1);
            if self.is_legacy_buffering_stream {
                debug!("Ignored late packet: {ts} vs {last_decoded_ts}");
            } else {
                warn!("Ignored late packet: {ts} vs {last_decoded_ts}");
            }
            return;
        }

        {
            // When packet was chosen to be decoded, and there is a gap in the timeline
            // we need to write a silence frame, repeated by the size of the gap.
            if ts_delta > 0 {
                debug!("Before decoding, fill gap of {ts_delta}");
                self.gap_frames_total = self.gap_frames_total.saturating_add(ts_delta as u64);
                self.write_silence_gap(ts_delta as _);
            } else {
                trace!("No gap fill required");
            }

            // At this point we don't know if packet decode will be successful
            // - if it is, it will set last_decoded_ts to be equal to `ts` + amount of decoded frames
            // Otherwise, if decode fails, we consider the gap to be properly accounted for until `ts`
            // - which represents ts of first frame in the packet; we don't precisely know how many frames
            // it holds without a successful decode
            trace!("Jump -> {last_decoded_ts} -> {ts} at delta {ts_delta}");

            if let Some(last_decoded_seq) = self.last_decoded_seq {
                let seq_delta = seq.distance(last_decoded_seq);
                if seq_delta > 1 {
                    let lost = seq_delta - 1;
                    self.lost_counter += lost as u64;
                    warn!("Lost {lost} packets lost_counter={}!", self.lost_counter);
                }
            }

            self.last_decoded_ts.replace(ts);
            self.last_decoded_seq.replace(seq);
        }

        let decoded = self
            .decoder
            .decode(packet.payload(), self.ring.writable_slice());

        match decoded {
            Err(err) => {
                self.decode_errors = self.decode_errors.saturating_add(1);
                warn!("Ignoring packet ts={ts}, failed decode: {err}");
            }
            Ok((decoded_samples, consumed)) => {
                if decoded_samples == 0 {
                    debug!("??? Received decoded_samples = 0 at ts={ts}, can't adjust timeline");
                    return;
                }

                if consumed != packet.payload().len() {
                    debug!(
                        "??? Expected full data consumption by decoder at ts={ts}, got {consumed}/{}",
                        packet.payload().len()
                    );
                    return;
                }

                let decoded_frames = decoded_samples / frame_size_in_samples;
                if decoded_samples % frame_size_in_samples != 0 {
                    debug!(
                        "??? Received decoded_samples % frame_size_in_samples != 0 at ts={ts}: {decoded_samples} % {frame_size_in_samples} != 0",
                    );
                }

                self.ring.write_commit(decoded_samples);
                if self.first_ring_write_at.is_none() {
                    self.first_ring_write_at = Some(decode_start);
                }
                if self.start.is_none() {
                    self.start.replace(decode_start);
                    if self.first_decode_at.is_none() {
                        self.first_decode_at = Some(decode_start);
                    }
                    if self.diag {
                        if let Some(deadline) = self.start_deadline() {
                            debug!(
                                "RTP audio latency: first_decode_ms={} start_deadline_ms={} buffer_ms={}",
                                decode_start.saturating_duration_since(self.created_at).as_millis(),
                                deadline.saturating_duration_since(self.created_at).as_millis(),
                                self.buffer_ms.as_millis()
                            );
                        }
                    }
                }
                self.decoded_packets = self.decoded_packets.saturating_add(1);
                self.decoded_samples_total = self.decoded_samples_total.saturating_add(decoded_samples as u64);

                let stat = self.ring.stat().as_audio_stats(
                    self.decoder.output_type().sample_rate as _,
                    self.frame_size_in_samples.get() as _,
                    self.start.unwrap(),
                );

                debug!(
                    "Decoded {decoded_samples} samples / frame_size_in_samples {frame_size_in_samples} at ts={ts}; buffer={:?}/{:?}",
                    stat.readable, stat.capacity
                );

                if !stat.overflow.is_zero() {
                    self.overflow_events = self.overflow_events.saturating_add(1);
                    warn!("RTP player queue overflown after decode, is remote flooding us? Is audio player keeping up? {stat:?}");
                }

                self.last_decoded_ts
                    .replace(ts + ModSeq(decoded_frames as u32));
            }
        }
    }

    fn write_silence_gap(&mut self, mut gap_frames: usize) {
        trace!("Filling gap of {gap_frames}");
        let frame_size_in_samples = self.frame_size_in_samples;

        while gap_frames > 0 {
            // Try concealment (optional)
            match self.decoder.conceal_lost_packet(self.ring.writable_slice()) {
                Err(err) => {
                    debug!("Conceal returned error: {err:?}");
                }
                Ok(decoded_samples) if decoded_samples > 0 => {
                    debug!(
                        "Concealed {decoded_samples} samples x frame_size_in_samples {}",
                        frame_size_in_samples
                    );
                    self.ring.write_commit(decoded_samples);

                    let decoded_frames = decoded_samples / frame_size_in_samples;
                    let used = decoded_frames.min(gap_frames);
                    gap_frames -= used;
                    continue;
                }
                _ => {}
            }

            // Fallback to silence
            let gap_samples = gap_frames * frame_size_in_samples.get();
            debug!("Writing silence {gap_frames} x {frame_size_in_samples} = {gap_samples}");
            // self.ring.write_default(gap_samples);
            self.ring.advance_timeline(gap_samples);
            break;
        }
    }
}
