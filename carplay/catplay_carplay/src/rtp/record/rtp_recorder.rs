use std::{
    any::Any,
    collections::VecDeque,
    error::Error,
    num::{NonZeroU32, NonZeroUsize},
    time::{Duration, Instant},
};

use super::{RtpPacketMeta, RtpTxPacer};
use catplay_ring::RingSegment;
use catplay_util::ModSeq;
use log::{trace, warn};

use crate::{
    audio::{AudioRecorderControl, BacklogTrim, RingBuffer, RingConsumer, RingProducer, codec::AudioEncoder},
    msg::StreamType,
    rtp::{RTP_HEADER_SIZE, RTP_PACKET_OVERHEAD_CHACHA, RtpChaChaBuffer, RtpCipher, RtpHeader},
    rtsp_frame::RtspError,
};

pub struct RtpRecorder<T: AudioEncoder> {
    ring: RingConsumer<T::Sample>,

    cipher: RtpCipher,

    stream_type: StreamType,
    /// Stream latency negotiated during `SETUP`, in milliseconds.
    latency_ms: u64,
    // Extended RTP timestamp; truncate only when writing the wire header.
    ts: u64,
    seq: ModSeq<u16>,
    encoder: T,
    // Preallocated reservation: never retain a borrowed ring slice across a
    // control transition or invoke an arbitrary codec under the control lock.
    pcm_scratch: Vec<T::Sample>,
    encoder_used: bool,
    needs_codec_reset: bool,

    samples_per_packet: NonZeroUsize,
    frame_size_in_samples: NonZeroUsize,
    pacer: RtpTxPacer,

    /// Empty UDP packet buffers; all buffers are initially added here, then moved to `pending_transmit` after encode
    /// and transmission returns them here after `sendmmsg`.
    ///
    /// The goal is to keep the latency-sensitive encode process going while the transmit task may wait for permits
    /// to avoid flooding remote's UDP receive buffer.
    empty_buffers: VecDeque<Box<RtpChaChaBuffer>>,
    pending_transmit: VecDeque<EncodedPacket>,
    pause_discard_up_to: Option<usize>,

    /// Interleaved samples per second, for backlog durations.
    samples_per_sec: u64,
    /// Encoded packets allowed ahead of the pacer. Bounded in low-latency
    /// mode so the backlog stays in the PCM ring, where it can be trimmed.
    max_pending: usize,
    backlog_trim: Option<BacklogTrim>,
    /// Start and minimum queued samples of the current observation window.
    trim_window: Option<(Instant, usize)>,
    /// Old-timeline packet immediately following the last encoded packet,
    /// crossfaded into the first packet encoded after a trim.
    fade_scratch: Vec<T::Sample>,
    crossfade_pending: bool,
    trimmed_samples: u64,
    trim_events: u64,
    adaptive: AdaptiveState,
    /// Fade in the first fresh packet after an interruption (adaptive only).
    ramp_pending: bool,
}

/// Runtime state of the adaptive queue target. Reset on every pause/stop so
/// an ordinary pause is never mistaken for starvation.
#[derive(Debug, Default)]
struct AdaptiveState {
    /// Current target; `None` until adaptive mode is configured.
    target: Option<Duration>,
    /// Pacer lateness of the last sent packet. Kept across pauses because
    /// the pacer timeline is, so only new lateness counts.
    lateness: Duration,
    /// Largest lateness growth since the last adaptation.
    late_by: Option<Duration>,
    /// Last increase, decrease or reset; the stable period counts from here.
    last_change: Option<Instant>,
    increases: u64,
    decreases: u64,
}

/// One consumer-side backlog trim, reported outside the control lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BacklogTrimReport {
    pub trimmed: usize,
    pub standing: usize,
    pub total_trimmed: u64,
    pub events: u64,
}

enum EncodeStep {
    Empty,
    Skipped(usize),
    Packet,
}

struct EncodedPacket {
    buffer: Box<RtpChaChaBuffer>,
    meta: RtpPacketMeta,
}

/// Critical error in RTP recorder session that should terminate it; non-critical errors
/// result in a timeline jump instead.
#[derive(thiserror::Error, Debug)]
pub enum RtpRecorderError<T: Error> {
    #[error("{0}")]
    Codec(T),
    #[error("{0}")]
    Rtsp(#[from] RtspError),
    #[error("Overflow")]
    Overflow,
    #[error("Encoder cannot reset at a live capture discontinuity")]
    DiscontinuityUnsupported,
}

impl<T: AudioEncoder> RtpRecorder<T> {
    const UDP_QUEUE_SIZE: usize = 16;
    const PACKETS_RING_MULTIPLIER: usize = 50;
    /// Encode-ahead bound in low-latency mode (at least two packets).
    const LOW_LATENCY_ENCODE_AHEAD: Duration = Duration::from_millis(20);
    /// Smallest empty interval that counts as jitter (at least two packets).
    const ADAPTIVE_MIN_GAP: Duration = Duration::from_millis(20);
    /// An empty interval at least this long is an idle source, not starvation.
    const ADAPTIVE_IDLE_GAP: Duration = Duration::from_secs(2);
    /// Stable playback required before each slow decrease.
    const ADAPTIVE_STABLE: Duration = Duration::from_secs(10);
    const ADAPTIVE_DECREASE: Duration = Duration::from_millis(10);
    /// Fade-in length after an interruption; never longer than one packet.
    const HANDOFF_RAMP: Duration = Duration::from_millis(5);

    pub fn new(
        encoder: T,
        stream_type: StreamType,
        latency_ms: u64,
        samples_per_packet: NonZeroUsize,
        frame_size_in_samples: NonZeroUsize,
        cipher: RtpCipher,
    ) -> (Self, RingProducer<T::Sample>) {
        let sample_rate = NonZeroU32::new(encoder.output_type().sample_rate).expect("RTP sample rate must be nonzero");
        // Bound both decoded audio queued ahead and bursts into the remote UDP queue.
        let pacer = RtpTxPacer::new(
            sample_rate,
            // Enforce real-time pacing except for MainHighAudio.
            if stream_type == StreamType::MainHighAudio {
                Duration::from_millis(150)
            } else {
                Duration::ZERO
            },
            Self::udp_interval(sample_rate, samples_per_packet.get() / frame_size_in_samples.get()),
            NonZeroU32::new(4).unwrap(),
        );
        let (producer, ring) = RingBuffer::spsc(samples_per_packet.get() * Self::PACKETS_RING_MULTIPLIER);

        let mut empty_buffers = VecDeque::new();
        for _ in 0..Self::UDP_QUEUE_SIZE {
            empty_buffers.push_back(RtpChaChaBuffer::new().into());
        }
        (
            RtpRecorder {
                ring,
                cipher,
                stream_type,
                latency_ms,
                ts: 0,
                seq: ModSeq(0),
                encoder,
                pcm_scratch: vec![T::Sample::default(); samples_per_packet.get()],
                encoder_used: false,
                needs_codec_reset: false,
                samples_per_packet,
                frame_size_in_samples,
                pacer,
                empty_buffers,
                pending_transmit: VecDeque::with_capacity(Self::UDP_QUEUE_SIZE),
                pause_discard_up_to: None,
                samples_per_sec: sample_rate.get() as u64 * frame_size_in_samples.get() as u64,
                max_pending: Self::UDP_QUEUE_SIZE,
                backlog_trim: None,
                trim_window: None,
                fade_scratch: vec![T::Sample::default(); samples_per_packet.get()],
                crossfade_pending: false,
                trimmed_samples: 0,
                trim_events: 0,
                adaptive: AdaptiveState::default(),
                ramp_pending: false,
            },
            producer,
        )
    }

    fn udp_interval(sample_rate: NonZeroU32, packet_frames: usize) -> Duration {
        // Allow at least twice the nominal packet rate so UDP pacing can also
        // recover from scheduling delays. Count frames, not interleaved samples.
        let ns = (packet_frames as u128 * 1_000_000_000) / (sample_rate.get() as u128 * 2);
        Duration::from_nanos(ns.min(1_000_000) as u64)
    }

    pub fn total_consumed(&mut self) -> usize {
        self.ring.stat().consumed
    }

    pub fn delay_pacing(&mut self, duration: Duration) {
        self.pacer.delay(duration);
    }

    /// Mark/discard pre-pause queued audio. While paused, `extend_boundary`
    /// advances the discard boundary to include newly queued stale data. On
    /// resume, keep the boundary fixed so fresh post-resume capture is preserved.
    /// Returns the number of samples consumed from the ring.
    pub(crate) fn discard_paused_queued_audio(&mut self, extend_boundary: bool) -> usize {
        let stat = self.ring.stat();
        let boundary = stat.written;
        match self.pause_discard_up_to {
            None => {
                self.pause_discard_up_to = Some(boundary);
                self.needs_codec_reset |= self.encoder_used;
                self.reset_trim_state();
                self.ramp_pending = self.adaptive.target.is_some();
                while let Some(packet) = self.pending_transmit.pop_front() {
                    self.empty_buffers.push_back(packet.buffer);
                }
            }
            Some(limit) if extend_boundary => {
                self.pause_discard_up_to = Some(limit.max(boundary));
            }
            Some(_) => {}
        }
        let Some(limit) = self.pause_discard_up_to else { return 0; };
        let discard = limit.saturating_sub(stat.consumed).min(stat.readable);
        if discard == 0 {
            return 0;
        }
        let frames = (discard / self.frame_size_in_samples.get()) as u64;
        self.ring.read_commit(discard);
        self.ts += frames;
        discard
    }

    /// Apply an explicit pause-discard boundary captured at the producer gate.
    /// This is authoritative for fast pause/resume where no reconcile ran while
    /// paused. Pending encoded packets are stale and are drained.
    pub(crate) fn mark_pause_discard_boundary(&mut self, boundary: usize) {
        let stat = self.ring.stat();
        let boundary = boundary.max(stat.consumed);
        self.needs_codec_reset |= self.encoder_used;
        self.reset_trim_state();
        self.ramp_pending = self.adaptive.target.is_some();
        match self.pause_discard_up_to {
            None => {
                self.pause_discard_up_to = Some(boundary);
            }
            Some(limit) => {
                self.pause_discard_up_to = Some(limit.max(boundary));
            }
        }
        while let Some(packet) = self.pending_transmit.pop_front() {
            self.empty_buffers.push_back(packet.buffer);
        }
        let Some(limit) = self.pause_discard_up_to else { return; };
        let discard = limit.saturating_sub(stat.consumed).min(stat.readable);
        if discard == 0 {
            return;
        }
        let frames = (discard / self.frame_size_in_samples.get()) as u64;
        self.ring.read_commit(discard);
        self.ts += frames;
    }

    /// Discard any remaining pre-pause audio up to the pause boundary, then
    /// clear the boundary so post-resume capture flows normally.
    pub(crate) fn finish_pause_discard(&mut self) -> usize {
        if self.pause_discard_up_to.is_none() {
            return 0;
        }
        let discarded = self.discard_paused_queued_audio(false);
        self.pause_discard_up_to = None;
        discarded
    }

    pub fn latency_ms(&self) -> u64 {
        self.latency_ms
    }

    /// Ring timeline position written by the producer so far.
    pub(crate) fn written_boundary(&mut self) -> usize {
        self.ring.stat().written
    }

    /// Apply the owner's low-latency policy. The control only accepts it
    /// before the first start, so this changes at most once per session.
    pub(crate) fn configure_backlog_trim(&mut self, trim: Option<BacklogTrim>) {
        if self.backlog_trim == trim {
            return;
        }
        self.backlog_trim = trim;
        self.adaptive = AdaptiveState {
            target: trim.and_then(|trim| trim.adaptive.map(|bounds| {
                // Keep a learned target across a reconfigure, inside new bounds.
                self.adaptive.target.unwrap_or(trim.target).clamp(bounds.min, bounds.max)
            })),
            ..AdaptiveState::default()
        };
        if self.adaptive.target.is_none() {
            self.ramp_pending = false;
        }
        self.max_pending = match trim {
            None => Self::UDP_QUEUE_SIZE,
            Some(_) => {
                let packet_ns = self.samples_per_packet.get() as u128 * 1_000_000_000 / self.samples_per_sec as u128;
                let ahead = (Self::LOW_LATENCY_ENCODE_AHEAD.as_nanos().div_ceil(packet_ns.max(1))) as usize;
                ahead.clamp(2, Self::UDP_QUEUE_SIZE)
            }
        };
        self.reset_trim_state();
    }

    /// Forget the observation window and any pending splice. Called when not
    /// running and at every pause/stop discard (a discontinuity anyway).
    pub(crate) fn reset_trim_state(&mut self) {
        self.trim_window = None;
        self.crossfade_pending = false;
        self.adaptive.late_by = None;
        self.adaptive.last_change = None;
    }

    /// Current adaptive target, if adaptive mode is active.
    pub(crate) fn adaptive_target(&self) -> Option<Duration> {
        self.adaptive.target
    }

    /// Trim policy with the adaptive target applied.
    fn effective_trim(&self) -> Option<BacklogTrim> {
        let mut trim = self.backlog_trim?;
        if let Some(target) = self.adaptive.target {
            trim.target = target;
            trim.high = BacklogTrim::high_for(target);
        }
        Some(trim)
    }

    /// Record pacer lateness of a sent packet: growth between consecutive
    /// packets is time the receiver was short of media (source starvation or
    /// scheduling jitter). Bursty delivery ahead of real time never grows it.
    fn observe_lateness(&mut self, lateness: Duration) {
        if self.adaptive.target.is_none() {
            return;
        }
        let growth = lateness.saturating_sub(self.adaptive.lateness);
        self.adaptive.lateness = lateness;
        if growth >= Self::ADAPTIVE_MIN_GAP {
            self.adaptive.late_by = Some(self.adaptive.late_by.unwrap_or_default().max(growth));
        }
    }

    fn duration_samples(&self, duration: Duration) -> usize {
        let samples = duration.as_nanos() * self.samples_per_sec as u128 / 1_000_000_000;
        samples.min(usize::MAX as u128) as usize
    }

    /// Adjust the adaptive target from real signals: measured lateness growth
    /// (starvation or scheduling jitter) raises it quickly, by at most the
    /// current target; a long stable period lowers it slowly. A gap of
    /// `ADAPTIVE_IDLE_GAP` or more is an idle source and changes nothing.
    fn adapt(&mut self, now: Instant) {
        let (Some(target), Some(bounds)) = (self.adaptive.target, self.backlog_trim.and_then(|t| t.adaptive)) else {
            return;
        };
        let last_change = *self.adaptive.last_change.get_or_insert(now);
        if let Some(gap) = self.adaptive.late_by.take() {
            self.adaptive.last_change = Some(now);
            if gap < Self::ADAPTIVE_IDLE_GAP {
                let next = (target + gap.min(target)).min(bounds.max);
                if next != target {
                    self.adaptive.target = Some(next);
                    self.adaptive.increases += 1;
                }
            }
            return;
        }
        if now.saturating_duration_since(last_change) >= Self::ADAPTIVE_STABLE && target > bounds.min {
            self.adaptive.target = Some(target.saturating_sub(Self::ADAPTIVE_DECREASE).max(bounds.min));
            self.adaptive.last_change = Some(now);
            self.adaptive.decreases += 1;
        }
    }

    /// Consumer-side music backlog trim on the output ring; never touches the
    /// producer. Drops the oldest whole packets still in the PCM ring once the
    /// standing backlog (window minimum of PCM ring plus encoded packets)
    /// exceeded `high` for a whole `sustain` window, leaving `target`.
    ///
    /// The RTP timestamp and pacer schedule are *not* advanced for dropped
    /// audio: the receiver sees a continuous, real-time paced timeline whose
    /// content is spliced, so its playout latency falls by the trimmed amount.
    /// Trims are whole packets (hence whole stereo frames). The first packet
    /// after the splice is crossfaded from the dropped head packet, so the
    /// transition is one packet long and the codec needs no reset.
    pub(crate) fn trim_backlog(&mut self, now: Instant) -> Option<BacklogTrimReport> {
        self.backlog_trim?;
        let packet = self.samples_per_packet.get();
        let readable = self.ring.stat().readable;
        let queued = readable + self.pending_transmit.len() * packet;
        self.adapt(now);
        let trim = self.effective_trim()?;
        let (start, min) = match self.trim_window {
            None => {
                self.trim_window = Some((now, queued));
                return None;
            }
            Some((start, min)) => (start, min.min(queued)),
        };
        if now.saturating_duration_since(start) < trim.sustain {
            self.trim_window = Some((start, min));
            return None;
        }
        self.trim_window = Some((now, queued));
        if min <= self.duration_samples(trim.high) {
            return None;
        }
        // Keep at least one packet queued so the splice never underruns.
        let excess = min.saturating_sub(self.duration_samples(trim.target));
        let dropped = excess.min(readable.saturating_sub(packet)) / packet * packet;
        if dropped == 0 {
            return None;
        }
        if !self.crossfade_pending {
            let mut segments = self.ring.iter_segments(packet, false);
            if let Some(RingSegment::Data(frames)) = segments.next() {
                if frames.len() == packet {
                    self.fade_scratch.copy_from_slice(frames);
                    self.crossfade_pending = true;
                }
            }
            segments.drop_without_commit();
        }
        self.ring.read_commit(dropped);
        self.trimmed_samples += dropped as u64;
        self.trim_events += 1;
        Some(BacklogTrimReport {
            trimmed: dropped,
            standing: min,
            total_trimmed: self.trimmed_samples,
            events: self.trim_events,
        })
    }

    pub(crate) fn samples_to_ms(&self, samples: usize) -> u64 {
        samples as u64 * 1000 / self.samples_per_sec.max(1)
    }

    pub fn encode_into(encoder: &mut T, frames: &[T::Sample], payload: &mut [u8]) -> Result<(usize, usize), RtpRecorderError<T::Error>> {
        let packet_samples = frames.len();

        match encoder.encode(frames, payload) {
            Err(err) => {
                warn!("Failed to encode audio, skipping by {packet_samples} samples: {err}");
                Err(RtpRecorderError::Codec(err))
            }
            Ok((written, consumed)) => {
                if consumed != packet_samples {
                    warn!("Encoder did not consume all samples! written={written} consumed={consumed}/{packet_samples}");
                    return Err(RtpRecorderError::Overflow);
                }

                Ok((written, consumed))
            }
        }
    }

    pub fn prepare_header(stream_type: u8, ts: ModSeq<u32>, seq: ModSeq<u16>) -> RtpHeader {
        RtpHeader {
            version: 2,
            padding: false,
            extension: false,
            csrc_count: 0,
            marker: false,
            payload_type: stream_type,
            sequence_number: seq.0,
            timestamp: ts.0,
            ssrc: 0,
        }
    }

    pub fn prepare_packet(
        cipher: &mut RtpCipher,
        encoder: &mut T,
        frames: &[T::Sample],
        buf: &mut RtpChaChaBuffer,
        stream_type: u8,
        ts: ModSeq<u32>,
        seq: ModSeq<u16>,
    ) -> Result<(), RtpRecorderError<T::Error>> {
        // Take an aligned buffer and start writing payload past the 12 bytes RTP header mark.
        let buf_unsafe = unsafe { buf.uninit_slice_mut() };
        let buf_len = buf_unsafe.len();
        let payload = &mut buf_unsafe[RTP_HEADER_SIZE..buf_len - RTP_PACKET_OVERHEAD_CHACHA];

        let (written, _consumed) = Self::encode_into(encoder, frames, payload)?;

        let header = Self::prepare_header(stream_type, ts, seq);
        trace!("Header: {header:?}");
        let len = cipher.encode(buf_unsafe, written, &header)?.len();
        unsafe { buf.assume_written(len) }

        Ok(())
    }

    pub fn _drop_packets_older_than_ts(&mut self, ts: u64) {
        while self
            .pending_transmit
            .front()
            .is_some_and(|packet| packet.meta.first_ts < ts)
        {
            let packet = self.pending_transmit.pop_front().unwrap();
            self.empty_buffers.push_back(packet.buffer);
        }
    }

    pub fn rewind_rounding(&mut self, samples: usize) {
        // If we are forced to rewind, for safety round the number of samples to expected number of samples in a packet.
        // This isn't a _strict_ protocol requirement, but for some receivers it may be an undefined behavior.

        let packet_samples = self.samples_per_packet.get();
        let packets = samples.div_ceil(packet_samples);
        let packet_ts = (packet_samples / self.frame_size_in_samples.get()) as u64;
        self.ts += packets as u64 * packet_ts;
        let samples_to_commit = packets * packet_samples;

        self.ring.read_commit(samples_to_commit);
    }

    pub fn encode_all(&mut self) -> Result<(), RtpRecorderError<T::Error>> {
        while self.encode_one()? {}
        Ok(())
    }

    /// Reserve one PCM packet under the generation lock. Copy and advance the
    /// ring atomically with respect to pause/start, but do not run codec, cipher,
    /// logging or sink callbacks under that lock.
    fn reserve_one(&mut self, live_capture: bool) -> EncodeStep {
        if self.empty_buffers.is_empty() || self.pending_transmit.len() >= self.max_pending {
            return EncodeStep::Empty;
        }
        let packet_samples = self.samples_per_packet.get();
        let mut segments = self.ring.iter_segments(packet_samples, false);
        let mut samples_to_skip = packet_samples;
        let frames = match segments.next() {
            Some(RingSegment::Data(frames)) if frames.len() == packet_samples => Some(frames),
            Some(RingSegment::Data(frames)) => match segments.next() {
                Some(RingSegment::Gap(n)) => {
                    if live_capture {
                        samples_to_skip = frames.len() + n;
                    }
                    None
                }
                _ => {
                    segments.drop_without_commit();
                    return EncodeStep::Empty;
                }
            },
            Some(RingSegment::Gap(n)) | Some(RingSegment::Overflow(n)) => {
                samples_to_skip = n;
                None
            }
            None => {
                segments.drop_without_commit();
                return EncodeStep::Empty;
            }
            Some(RingSegment::Underflow(_)) => unreachable!("underflow emission is disabled"),
        };
        if let Some(frames) = frames {
            self.pcm_scratch.copy_from_slice(frames);
            drop(segments);
            EncodeStep::Packet
        } else {
            segments.drop_without_commit();
            if live_capture {
                // Skip only the missing samples and any incomplete packet
                // preceding them, never the valid PCM after a live gap.
                let frame = self.frame_size_in_samples.get();
                let readable = self.ring.stat().readable;
                let skip = samples_to_skip.min(readable) / frame * frame;
                if skip == 0 { return EncodeStep::Empty; }
                self.ring.read_commit(skip);
                self.ts += (skip / frame) as u64;
                self.needs_codec_reset |= self.encoder_used;
                EncodeStep::Skipped(skip)
            } else {
                self.rewind_rounding(samples_to_skip);
                EncodeStep::Skipped(samples_to_skip)
            }
        }
    }

    fn reset_codec_if_needed(&mut self) -> Result<(), RtpRecorderError<T::Error>> {
        if self.needs_codec_reset {
            if !self.encoder.reset_after_discontinuity().map_err(RtpRecorderError::Codec)? {
                return Err(RtpRecorderError::DiscontinuityUnsupported);
            }
            self.needs_codec_reset = false;
            self.encoder_used = false;
        }
        Ok(())
    }

    /// Called outside the control lock. The reserved PCM belongs to the old
    /// epoch even if a pause/resume occurs here. The next reconciliation purges
    /// its encoded output for live capture; generic recorders retain it.
    fn complete_step(&mut self, step: EncodeStep) -> Result<bool, RtpRecorderError<T::Error>> {
        match step {
            EncodeStep::Empty => return Ok(false),
            EncodeStep::Skipped(n) => {
                warn!("Missing audio during recording; skipping at least {n} samples");
                return Ok(true);
            }
            EncodeStep::Packet => {}
        }
        let ts_jump = (self.samples_per_packet.get() / self.frame_size_in_samples.get()) as u64;
        if std::mem::take(&mut self.crossfade_pending) {
            crossfade(&mut self.pcm_scratch, &self.fade_scratch, self.frame_size_in_samples.get());
        }
        if std::mem::take(&mut self.ramp_pending) {
            let frames = self.duration_samples(Self::HANDOFF_RAMP) / self.frame_size_in_samples.get();
            fade_in(&mut self.pcm_scratch, self.frame_size_in_samples.get(), frames);
        }
        let buffer = self.empty_buffers.front_mut().unwrap();
        self.encoder_used = true;
        let result = Self::prepare_packet(
            &mut self.cipher,
            &mut self.encoder,
            &self.pcm_scratch,
            buffer,
            self.stream_type as _,
            ModSeq(self.ts as u32),
            self.seq,
        );
        let meta = RtpPacketMeta { first_ts: self.ts, end_ts: self.ts + ts_jump };
        self.ts += ts_jump;
        result?;
        self.seq = self.seq + 1;
        self.pending_transmit.push_back(EncodedPacket {
            buffer: self.empty_buffers.pop_front().unwrap(),
            meta,
        });
        Ok(true)
    }

    fn encode_one(&mut self) -> Result<bool, RtpRecorderError<T::Error>> {
        self.reset_codec_if_needed()?;
        let step = self.reserve_one(false);
        self.complete_step(step)
    }

    /// Encode and transmit until input is exhausted or pacing requires a wakeup.
    pub fn flush(
        &mut self,
        callback: &mut dyn FnMut(&[&[u8]]) -> Result<usize, RtspError>,
    ) -> Result<Option<Instant>, RtpRecorderError<T::Error>> {
        self.flush_guarded(callback, |recorder| Some(recorder.encode_one()))
    }

    /// Revalidate the captured control epoch for each packet transaction.
    /// A transition cannot interrupt a packet's ring commit, and no old flush
    /// can drain fresh post-resume PCM. Sends have their own epoch guard.
    pub(crate) fn flush_for_epoch(
        &mut self,
        control: &AudioRecorderControl,
        generation: u64,
        live_capture: bool,
        callback: &mut dyn FnMut(&[&[u8]]) -> Result<usize, RtspError>,
    ) -> Result<Option<Instant>, RtpRecorderError<T::Error>> {
        self.flush_guarded(callback, |recorder| {
            if let Err(err) = recorder.reset_codec_if_needed() {
                return Some(Err(err));
            }
            let step = control.when_running(generation, || recorder.reserve_one(live_capture))?;
            Some(recorder.complete_step(step))
        })
    }

    fn flush_guarded(
        &mut self,
        callback: &mut dyn FnMut(&[&[u8]]) -> Result<usize, RtspError>,
        mut encode: impl FnMut(&mut Self) -> Option<Result<bool, RtpRecorderError<T::Error>>>,
    ) -> Result<Option<Instant>, RtpRecorderError<T::Error>> {
        loop {
            loop {
                match encode(self) {
                    None => return Ok(None),
                    Some(result) => if !result? { break; },
                }
            }
            if self.pending_transmit.is_empty() {
                return Ok(None);
            }
            if let Some(wake_at) = self.drain_encoded(callback)? {
                return Ok(Some(wake_at));
            }
        }
    }

    fn drain_encoded(&mut self, callback: &mut dyn FnMut(&[&[u8]]) -> Result<usize, RtspError>) -> Result<Option<Instant>, RtspError> {
        self.drain_encoded_with_clock(callback, Instant::now)
    }

    fn drain_encoded_with_clock(
        &mut self,
        callback: &mut dyn FnMut(&[&[u8]]) -> Result<usize, RtspError>,
        mut clock: impl FnMut() -> Instant,
    ) -> Result<Option<Instant>, RtspError> {
        const UDP_BATCH_SIZE: usize = 16;

        while !self.pending_transmit.is_empty() {
            let now = clock();
            let decision = self
                .pacer
                .inspect(now, self.pending_transmit.iter().map(|packet| packet.meta), UDP_BATCH_SIZE);
            if decision.permits == 0 {
                return Ok(decision.wake_at);
            }

            let batch = RtpChaChaBuffer::build_send_slices::<UDP_BATCH_SIZE>(
                self.pending_transmit
                    .iter()
                    .take(decision.permits)
                    .map(|packet| packet.buffer.as_ref()),
            );
            let sent = match callback(&batch[..decision.permits]) {
                Ok(sent) => sent,
                Err(RtspError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => 0,
                Err(err) => return Err(err),
            };
            assert!(sent <= decision.permits);
            if let Some(last) = self.pending_transmit.iter().take(sent).last() {
                let lateness = self.pacer.lateness(now, last.meta);
                self.observe_lateness(lateness);
            }
            self.pacer.commit(
                now,
                self.pending_transmit
                    .iter()
                    .take(sent)
                    .map(|packet| packet.meta),
            );
            self.empty_buffers.extend(
                self.pending_transmit
                    .drain(..sent)
                    .map(|packet| packet.buffer),
            );

            // The socket peer has no writable notification. Retry without losing
            // the unsent suffix or spinning when the socket is backpressured.
            if sent < decision.permits {
                return Ok(Some(clock() + self.pacer.udp_interval()));
            }
        }
        Ok(None)
    }
}

/// Linear fade from silence over the first `frames` frames, one weight per
/// frame so channels stay aligned. Unsupported sample formats are unchanged.
fn fade_in<S: 'static>(samples: &mut Vec<S>, frame: usize, frames: usize) {
    let frames = frames.min(samples.len() / frame.max(1));
    if frames == 0 {
        return;
    }
    let den = frames as i64;
    if let Some(samples) = (samples as &mut dyn Any).downcast_mut::<Vec<i16>>() {
        for (index, sample) in samples.iter_mut().take(frames * frame).enumerate() {
            *sample = (*sample as i64 * (index / frame) as i64 / den) as i16;
        }
    } else if let Some(samples) = (samples as &mut dyn Any).downcast_mut::<Vec<f32>>() {
        for (index, sample) in samples.iter_mut().take(frames * frame).enumerate() {
            *sample *= (index / frame) as f32 / den as f32;
        }
    }
}

/// Linear per-frame crossfade from `from` into `to`, one weight per frame so
/// channels stay aligned. Sample formats without a mix rule splice directly.
fn crossfade<S: 'static>(to: &mut Vec<S>, from: &Vec<S>, frame: usize) {
    let frames = to.len() / frame.max(1);
    let den = frames as i64 + 1;
    if let (Some(to), Some(from)) = ((to as &mut dyn Any).downcast_mut::<Vec<i16>>(), (from as &dyn Any).downcast_ref::<Vec<i16>>()) {
        for (index, (to, from)) in to.iter_mut().zip(from).enumerate() {
            let w = (index / frame) as i64 + 1;
            *to = ((*from as i64 * (den - w) + *to as i64 * w) / den) as i16;
        }
    } else if let (Some(to), Some(from)) = ((to as &mut dyn Any).downcast_mut::<Vec<f32>>(), (from as &dyn Any).downcast_ref::<Vec<f32>>()) {
        for (index, (to, from)) in to.iter_mut().zip(from).enumerate() {
            let w = ((index / frame) as i64 + 1) as f32 / den as f32;
            *to = *from * (1.0 - w) + *to * w;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::audio::AudioStreamBasicDescription;
    use std::convert::Infallible;

    pub(crate) struct TestEncoder;

    impl AudioEncoder for TestEncoder {
        type Error = Infallible;
        type Sample = i16;

        fn input_type(&self) -> AudioStreamBasicDescription {
            AudioStreamBasicDescription::fill_pcm(48_000, 16, 16, 2, false)
        }

        fn output_type(&self) -> AudioStreamBasicDescription {
            self.input_type()
        }

        fn reset_after_discontinuity(&mut self) -> Result<bool, Self::Error> {
            Ok(true)
        }

        fn encode(&mut self, samples: &[i16], output: &mut [u8]) -> Result<(usize, usize), Infallible> {
            output[0] = 42;
            Ok((1, samples.len()))
        }
    }

    pub(crate) fn recorder() -> (RtpRecorder<TestEncoder>, RingProducer<i16>) {
        RtpRecorder::new(
            TestEncoder,
            StreamType::MainAudio,
            250,
            NonZeroUsize::new(960).unwrap(),
            NonZeroUsize::new(2).unwrap(),
            RtpCipher::None,
        )
    }

    #[test]
    fn incomplete_packet_stays_unread_until_more_samples_arrive() {
        let (mut recorder, mut producer) = recorder();
        producer.write(&vec![1; 1000]);
        recorder.encode_all().unwrap();
        assert_eq!(recorder.ring.stat().consumed, 960);
        assert_eq!(recorder.pending_transmit.len(), 1);
        assert_eq!(recorder.ts, 480);

        recorder.encode_all().unwrap();
        assert_eq!(recorder.ring.stat().consumed, 960);
        producer.write(&vec![2; 920]);
        recorder.encode_all().unwrap();
        assert_eq!(recorder.ring.stat().consumed, 1920);
        assert_eq!(recorder.pending_transmit.len(), 2);
        assert_eq!(recorder.ts, 960);
    }

    #[test]
    fn gaps_skip_whole_packets_without_encoding_missing_samples() {
        // Gap at the read head, inside a packet, and spanning several packets.
        for (prefix, gap, skipped_packets) in [(0, 100, 1), (100, 100, 1), (100, 2000, 3)] {
            let (mut recorder, mut producer) = recorder();
            producer.write(&vec![1; prefix]);
            producer.advance_timeline(gap);
            producer.write(&vec![2; (skipped_packets + 1) * 960 - prefix - gap]);

            recorder.encode_all().unwrap();
            assert_eq!(recorder.ring.stat().consumed, (skipped_packets + 1) * 960);
            assert_eq!(recorder.pending_transmit.len(), 1);
            assert_eq!(recorder.seq, ModSeq(1));
            assert_eq!(recorder.pending_transmit[0].meta.first_ts, skipped_packets as u64 * 480);
            assert_eq!(recorder.ts, (skipped_packets + 1) as u64 * 480);
        }
    }

    #[test]
    fn overflow_still_rounds_forward_to_a_packet_boundary() {
        let (mut recorder, mut producer) = recorder();
        let capacity = producer.capacity();
        producer.write_default(capacity + 1);
        recorder.encode_all().unwrap();

        assert_eq!(recorder.pending_transmit.len(), 16);
        assert_eq!(recorder.pending_transmit[0].meta.first_ts, 480);
        assert_eq!(recorder.ring.stat().consumed, 17 * 960);
        assert_eq!(recorder.ts, 17 * 480);
    }

    struct FailingEncoder {
        calls: usize,
    }

    impl AudioEncoder for FailingEncoder {
        type Error = std::io::Error;
        type Sample = i16;

        fn input_type(&self) -> AudioStreamBasicDescription {
            TestEncoder.input_type()
        }

        fn output_type(&self) -> AudioStreamBasicDescription {
            self.input_type()
        }

        fn encode(&mut self, samples: &[i16], output: &mut [u8]) -> Result<(usize, usize), Self::Error> {
            self.calls += 1;
            if self.calls == 2 {
                return Err(std::io::Error::other("test encoder failure"));
            }
            output[0] = 42;
            Ok((1, samples.len()))
        }
    }

    #[test]
    fn failed_encode_consumes_current_packet_and_preserves_previous_packet() {
        let (mut recorder, mut producer) = RtpRecorder::new(
            FailingEncoder { calls: 0 },
            StreamType::MainAudio,
            250,
            NonZeroUsize::new(960).unwrap(),
            NonZeroUsize::new(2).unwrap(),
            RtpCipher::None,
        );
        producer.write(&vec![1; 2880]);
        assert!(matches!(recorder.encode_all(), Err(RtpRecorderError::Codec(_))));
        assert_eq!(recorder.ring.stat().consumed, 1920);
        assert_eq!(recorder.pending_transmit.len(), 1);
        assert_eq!(recorder.ts, 960);
        assert_eq!(recorder.seq, ModSeq(1));

        recorder.encode_all().unwrap();
        assert_eq!(recorder.ring.stat().consumed, 2880);
        assert_eq!(recorder.pending_transmit.len(), 2);
        assert_eq!(recorder.pending_transmit[1].meta.first_ts, 960);
        assert_eq!(recorder.ts, 1440);
        assert_eq!(recorder.seq, ModSeq(2));
    }

    #[test]
    fn udp_budget_sustains_realtime_across_packet_sizes_and_sample_rates() {
        // AAC-LC, AAC-ELD, Opus, PCM and packets requiring more than 1000 pps.
        for frames in [1024, 512, 480, 240, 120, 352, 16, 1] {
            for rate in [8_000, 16_000, 24_000, 44_100, 48_000, 96_000, 192_000] {
                let sample_rate = NonZeroU32::new(rate).unwrap();
                let interval = RtpRecorder::<TestEncoder>::udp_interval(sample_rate, frames);
                let mut pacer = RtpTxPacer::new(sample_rate, Duration::ZERO, interval, NonZeroU32::new(1).unwrap());
                let start = Instant::now();
                for index in 0..1000u64 {
                    let first_ts = index * frames as u64;
                    let packet = RtpPacketMeta {
                        first_ts,
                        end_ts: first_ts + frames as u64,
                    };
                    let elapsed_ns = (first_ts as u128 * 1_000_000_000).div_ceil(rate as u128);
                    let now = start + Duration::from_nanos(elapsed_ns as u64);
                    let decision = pacer.inspect(now, [packet], 1);
                    assert_eq!(decision.permits, 1, "frames={frames}, rate={rate}, index={index}");
                    assert!(decision.wake_at.is_none());
                    pacer.commit(now, [packet]);
                }
            }
        }
    }

    #[test]
    fn partial_send_commits_only_sent_prefix() {
        let (mut recorder, mut producer) = recorder();
        producer.write(&vec![0; 960 * 4]);
        recorder.encode_all().unwrap();
        let start = Instant::now();

        // Negotiated latency (250 ms) grants no write-ahead credit to MainAudio:
        // only the first packet is initially permitted.
        let wake_at = recorder
            .drain_encoded_with_clock(
                &mut |batch| {
                    assert_eq!(batch.len(), 1);
                    Ok(1)
                },
                || start,
            )
            .unwrap();
        assert_eq!(wake_at, Some(start + Duration::from_millis(10)));
        assert_eq!(recorder.pending_transmit.len(), 3);
        assert_eq!(recorder.pacer.last_end_ts(), Some(480));
        assert_eq!(recorder.pending_transmit.front().unwrap().meta.first_ts, 480);
        assert_eq!(recorder.empty_buffers.len(), 13);

        // Once media time catches up, all three remaining packets are eligible.
        // A partial socket send must commit only the first of those three.
        let now = start + Duration::from_millis(30);
        let wake_at = recorder
            .drain_encoded_with_clock(
                &mut |batch| {
                    assert_eq!(batch.len(), 3);
                    Ok(1)
                },
                || now,
            )
            .unwrap();
        assert_eq!(wake_at, Some(now + recorder.pacer.udp_interval()));
        assert_eq!(recorder.pending_transmit.len(), 2);
        assert_eq!(recorder.pacer.last_end_ts(), Some(960));
        assert_eq!(recorder.pending_transmit.front().unwrap().meta.first_ts, 960);
        assert_eq!(recorder.empty_buffers.len(), 14);
    }

    #[test]
    fn blocked_or_failed_send_keeps_packets_and_anchor() {
        let (mut recorder, mut producer) = recorder();
        producer.write(&vec![0; 960]);
        let wake_at = recorder
            .flush(&mut |_| Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into()))
            .unwrap();
        assert!(wake_at.is_some());
        assert!(!recorder.pacer.has_anchor());
        assert_eq!(recorder.pending_transmit.len(), 1);
        assert!(
            recorder
                .flush(&mut |_| Err(RtspError::DisconnectNow))
                .is_err()
        );
        assert!(!recorder.pacer.has_anchor());
        assert_eq!(recorder.pending_transmit.len(), 1);
        assert!(recorder.flush(&mut |_| Ok(1)).unwrap().is_none());
        assert!(recorder.pending_transmit.is_empty());
        assert_eq!(recorder.empty_buffers.len(), 16);
    }

    #[test]
    fn rtp_wrap_and_rewind_preserve_monotonic_pacer_timestamps() {
        let (mut recorder, mut producer) = recorder();
        recorder.ts = u32::MAX as u64 - 239;
        producer.write(&vec![0; 960 * 2]);
        recorder.encode_all().unwrap();
        let start = Instant::now();
        let wake_at = recorder
            .drain_encoded_with_clock(
                &mut |batch| {
                    assert_eq!(batch.len(), 1);
                    assert_eq!(RtpHeader::from_buf(batch[0]).unwrap().timestamp, u32::MAX - 239);
                    Ok(1)
                },
                || start,
            )
            .unwrap();
        assert_eq!(wake_at, Some(start + Duration::from_millis(10)));
        assert!(
            recorder
                .drain_encoded_with_clock(
                    &mut |batch| {
                        assert_eq!(batch.len(), 1);
                        assert_eq!(RtpHeader::from_buf(batch[0]).unwrap().timestamp, 240);
                        Ok(1)
                    },
                    || start + Duration::from_millis(10),
                )
                .unwrap()
                .is_none()
        );
        let previous = recorder.pacer.last_end_ts().unwrap();
        recorder.rewind_rounding(1);
        producer.write(&vec![0; 960 * 2]);
        recorder.encode_all().unwrap();
        let wake_at = recorder
            .drain_encoded_with_clock(&mut |_| panic!("rewinding the timestamp must not bypass media pacing"), || {
                start + Duration::from_millis(10)
            })
            .unwrap();
        assert_eq!(wake_at, Some(start + Duration::from_millis(30)));
        assert_eq!(recorder.pacer.last_end_ts(), Some(previous));
        assert!(
            recorder
                .drain_encoded_with_clock(
                    &mut |batch| {
                        assert_eq!(batch.len(), 1);
                        assert_eq!(RtpHeader::from_buf(batch[0]).unwrap().timestamp, 1200);
                        Ok(1)
                    },
                    || wake_at.unwrap(),
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(recorder.pacer.last_end_ts(), Some(previous + 960));
    }

    // Test recorder: 48 kHz stereo, 960-sample (10 ms) packets, so
    // 96 samples per ms. Default trim: target 150 ms, high 225 ms, 1 s window.
    const MS: usize = 96;

    fn trimmed_recorder() -> (RtpRecorder<TestEncoder>, RingProducer<i16>) {
        let (mut recorder, producer) = recorder();
        recorder.configure_backlog_trim(Some(BacklogTrim::with_target(Duration::from_millis(150))));
        (recorder, producer)
    }

    #[test]
    fn backlog_trim_is_off_when_disabled_or_below_high() {
        let start = Instant::now();
        let (mut recorder, mut producer) = recorder();
        producer.write(&vec![0; 400 * MS]);
        for second in 0..4 {
            assert_eq!(recorder.trim_backlog(start + Duration::from_secs(second)), None);
        }
        assert_eq!(recorder.ring.stat().readable, 400 * MS);

        let (mut recorder, mut producer) = trimmed_recorder();
        producer.write(&vec![0; 220 * MS]);
        for second in 0..4 {
            assert_eq!(recorder.trim_backlog(start + Duration::from_secs(second)), None);
        }
        assert_eq!(recorder.ring.stat().readable, 220 * MS);
    }

    #[test]
    fn backlog_trim_needs_a_sustained_window_not_a_burst() {
        let start = Instant::now();
        let (mut recorder, mut producer) = trimmed_recorder();
        producer.write(&vec![0; 400 * MS]);
        assert_eq!(recorder.trim_backlog(start), None);
        // The queue dips below high inside the window: no trim at its end.
        recorder.ring.read_commit(300 * MS);
        assert_eq!(recorder.trim_backlog(start + Duration::from_millis(500)), None);
        producer.write(&vec![0; 300 * MS]);
        assert_eq!(recorder.trim_backlog(start + Duration::from_secs(1)), None);
        assert_eq!(recorder.ring.stat().readable, 400 * MS);
    }

    #[test]
    fn sustained_backlog_trims_oldest_whole_packets_to_target_once() {
        let start = Instant::now();
        let (mut recorder, mut producer) = trimmed_recorder();
        producer.write(&vec![0; 400 * MS]);
        assert_eq!(recorder.trim_backlog(start), None);
        assert_eq!(recorder.trim_backlog(start + Duration::from_millis(500)), None);
        let report = recorder.trim_backlog(start + Duration::from_secs(1)).unwrap();
        assert_eq!(report.trimmed, 250 * MS);
        assert_eq!(report.standing, 400 * MS);
        assert_eq!((report.total_trimmed, report.events), (250 * MS as u64, 1));
        // Whole packets, hence whole stereo frames; oldest PCM dropped first.
        assert_eq!(report.trimmed % 960, 0);
        assert_eq!(report.trimmed % 2, 0);
        assert_eq!(recorder.ring.stat().consumed, 250 * MS);
        assert_eq!(recorder.ring.stat().readable, 150 * MS);
        // RTP time and sequence are untouched by the splice.
        assert_eq!(recorder.ts, 0);
        assert_eq!(recorder.seq, ModSeq(0));

        // Steady state: producer and consumer at the same pace around target.
        // The standing backlog stays below high, so it never trims again.
        for tick in 1..=500u64 {
            producer.write(&vec![0; 960]);
            recorder.ring.read_commit(960);
            let now = start + Duration::from_secs(1) + Duration::from_millis(10 * tick);
            assert_eq!(recorder.trim_backlog(now), None);
        }
        assert_eq!(recorder.trim_events, 1);
    }

    #[test]
    fn trim_keeps_one_packet_and_bounds_encode_ahead() {
        let start = Instant::now();
        let mut trim = BacklogTrim::with_target(Duration::from_millis(20));
        trim.sustain = Duration::ZERO;
        let (mut recorder, mut producer) = recorder();
        recorder.configure_backlog_trim(Some(trim));
        producer.write(&vec![0; 400 * MS]);
        recorder.encode_all().unwrap();
        // Low-latency mode encodes only ~20 ms ahead, so the backlog stays
        // in the trimmable PCM ring rather than in encoded packets.
        assert_eq!(recorder.pending_transmit.len(), 2);
        assert_eq!(recorder.trim_backlog(start), None);
        let report = recorder.trim_backlog(start).unwrap();
        // Standing = 380 ms ring + 20 ms encoded; leaves 20 ms (encoded) and
        // at least one PCM packet.
        assert_eq!(report.standing, 400 * MS);
        assert_eq!(recorder.ring.stat().readable, 10 * MS);

        let (mut recorder, mut producer) = super::tests::recorder();
        producer.write(&vec![0; 400 * MS]);
        recorder.encode_all().unwrap();
        assert_eq!(recorder.pending_transmit.len(), 16, "default encode-ahead unchanged");
    }

    #[test]
    fn trim_crossfades_one_packet_with_aligned_frames() {
        let start = Instant::now();
        let mut trim = BacklogTrim::with_target(Duration::from_millis(20));
        trim.sustain = Duration::ZERO;
        let (mut recorder, mut producer) = recorder();
        recorder.configure_backlog_trim(Some(trim));
        // Dropped head (+1000) and the kept tail (-1000), 2 kept packets.
        producer.write(&vec![1000; 38 * 960]);
        producer.write(&vec![-1000; 2 * 960]);
        assert_eq!(recorder.trim_backlog(start), None);
        assert_eq!(recorder.trim_backlog(start).unwrap().trimmed, 38 * 960);

        recorder.encode_all().unwrap();
        assert_eq!(recorder.pending_transmit.len(), 2);
        assert_eq!(recorder.pending_transmit[0].meta.first_ts, 0);
        assert_eq!(recorder.pending_transmit[1].meta.first_ts, 480);
        // pcm_scratch now holds the second (unfaded) packet.
        assert!(recorder.pcm_scratch.iter().all(|&sample| sample == -1000));

        let (mut recorder, mut producer) = super::tests::recorder();
        recorder.configure_backlog_trim(Some(trim));
        producer.write(&vec![1000; 38 * 960]);
        producer.write(&vec![-1000; 2 * 960]);
        recorder.trim_backlog(start);
        recorder.trim_backlog(start).unwrap();
        recorder.max_pending = 1;
        recorder.encode_all().unwrap();
        let faded = &recorder.pcm_scratch;
        assert!(faded[0] > 990 && faded[959] < -990, "{} .. {}", faded[0], faded[959]);
        for frame in faded.chunks(2) {
            assert_eq!(frame[0], frame[1], "stereo channels share one weight");
        }
        assert!(faded.windows(2).all(|pair| pair[1] <= pair[0]), "monotonic fade");
        assert!(!recorder.crossfade_pending);
    }

    #[test]
    fn pause_discard_resets_trim_window_and_pending_crossfade() {
        let start = Instant::now();
        let mut trim = BacklogTrim::with_target(Duration::from_millis(20));
        trim.sustain = Duration::ZERO;
        let (mut recorder, mut producer) = recorder();
        recorder.configure_backlog_trim(Some(trim));
        producer.write(&vec![1; 40 * 960]);
        recorder.trim_backlog(start);
        recorder.trim_backlog(start).unwrap();
        assert!(recorder.crossfade_pending);
        recorder.discard_paused_queued_audio(true);
        assert!(!recorder.crossfade_pending);
        assert!(recorder.trim_window.is_none());
        assert_eq!(recorder.ring.stat().readable, 0);
    }

    #[test]
    fn crossfade_handles_f32_and_leaves_other_formats_spliced() {
        let mut to = vec![0.0f32; 8];
        crossfade(&mut to, &vec![1.0f32; 8], 2);
        assert!((to[0] - 0.8).abs() < 1e-6 && to[0] == to[1]);
        assert!((to[7] - 0.2).abs() < 1e-6);
        let mut to = vec![0i32; 4];
        crossfade(&mut to, &vec![9i32; 4], 2);
        assert_eq!(to, [0; 4]);
    }

    // 44.1 kHz stereo: 441-frame (10 ms) packets, 88.2 samples per ms.
    struct Encoder441;

    impl AudioEncoder for Encoder441 {
        type Error = Infallible;
        type Sample = i16;

        fn input_type(&self) -> AudioStreamBasicDescription {
            AudioStreamBasicDescription::fill_pcm(44_100, 16, 16, 2, false)
        }

        fn output_type(&self) -> AudioStreamBasicDescription {
            self.input_type()
        }

        fn reset_after_discontinuity(&mut self) -> Result<bool, Infallible> {
            Ok(true)
        }

        fn encode(&mut self, samples: &[i16], output: &mut [u8]) -> Result<(usize, usize), Infallible> {
            output[0] = 42;
            Ok((1, samples.len()))
        }
    }

    const PACKET441: usize = 882;

    fn adaptive_recorder(min_ms: u64, max_ms: u64, target_ms: u64) -> (RtpRecorder<Encoder441>, RingProducer<i16>) {
        let (mut recorder, producer) = RtpRecorder::new(
            Encoder441,
            StreamType::MainAudio,
            250,
            NonZeroUsize::new(PACKET441).unwrap(),
            NonZeroUsize::new(2).unwrap(),
            RtpCipher::None,
        );
        recorder.configure_backlog_trim(Some(BacklogTrim::with_adaptive(
            Duration::from_millis(target_ms),
            crate::audio::AdaptiveBounds { min: Duration::from_millis(min_ms), max: Duration::from_millis(max_ms) },
        )));
        (recorder, producer)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Steady cadence: one packet queued, flushed, drained every 10 ms.
    fn steady(recorder: &mut RtpRecorder<Encoder441>, producer: &mut RingProducer<i16>, from: Instant, packets: u64) -> Instant {
        let mut now = from;
        for _ in 0..packets {
            producer.write(&vec![1; PACKET441]);
            recorder.trim_backlog(now);
            send_at(recorder, now);
            now += ms(10);
        }
        now
    }

    fn send_at(recorder: &mut RtpRecorder<Encoder441>, now: Instant) {
        recorder.encode_all().unwrap();
        recorder.drain_encoded_with_clock(&mut |batch| Ok(batch.len()), || now).unwrap();
    }

    /// The next packet reaches the pacer only at `at` (source stall or
    /// scheduling delay), then the owner observes. Returns the next due time.
    fn late(recorder: &mut RtpRecorder<Encoder441>, producer: &mut RingProducer<i16>, at: Instant) -> Instant {
        producer.write(&vec![1; PACKET441]);
        send_at(recorder, at);
        recorder.trim_backlog(at);
        at + ms(10)
    }

    #[test]
    fn adaptive_ignores_normal_cadence_and_raises_on_starvation() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 400, 100);
        let start = Instant::now();
        let now = steady(&mut recorder, &mut producer, start, 50);
        assert_eq!(recorder.adaptive_target(), Some(ms(100)));
        assert_eq!(recorder.adaptive.lateness, Duration::ZERO);
        // The source stalls: the next packet goes out 80 ms past its deadline.
        let now = late(&mut recorder, &mut producer, now + ms(80));
        assert_eq!(recorder.adaptive_target(), Some(ms(180)));
        assert_eq!(recorder.adaptive.increases, 1);
        // Playback continues on the shifted timeline: no further growth.
        steady(&mut recorder, &mut producer, now, 20);
        assert_eq!(recorder.adaptive_target(), Some(ms(180)));
        assert_eq!(recorder.adaptive.increases, 1);
    }

    #[test]
    fn adaptive_increase_doubles_at_most_and_respects_max() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 150, 100);
        let start = Instant::now();
        let now = steady(&mut recorder, &mut producer, start, 5);
        let now = late(&mut recorder, &mut producer, now + ms(1500));
        assert_eq!(recorder.adaptive_target(), Some(ms(150)));
        // Already at max: a further stall changes nothing and counts nothing.
        let now = steady(&mut recorder, &mut producer, now, 2);
        late(&mut recorder, &mut producer, now + ms(500));
        assert_eq!(recorder.adaptive_target(), Some(ms(150)));
        assert_eq!(recorder.adaptive.increases, 1);
    }

    #[test]
    fn ordinary_pause_and_idle_source_are_not_starvation() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 400, 100);
        let start = Instant::now();
        let now = steady(&mut recorder, &mut producer, start, 5);
        // Pause, as the session does it: shift pacing and reset trim state.
        recorder.delay_pacing(ms(800));
        recorder.reset_trim_state();
        let now = late(&mut recorder, &mut producer, now + ms(800));
        assert_eq!(recorder.adaptive.lateness, Duration::ZERO);
        assert_eq!(recorder.adaptive_target(), Some(ms(100)));
        // A source idle for seconds while running is not starvation either.
        let now = steady(&mut recorder, &mut producer, now, 3);
        let now = late(&mut recorder, &mut producer, now + Duration::from_secs(5));
        assert_eq!(recorder.adaptive_target(), Some(ms(100)));
        // A sub-two-packet wobble is ordinary jitter.
        let now = steady(&mut recorder, &mut producer, now, 3);
        late(&mut recorder, &mut producer, now + ms(15));
        assert_eq!(recorder.adaptive_target(), Some(ms(100)));
        assert_eq!(recorder.adaptive.increases, 0);
    }

    #[test]
    fn adaptive_decreases_slowly_to_min_only_when_stable() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 400, 80);
        let start = Instant::now();
        let mut now = steady(&mut recorder, &mut producer, start, 1);
        let mut seen = vec![];
        for _ in 0..4 {
            now = steady(&mut recorder, &mut producer, now, 1002);
            seen.push(recorder.adaptive_target().unwrap());
        }
        assert_eq!(seen, [ms(70), ms(60), ms(60), ms(60)]);
        assert_eq!(recorder.adaptive.decreases, 2);
    }

    #[test]
    fn short_burst_below_sustain_is_neither_trimmed_nor_retargeted() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 400, 100);
        let start = Instant::now();
        recorder.trim_backlog(start);
        // Burst far above high (150 ms) that lasts 0.9 s, under the 1 s window.
        producer.write(&vec![1; 440 * 88]);
        assert_eq!(recorder.trim_backlog(start + ms(900)), None);
        assert_eq!(recorder.trim_events, 0);
        assert_eq!(recorder.adaptive_target(), Some(ms(100)));
        // It drains before the window closes: still no trim.
        recorder.ring.read_commit(440 * 88 - PACKET441);
        assert_eq!(recorder.trim_backlog(start + ms(1000)), None);
    }

    #[test]
    fn sustained_backlog_trims_to_the_current_adaptive_target() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 400, 100);
        let start = Instant::now();
        producer.write(&vec![1; 400 * 88]);
        recorder.trim_backlog(start);
        let report = recorder.trim_backlog(start + ms(1000)).unwrap();
        let readable = recorder.ring.stat().readable;
        // At most one packet above the target: trims are whole packets.
        assert!(recorder.samples_to_ms(readable) <= 110);
        assert_eq!(report.trimmed % PACKET441, 0);
    }

    #[test]
    fn late_reconfigure_clamps_learned_target_and_fixed_mode_is_unchanged() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 400, 100);
        let start = Instant::now();
        let now = steady(&mut recorder, &mut producer, start, 3);
        let now = late(&mut recorder, &mut producer, now + ms(100));
        assert_eq!(recorder.adaptive_target(), Some(ms(200)));
        // Same config: state is kept. Narrower bounds: clamp, reset window.
        recorder.trim_window = Some((now, 1));
        recorder.configure_backlog_trim(recorder.backlog_trim);
        assert!(recorder.trim_window.is_some());
        recorder.configure_backlog_trim(Some(BacklogTrim::with_adaptive(
            ms(100),
            crate::audio::AdaptiveBounds { min: ms(50), max: ms(120) },
        )));
        assert_eq!(recorder.adaptive_target(), Some(ms(120)));
        assert!(recorder.trim_window.is_none());
        // Fixed and disabled modes carry no adaptive state or ramp.
        recorder.configure_backlog_trim(Some(BacklogTrim::with_target(ms(100))));
        assert_eq!(recorder.adaptive_target(), None);
        recorder.discard_paused_queued_audio(true);
        assert!(!recorder.ramp_pending);
        recorder.configure_backlog_trim(None);
        assert_eq!(recorder.adaptive_target(), None);
        assert_eq!(recorder.trim_backlog(now + ms(5000)), None);
    }

    #[test]
    fn first_fresh_packet_after_discard_ramps_and_never_replays_stale_pcm() {
        let (mut recorder, mut producer) = adaptive_recorder(60, 400, 100);
        producer.write(&vec![7000; 4 * PACKET441]);
        recorder.discard_paused_queued_audio(true);
        assert_eq!(recorder.ring.stat().readable, 0);
        assert!(recorder.ramp_pending);
        recorder.finish_pause_discard();
        producer.write(&vec![1000; PACKET441]);
        recorder.encode_all().unwrap();
        // 5 ms at 44.1 kHz is 220 frames, inside the first packet only.
        let ramp = &recorder.pcm_scratch;
        assert_eq!(ramp[0], 0);
        assert!(ramp.iter().all(|&sample| sample <= 1000 && sample >= 0));
        assert!(ramp[..2 * 220].windows(2).all(|pair| pair[1] >= pair[0]));
        assert_eq!(ramp[0], ramp[1], "stereo channels share one weight");
        assert_eq!(ramp[2 * 220], 1000);
        assert!(!recorder.ramp_pending);
    }

    #[test]
    fn fade_in_handles_f32_and_bounds_to_the_packet() {
        let mut samples = vec![1.0f32; 8];
        fade_in(&mut samples, 2, 2);
        assert_eq!(samples, [0.0, 0.0, 0.5, 0.5, 1.0, 1.0, 1.0, 1.0]);
        let mut samples = vec![4i16; 4];
        fade_in(&mut samples, 2, 100);
        assert_eq!(samples, [0, 0, 2, 2]);
        let mut samples = vec![9i32; 4];
        fade_in(&mut samples, 2, 2);
        assert_eq!(samples, [9; 4]);
    }
}
