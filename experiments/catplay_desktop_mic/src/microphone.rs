use catplay_carplay::{
    audio::{AudioRecorder, AudioRecorderControl, AudioRecorderEvent, AudioStreamBasicDescription, RingProducer},
    rtsp_frame::{RtspError, RtspResult},
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, MutexGuard,
};

/// Explicit opt-in marker required by [`MicrophoneCapture::new`].
///
/// Consent is enforced by the receiver: it installs a microphone capture
/// factory only after explicit operator opt-in, and that factory creates this
/// marker. This type is not a runtime consent proof and constructing it does
/// not itself obtain or verify user consent.
#[derive(Debug, Clone, Copy)]
pub struct MicrophonePermission {
    _private: (),
}

impl MicrophonePermission {
    /// Creates the marker for a capture factory that is already gated by
    /// explicit receiver opt-in.
    pub fn grant_user_consent() -> Self {
        Self { _private: () }
    }
}

/// Selected capture device identity. `Default` uses the host default input device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum MicrophoneDevice {
    #[default]
    Default,
    /// Backend-specific stable or display name; backends may reject unknown names.
    Named(String),
}

/// PCM format spec used by converter seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Converter seam for resampler/format-normalization workers.
/// Implementations must be deterministic for a given input sequence, must not
/// allocate, and must write only into the provided output slice.
///
/// `source_format()` describes input accepted by `convert`.
/// `dest_format()` describes output produced by `convert` and must match the
/// negotiated AudioRecorder format when used in the capture pipeline.
pub trait PcmSampleConverter: Send {
    fn source_format(&self) -> PcmFormat;
    fn dest_format(&self) -> PcmFormat;
    /// Convert interleaved i16 samples. Returns (input_consumed, output_produced),
    /// both counted in samples (not frames).
    fn convert(&mut self, input: &[i16], output: &mut [i16]) -> (usize, usize);
    /// Upper bound for output samples produced from `input_samples` source samples.
    fn max_output_samples(&self, input_samples: usize) -> usize;
    /// Deterministic mapping for silence/underrun duration from source samples to
    /// destination samples. Used to preserve timeline duration across rate conversion.
    fn output_samples_for_input(&self, input_samples: usize) -> usize {
        let src = self.source_format();
        let dst = self.dest_format();
        let in_ch = src.channels.max(1) as usize;
        let out_ch = dst.channels.max(1) as usize;
        let in_frames = input_samples / in_ch;
        let out_frames = if src.sample_rate == 0 {
            in_frames as u64
        } else {
            ((in_frames as u64 * dst.sample_rate as u64) + src.sample_rate as u64 - 1)
                / src.sample_rate as u64
        };
        (out_frames as usize).saturating_mul(out_ch)
    }
    /// Reset internal state for a new generation/stream.
    fn reset(&mut self);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GatePhase { Paused, Starting, Running, Closed }

/// One gate per negotiated recorder. Data callbacks hold a nonblocking guard
/// across conversion and commit; lifecycle transitions wait for that guard
/// before resetting the converter or dropping the device. Never hold it across
/// driver play/pause/drop calls.
///
/// Startup/resume uses an explicit reservation so revocation during a driver
/// call cannot commit or transmit PCM after the lease is revoked. `Starting`
/// blocks PCM commits like `Paused`, but records that a driver call is in
/// progress and must be cleaned up before the gate is reused.
#[derive(Clone)]
pub struct CaptureGate {
    phase: Arc<Mutex<GatePhase>>,
    control: AudioRecorderControl,
    committed_boundary: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

pub struct CaptureGuard<'a> {
    _phase: MutexGuard<'a, GatePhase>,
    peak: &'a AtomicUsize,
}

impl CaptureGuard<'_> {
    pub(crate) fn publish_peak(&self, peak: u16) {
        self.peak.store(usize::from(peak.min(32768)), Ordering::Relaxed);
    }
}

impl CaptureGate {
    fn new(control: AudioRecorderControl) -> Self {
        Self {
            phase: Arc::new(Mutex::new(GatePhase::Paused)),
            control,
            committed_boundary: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Shared producer-commit watermark (ring write head). Updated by
    /// capture callbacks after commits; read at pause under the phase lock so
    /// fast pause/resume can discard exactly pre-pause audio.
    pub fn committed_boundary_handle(&self) -> Arc<AtomicUsize> {
        self.committed_boundary.clone()
    }

    fn lock(&self) -> MutexGuard<'_, GatePhase> {
        self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hold this guard for every PCM commit. Drop before calling fail().
    pub fn try_running(&self) -> Option<CaptureGuard<'_>> {
        let phase = self.phase.try_lock().ok()?;
        (*phase == GatePhase::Running && !self.control.is_failed()).then_some(CaptureGuard { _phase: phase, peak: &self.peak })
    }

    /// Reserve the gate before a driver start/resume call. While reserved,
    /// callbacks cannot commit PCM and revocation can cancel the startup.
    fn reserve_start(&self) -> bool {
        let mut phase = self.lock();
        if *phase != GatePhase::Paused || self.control.is_failed() {
            return false;
        }
        self.peak.store(0, Ordering::Relaxed);
        *phase = GatePhase::Starting;
        true
    }

    fn is_running(&self) -> bool {
        // Called only on the serialized recorder lifecycle path. Avoid
        // contending with the real-time capture gate on a duplicate Start.
        self.control.is_running()
    }

    /// Complete a previously reserved startup. Returns false if the startup was
    /// cancelled/revoked while the driver call was in progress.
    fn complete_start(&self) -> bool {
        let mut phase = self.lock();
        if *phase != GatePhase::Starting || self.control.is_failed() {
            return false;
        }
        *phase = GatePhase::Running;
        self.control.start();
        self.control.is_running()
    }

    /// Cancel a reserved startup that did not reach a running device.
    fn cancel_start(&self) {
        let mut phase = self.lock();
        if *phase == GatePhase::Starting {
            *phase = GatePhase::Paused;
        }
    }

    #[cfg_attr(not(feature = "cpal-capture"), allow(dead_code))]
    pub(crate) fn is_closed(&self) -> bool {
        matches!(*self.lock(), GatePhase::Closed)
    }

    #[allow(dead_code)]
    fn start(&self) -> bool {
        if !self.reserve_start() {
            return false;
        }
        self.complete_start()
    }

    fn pause(&self) {
        let mut phase = self.lock();
        if *phase != GatePhase::Closed {
            *phase = GatePhase::Paused;
            self.peak.store(0, Ordering::Relaxed);
            let boundary = self.committed_boundary.load(Ordering::Acquire);
            self.control.pause_at_boundary(boundary);
        }
    }

    fn close(&self) {
        let mut phase = self.lock();
        *phase = GatePhase::Closed;
        self.control.fail();
    }

    /// Terminal failure wakes the transport immediately, even with an empty ring.
    pub fn fail(&self) {
        let mut phase = self.lock();
        if *phase != GatePhase::Closed {
            *phase = GatePhase::Closed;
            self.control.fail();
        }
    }

    /// Driver callbacks cannot wait for the phase/control lock. The terminal
    /// flag fences new capture guards; an already authorized callback may
    /// finish. Transport wake performs cleanup.
    #[cfg_attr(not(feature = "cpal-capture"), allow(dead_code))]
    pub(crate) fn fail_from_callback(&self) { self.control.fail_from_callback(); }

    pub(crate) fn failed(&self) -> bool { self.control.is_failed() }
}

/// One-shot receiver-owned revocation handle. Revoking before initialization
/// prevents device startup; revoking after initialization terminates the RTP
/// recorder and closes its PCM gate synchronously.
#[derive(Default)]
pub struct MicrophoneLease {
    state: Mutex<LeaseState>,
}

#[derive(Default)]
struct LeaseState {
    revoked: bool,
    gate: Option<CaptureGate>,
}

impl MicrophoneLease {
    fn bind(&self, gate: CaptureGate) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.revoked || state.gate.is_some() { return false; }
        state.gate = Some(gate);
        true
    }

    /// Observe only the capture gate, not audio data or device identity.
    pub fn capture_status(&self) -> &'static str {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.revoked { "revoked" }
        else if let Some(gate) = &state.gate {
            if gate.failed() { "failed" }
            else if gate.is_running() { "running" }
            else { "idle" }
        } else { "negotiated" }
    }

    /// Latest callback peak in percent, available only during authorized capture.
    pub fn peak_percent(&self) -> Option<u8> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let gate = state.gate.as_ref()?;
        let peak = gate.peak.load(Ordering::Relaxed);
        (!state.revoked && gate.is_running() && !gate.failed())
            .then_some((peak * 100 / 32768) as u8)
    }

    pub fn revoke(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.revoked = true;
        if let Some(gate) = &state.gate { gate.fail(); }
    }
}

/// Capture source abstraction. Real device backends and synthetic tests implement
/// this. `start` is called only after a negotiated stream Start event.
pub trait MicrophoneSource: Send + 'static {
    fn start(
        &mut self,
        ring: RingProducer<i16>,
        format: AudioStreamBasicDescription,
        control: AudioRecorderControl,
        gate: CaptureGate,
    ) -> Result<(), CaptureError>;
    fn pause(&mut self);
    fn resume(&mut self);
    fn stop(&mut self);
}

#[derive(Debug, Clone)]
pub enum CaptureError {
    PermissionRequired,
    AlreadyInitialized,
    NotInitialized,
    DeviceUnavailable(String),
    FormatUnsupported(String),
    Backend(String),
    Disconnected,
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::PermissionRequired => write!(f, "explicit microphone permission required"),
            CaptureError::AlreadyInitialized => write!(f, "microphone recorder already initialized"),
            CaptureError::NotInitialized => write!(f, "microphone recorder not initialized"),
            CaptureError::DeviceUnavailable(s) => write!(f, "microphone device unavailable: {s}"),
            CaptureError::FormatUnsupported(s) => write!(f, "microphone format unsupported: {s}"),
            CaptureError::Backend(s) => write!(f, "microphone backend error: {s}"),
            CaptureError::Disconnected => write!(f, "microphone disconnected"),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<CaptureError> for RtspError {
    fn from(_: CaptureError) -> Self {
        RtspError::DisconnectNow
    }
}

/// Configuration for microphone capture.
#[derive(Clone)]
pub struct MicrophoneConfig {
    pub device: MicrophoneDevice,
    /// Optional preallocated converter/resampler seam.
    ///
    /// When `Some`, the converter's destination format must match the
    /// negotiated recorder format, and capture backends may validate and reset
    /// it when a stream starts. When `None`, a backend may still convert:
    /// `CpalMicrophoneSource` selects a device input format and installs its
    /// native converter when that format differs from the negotiated one.
    /// Sources that deliver the negotiated format directly need no converter.
    pub converter: Option<Arc<std::sync::Mutex<dyn PcmSampleConverter>>>,
}

impl std::fmt::Debug for MicrophoneConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicrophoneConfig")
            .field("device", &self.device)
            .field("converter", &self.converter.as_ref().map(|_| "<converter>"))
            .finish()
    }
}

impl Default for MicrophoneConfig {
    fn default() -> Self {
        Self {
            device: MicrophoneDevice::Default,
            converter: None,
        }
    }
}

/// A source handle for synthetic tests. It owns the ring producer after start
/// and can be asked to push frames deterministically.
pub struct SyntheticMicrophoneSource {
    state: Option<SyntheticStarted>,
}

struct SyntheticStarted {
    ring: RingProducer<i16>,
    control: AudioRecorderControl,
    gate: CaptureGate,
    channels: usize,
    handoff: CaptureHandoff,
}

impl SyntheticMicrophoneSource {
    pub fn new() -> Self {
        Self { state: None }
    }

    pub fn is_started(&self) -> bool {
        self.state.is_some()
    }

    pub fn set_error(&mut self) {
        if let Some(state) = &self.state { state.gate.fail(); }
    }

    /// Push interleaved i16 samples. Writes only when running and generation matches.
    /// Returns samples written into the ring.
    pub fn push(&mut self, samples: &[i16]) -> usize {
        let Some(state) = self.state.as_mut() else {
            return 0;
        };
        let Some(guard) = state.gate.try_running() else { return 0; };
        let complete_samples = samples.len() / state.channels * state.channels;
        guard.publish_peak(samples[..complete_samples].iter().map(|s| s.unsigned_abs()).max().unwrap_or(0));
        let before = state.ring.stat().written;
        let n = state.handoff.push(&mut state.ring, samples, state.channels);
        let stat = state.ring.stat();
        state
            .gate
            .committed_boundary_handle()
            .store(stat.written, Ordering::Release);
        if stat.written != before {
            state.control.added_data_to_ring();
        }
        n
    }

    /// Push silence for `frames` frames, used for underrun handling.
    pub fn push_silence(&mut self, frames: usize) -> usize {
        let Some(state) = self.state.as_mut() else {
            return 0;
        };
        let Some(guard) = state.gate.try_running() else { return 0; };
        guard.publish_peak(0);
        let samples = frames.saturating_mul(state.channels);
        let before = state.ring.stat().written;
        let n = state.handoff.push_silence(&mut state.ring, samples, state.channels);
        let stat = state.ring.stat();
        state
            .gate
            .committed_boundary_handle()
            .store(stat.written, Ordering::Release);
        if stat.written != before {
            state.control.added_data_to_ring();
        }
        n
    }
}

impl Default for SyntheticMicrophoneSource {
    fn default() -> Self {
        Self::new()
    }
}

impl MicrophoneSource for SyntheticMicrophoneSource {
    fn start(
        &mut self,
        ring: RingProducer<i16>,
        format: AudioStreamBasicDescription,
        control: AudioRecorderControl,
        gate: CaptureGate,
    ) -> Result<(), CaptureError> {
        let channels = format.channels_per_frame.max(1) as usize;
        self.state = Some(SyntheticStarted {
            ring,
            control,
            gate,
            channels,
            handoff: CaptureHandoff::default(),
        });
        Ok(())
    }

    fn pause(&mut self) {}

    fn resume(&mut self) {}

    fn stop(&mut self) {
        self.state = None;
    }
}

/// Backend-neutral microphone capture implementing `AudioRecorder<i16>`.
/// The actual device/source is injected; this keeps protocol behavior testable
/// and avoids live device access in tests.
pub struct MicrophoneCapture<S: MicrophoneSource> {
    _permission: MicrophonePermission,
    lease: Option<Arc<MicrophoneLease>>,
    _config: MicrophoneConfig,
    source: S,
    init: Option<InitState>,
    gate: Option<CaptureGate>,
    started: bool,
    failed: bool,
}

struct InitState {
    ring: RingProducer<i16>,
    format: AudioStreamBasicDescription,
    control: AudioRecorderControl,
}

impl<S: MicrophoneSource> std::fmt::Debug for MicrophoneCapture<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicrophoneCapture")
            .field("started", &self.started)
            .field("failed", &self.failed)
            .finish()
    }
}

impl<S: MicrophoneSource> MicrophoneCapture<S> {
    pub fn new(permission: MicrophonePermission, config: MicrophoneConfig, source: S) -> Self {
        Self {
            _permission: permission,
            lease: None,
            _config: config,
            source,
            init: None,
            gate: None,
            started: false,
            failed: false,
        }
    }

    /// Tie this recorder to a single receiver ownership period.
    pub fn with_lease(mut self, lease: Arc<MicrophoneLease>) -> Self {
        self.lease = Some(lease);
        self
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    fn invalidate(&mut self) {
        if let Some(gate) = self.gate.take() { gate.close(); }
        self.started = false;
        self.source.stop();
        self.init = None;
    }

}

impl<S: MicrophoneSource> AudioRecorder for MicrophoneCapture<S> {
    type Sample = i16;

    fn init(
        &mut self,
        ring: RingProducer<Self::Sample>,
        format: AudioStreamBasicDescription,
        control: AudioRecorderControl,
    ) -> RtspResult<()> {
        eprintln!("MIC_INIT rate={} channels={} bits={}", format.sample_rate, format.channels_per_frame, format.bits_per_channel);
        if self.init.is_some() || self.started {
            return Err(RtspError::DisconnectNow);
        }
        // The ring carries i16 PCM and the receiver already rejects other
        // microphone formats before creating this recorder; restate the
        // 16-bit precondition at the handoff boundary.
        if format.channels_per_frame == 0 || format.sample_rate == 0 || format.bits_per_channel != 16 {
            return Err(RtspError::DisconnectNow);
        }
        let gate = CaptureGate::new(control.clone());
        if self.lease.as_ref().is_some_and(|lease| !lease.bind(gate.clone())) {
            return Err(RtspError::Closed);
        }
        self.gate = Some(gate);
        self.failed = false;
        control.set_discard_queued_on_pause(true);
        if let Some(conv) = self._config.converter.as_ref() {
            let mut conv = conv.lock().map_err(|_| RtspError::DisconnectNow)?;
            conv.reset();
        }
        self.init = Some(InitState { ring, format, control });
        Ok(())
    }

    fn on_event(&mut self, event: AudioRecorderEvent) {
        if self.gate.as_ref().is_some_and(CaptureGate::failed) {
            if !self.failed { eprintln!("MIC_EVENT capture_gate_failed"); }
            self.failed = true;
            self.invalidate();
            return;
        }
        match event {
            AudioRecorderEvent::Start => {
                if self.failed { return; }
                let Some(gate) = self.gate.clone() else { return; };
                if self.started {
                    if gate.is_running() { return; }
                    if !gate.reserve_start() {
                        self.failed = true;
                        self.invalidate();
                        return;
                    }
                    self.source.resume();
                    if !gate.complete_start() {
                        self.source.stop();
                        self.failed = true;
                        self.invalidate();
                    }
                    return;
                }
                if !gate.reserve_start() {
                    self.failed = true;
                    self.invalidate();
                    return;
                }
                let Some(init) = self.init.take() else {
                    gate.cancel_start();
                    return;
                };
                eprintln!("MIC_START requested rate={} channels={}", init.format.sample_rate, init.format.channels_per_frame);
                match self.source.start(init.ring, init.format, init.control, gate.clone()) {
                    Ok(()) => {
                        if gate.complete_start() {
                            self.started = true;
                            eprintln!("MIC_START result=running");
                        } else {
                            eprintln!("MIC_START result=revoked");
                            self.source.stop();
                            self.failed = true;
                            self.invalidate();
                        }
                    }
                    Err(e) => {
                        let category = match e {
                            CaptureError::PermissionRequired => "permission",
                            CaptureError::AlreadyInitialized => "already_initialized",
                            CaptureError::NotInitialized => "not_initialized",
                            CaptureError::DeviceUnavailable(_) => "device_unavailable",
                            CaptureError::FormatUnsupported(_) => "format_unsupported",
                            CaptureError::Backend(_) => "backend_error",
                            CaptureError::Disconnected => "disconnected",
                        };
                        eprintln!("MIC_START result=failed category={category}");
                        gate.fail();
                        self.failed = true;
                        self.invalidate();
                    }
                }
            }
            AudioRecorderEvent::Pause => {
                eprintln!("MIC_EVENT pause");
                let Some(gate) = &self.gate else { return; };
                gate.pause();
                self.source.pause();
                if let Some(conv) = self._config.converter.as_ref() {
                    match conv.lock() {
                        Ok(mut conv) => conv.reset(),
                        Err(_) => gate.fail(),
                    }
                }
            }
            AudioRecorderEvent::Stop => {
                eprintln!("MIC_EVENT stop");
                self.invalidate();
            }
            AudioRecorderEvent::DrainedDataFromRing => {}
        }
    }

}

impl<S: MicrophoneSource> Drop for MicrophoneCapture<S> {
    fn drop(&mut self) {
        self.invalidate();
    }
}

/// Write interleaved i16 samples into a ring. Bounded and frame-aligned.
/// Uses writable_slice+write_commit to avoid committing unaligned partial writes.
/// Respects ring free space to avoid overwriting unread data.
/// Returns samples written.
pub fn write_samples_to_ring(ring: &mut RingProducer<i16>, samples: &[i16], channels: usize) -> usize {
    if samples.is_empty() || channels == 0 {
        return 0;
    }
    let aligned = (samples.len() / channels) * channels;
    if aligned == 0 {
        return 0;
    }
    let cap = ring.capacity();
    let readable = ring.stat().readable.min(cap);
    let free = cap.saturating_sub(readable);
    let writable = (free.min(aligned) / channels) * channels;
    if writable == 0 {
        return 0;
    }
    let dst = ring.writable_slice();
    dst[..writable].copy_from_slice(&samples[..writable]);
    ring.write_commit(writable);
    writable
}

/// Write silence samples into a ring. Bounded and frame-aligned to `channels`.
/// Respects ring free space to avoid overwriting unread data.
/// Returns samples written.
pub fn write_silence_to_ring(ring: &mut RingProducer<i16>, samples: usize, channels: usize) -> usize {
    if samples == 0 || channels == 0 {
        return 0;
    }
    let cap = ring.capacity();
    let readable = ring.stat().readable.min(cap);
    let free = cap.saturating_sub(readable);
    let aligned = (samples.min(free) / channels) * channels;
    if aligned == 0 {
        return 0;
    }
    let dst = ring.writable_slice();
    dst[..aligned].fill(0);
    ring.write_commit(aligned);
    aligned
}

/// Producer-owned deferred loss accounting. Do not overwrite unread PCM or
/// publish gap bitmap changes into occupied ring slots. If the ring is full,
/// carry missing destination samples as debt and publish bounded gaps before
/// accepting any later PCM. Debt survives pause (it represents missing active
/// capture time, not stale audio). A new stream gets a new handoff.
///
/// Gap and PCM losses share one ordered queue: every [`Self::push`] and
/// [`Self::record_gap`] first publishes as much pending gap as the ring has
/// free frames, and PCM is written only when no gap debt remains. A full ring
/// therefore delays both without dropping, reordering, or overwriting either.
#[derive(Default)]
pub(crate) struct CaptureHandoff {
    pending_gap: usize,
}

impl CaptureHandoff {
    pub(crate) fn push(&mut self, ring: &mut RingProducer<i16>, samples: &[i16], channels: usize) -> usize {
        self.push_inner(ring, samples.len(), channels, |ring| write_samples_to_ring(ring, samples, channels))
    }

    fn push_silence(&mut self, ring: &mut RingProducer<i16>, samples: usize, channels: usize) -> usize {
        self.push_inner(ring, samples, channels, |ring| write_silence_to_ring(ring, samples, channels))
    }

    /// Record missing capture samples as deferred timeline debt. The gap is
    /// published immediately when ring space is available; otherwise it remains
    /// pending and is published before the next PCM commit. No unread PCM is
    /// overwritten.
    #[cfg_attr(not(any(test, feature = "cpal-capture")), allow(dead_code))]
    pub(crate) fn record_gap(&mut self, ring: &mut RingProducer<i16>, samples: usize, channels: usize) -> usize {
        if channels == 0 {
            return 0;
        }
        let aligned = (samples / channels) * channels;
        self.pending_gap = self.pending_gap.saturating_add(aligned);
        let stat = ring.stat();
        let available = stat.capacity.saturating_sub(stat.readable);
        let gap = self.pending_gap.min(available) / channels * channels;
        if gap != 0 {
            ring.advance_timeline(gap);
            self.pending_gap -= gap;
        }
        gap
    }

    fn push_inner(
        &mut self,
        ring: &mut RingProducer<i16>,
        samples: usize,
        channels: usize,
        write: impl FnOnce(&mut RingProducer<i16>) -> usize,
    ) -> usize {
        if channels == 0 { return 0; }
        let samples = samples / channels * channels;
        let stat = ring.stat();
        let available = stat.capacity.saturating_sub(stat.readable);
        let gap = self.pending_gap.min(available) / channels * channels;
        if gap != 0 {
            ring.advance_timeline(gap);
            self.pending_gap -= gap;
        }
        let written = if self.pending_gap == 0 { write(ring) } else { 0 };
        // Saturate on theoretical usize exhaustion without losing frame alignment.
        self.pending_gap = self.pending_gap.saturating_add(samples - written) / channels * channels;
        written
    }
}

/// Type alias for backend convenience.
pub type MicrophoneBackend = Box<dyn MicrophoneSource>;

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::audio::RingBuffer;

    fn format(channels: u8, rate: u32) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(rate, 16, 16, channels, false)
    }

    #[test]
    fn record_gap_publishes_stall_loss_before_next_pcm() {
        let (mut producer, mut consumer) = RingBuffer::spsc(64);
        let mut handoff = CaptureHandoff::default();
        assert_eq!(handoff.push(&mut producer, &[1, 2, 3, 4], 2), 4);
        let published = handoff.record_gap(&mut producer, 6, 2);
        assert_eq!(published, 6);
        assert_eq!(handoff.push(&mut producer, &[7, 8], 2), 2);
        let mut out = [0i16; 12];
        let report = consumer.read(&mut out).unwrap_err();
        assert_eq!(report.gaps, 6);
        assert_eq!(out, [1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 7, 8]);
    }

    #[test]
    fn full_ring_gap_debt_never_overwrites_unread_pcm() {
        let (mut producer, mut consumer) = RingBuffer::spsc(16);
        let cap = producer.capacity();
        let mut handoff = CaptureHandoff::default();

        let pcm: Vec<i16> = (0..cap).map(|i| i as i16).collect();
        assert_eq!(handoff.push(&mut producer, &pcm, 2), cap);

        // No free space: the stall gap is deferred, not written over unread PCM.
        assert_eq!(handoff.record_gap(&mut producer, 6, 2), 0);
        assert_eq!(handoff.pending_gap, 6);
        assert_eq!(producer.stat().written, cap);

        // Unread PCM is intact; nothing was published into occupied slots.
        let mut original = vec![0i16; cap];
        consumer.read(&mut original).unwrap();
        assert_eq!(original, pcm);

        // The next PCM commit publishes the gap first.
        assert_eq!(handoff.push(&mut producer, &[101, 102], 2), 2);
        assert_eq!(handoff.pending_gap, 0);

        let mut after = [0i16; 8];
        let report = consumer.read(&mut after).unwrap_err();
        assert_eq!(report.gaps, 6);
        assert_eq!(after, [0, 0, 0, 0, 0, 0, 101, 102]);
    }

    #[test]
    fn oversized_gap_debt_drains_before_pcm() {
        let (mut producer, mut consumer) = RingBuffer::spsc(16);
        let cap = producer.capacity();
        let mut handoff = CaptureHandoff::default();
        assert_eq!(handoff.push(&mut producer, &vec![9; cap], 2), cap);

        // More gap than the ring can hold: record_gap publishes nothing and
        // keeps the whole amount as debt.
        let debt = cap + 4;
        assert_eq!(handoff.record_gap(&mut producer, debt, 2), 0);
        assert_eq!(handoff.pending_gap, debt);

        let mut original = vec![0i16; cap];
        consumer.read(&mut original).unwrap();
        assert!(original.iter().all(|&s| s == 9));

        // PCM offered while debt exceeds free space is not interleaved: it is
        // dropped into the debt (represented as missing timeline) instead.
        assert_eq!(handoff.push(&mut producer, &[7, 7], 2), 0);
        assert_eq!(handoff.pending_gap, 6);

        let mut gap_only = vec![0i16; cap];
        let report = consumer.read(&mut gap_only).unwrap_err();
        assert_eq!(report.gaps, cap);
        assert!(gap_only.iter().all(|&s| s == 0));

        // Once the remaining debt fits, it is published before the next PCM.
        assert_eq!(handoff.push(&mut producer, &[8, 8], 2), 2);
        let mut after = [0i16; 8];
        let report = consumer.read(&mut after).unwrap_err();
        assert_eq!(report.gaps, 6);
        assert_eq!(after, [0, 0, 0, 0, 0, 0, 8, 8]);
    }

    #[test]
    fn init_requires_16_bit_pcm_and_reject_does_not_bind_lease() {
        let lease = Arc::new(MicrophoneLease::default());
        let (producer, _consumer) = RingBuffer::spsc(64);
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        )
        .with_lease(lease.clone());
        let control = AudioRecorderControl::default();
        let wide = AudioStreamBasicDescription::fill_pcm(48_000, 24, 32, 1, false);
        assert!(rec.init(producer, wide, control.clone()).is_err());
        assert_eq!(lease.capture_status(), "negotiated");
        assert!(!control.is_running());

        // A rejected init does not poison the recorder for a negotiated format.
        let (producer, _consumer) = RingBuffer::spsc(64);
        rec.init(producer, format(1, 48_000), control.clone()).unwrap();
        rec.on_event(AudioRecorderEvent::Start);
        assert!(control.is_running());
        assert_eq!(lease.capture_status(), "running");
    }

    #[test]
    fn overflow_debt_preserves_pcm_and_lost_sample_timeline() {
        let (mut producer, mut consumer) = RingBuffer::spsc(64);
        let cap = producer.capacity();
        let mut handoff = CaptureHandoff::default();
        assert_eq!(handoff.push(&mut producer, &vec![5; cap], 2), cap);
        assert_eq!(handoff.push(&mut producer, &[1, 2, 3, 4], 2), 0);
        assert_eq!(producer.stat().written, cap);
        let mut original = vec![0; cap];
        consumer.read(&mut original).unwrap();
        assert!(original.iter().all(|&x| x == 5));
        assert_eq!(handoff.push(&mut producer, &[7, 8], 2), 2);
        assert_eq!(producer.stat().written, cap + 6);
        let mut result = [0; 6];
        let report = consumer.read(&mut result).unwrap_err();
        assert_eq!(report.gaps, 4);
        assert_eq!(result, [0, 0, 0, 0, 7, 8]);
        assert_eq!(handoff.pending_gap, 0);
    }

    #[test]
    fn permission_is_explicit_opt_in() {
        let _p = MicrophonePermission::grant_user_consent();
    }

    #[test]
    fn no_capture_before_negotiated_start() {
        let (producer, mut consumer) = RingBuffer::spsc(256);
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        );
        let control = AudioRecorderControl::default();
        rec.init(producer, format(2, 48_000), control.clone()).unwrap();
        // No Start event yet - pushing through source should not be possible because source not started.
        assert!(!rec.source().is_started());
        assert!(!control.is_running());
        // Ring should be empty/unreadable before start.
        assert_eq!(consumer.stat().readable, 0);
        // Start after init moves ring to source.
        rec.on_event(AudioRecorderEvent::Start);
        assert!(rec.source().is_started());
        assert!(control.is_running());
        let wrote = rec.source_mut().push(&[10, 11, 12, 13]);
        assert_eq!(wrote, 4);
        let mut got = [0i16; 4];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [10, 11, 12, 13]);
    }

    #[test]
    fn stop_invalidates_old_capture_before_reinit() {
        let (producer, mut consumer) = RingBuffer::spsc(256);
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        );
        let control = AudioRecorderControl::default();
        rec.init(producer, format(1, 16_000), control).unwrap();
        rec.on_event(AudioRecorderEvent::Start);
        assert_eq!(rec.source_mut().push(&[1, 2, 3]), 3);
        rec.on_event(AudioRecorderEvent::Stop);
        // Stop invalidates the old source/gate before a fresh ring is attached.
        assert!(!rec.source().is_started());
        assert_eq!(rec.source_mut().push(&[9, 9]), 0);
        let mut got = [0i16; 3];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [1, 2, 3]);
        // Re-init creates a fresh source/ring ownership period.
        let (producer2, mut consumer2) = RingBuffer::spsc(64);
        let control2 = AudioRecorderControl::default();
        rec.init(producer2, format(1, 16_000), control2).unwrap();
        rec.on_event(AudioRecorderEvent::Start);
        rec.source_mut().push(&[7, 8]);
        let mut got2 = [0i16; 2];
        let _ = consumer2.read(&mut got2);
        assert_eq!(got2, [7, 8]);
    }

    #[test]
    fn stale_generation_push_is_ignored() {
        let (producer, mut consumer) = RingBuffer::spsc(128);
        let mut src = SyntheticMicrophoneSource::new();
        let control = AudioRecorderControl::default();
        let gate = CaptureGate::new(control.clone());
        src.start(producer, format(1, 48_000), control, gate.clone()).unwrap();
        assert!(gate.start());
        assert_eq!(src.push(&[1, 2]), 2);
        gate.pause();
        assert_eq!(src.push(&[3, 4]), 0);
        gate.close();
        assert!(!gate.start());
        assert_eq!(src.push(&[5, 6]), 0);
        let mut got = [0i16; 4];
        let _ = consumer.read(&mut got);
        assert_eq!(&got[..2], &[1, 2]);
        assert_eq!(&got[2..], &[0, 0]);
    }

    #[test]
    fn peak_is_fenced_by_recorder_lifecycle() {
        let lease = Arc::new(MicrophoneLease::default());
        let (producer, _consumer) = RingBuffer::spsc(128);
        let mut recorder = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        ).with_lease(lease.clone());
        recorder.init(producer, format(1, 24_000), AudioRecorderControl::default()).unwrap();
        assert_eq!(lease.peak_percent(), None);
        assert_eq!(recorder.source_mut().push(&[i16::MIN]), 0);

        recorder.on_event(AudioRecorderEvent::Start);
        assert_eq!(lease.peak_percent(), Some(0));
        recorder.source_mut().push(&[16_384, -24_576]);
        assert_eq!(lease.peak_percent(), Some(75));
        recorder.on_event(AudioRecorderEvent::Pause);
        assert_eq!(lease.peak_percent(), None);
        recorder.on_event(AudioRecorderEvent::Start);
        assert_eq!(lease.peak_percent(), Some(0));
        recorder.source_mut().push(&[i16::MIN]);
        assert_eq!(lease.peak_percent(), Some(100));

        let gate = lease.state.lock().unwrap().gate.clone().unwrap();
        gate.fail_from_callback();
        assert_eq!(lease.peak_percent(), None);
        assert_eq!(recorder.source_mut().push(&[16_384]), 0);
        lease.revoke();
        assert_eq!(lease.peak_percent(), None);
        assert_eq!(MicrophoneLease::default().peak_percent(), None);
    }

    #[test]
    fn silence_on_underrun_writes_bounded_silence() {
        let (producer, mut consumer) = RingBuffer::spsc(128);
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        );
        let control = AudioRecorderControl::default();
        rec.init(producer, format(2, 48_000), control).unwrap();
        rec.on_event(AudioRecorderEvent::Start);
        let wrote = rec.source_mut().push_silence(4); // 4 frames * 2 channels
        assert_eq!(wrote, 8);
        let mut got = [1i16; 8];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [0i16; 8]);
    }

    #[test]
    fn bounded_handoff_does_not_overwrite_when_full() {
        let (mut producer, mut consumer) = RingBuffer::spsc(4);
        // Unix may round the requested ring size up to a page boundary.
        let capacity = producer.capacity();
        let prefix = vec![42i16; capacity - 2];
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        );
        let control = AudioRecorderControl::default();
        rec.init(producer, format(1, 16_000), control).unwrap();
        rec.on_event(AudioRecorderEvent::Start);
        assert_eq!(rec.source_mut().push(&prefix), capacity - 2);
        assert_eq!(rec.source_mut().push(&[1, 2, 3, 4, 5, 6]), 2);
        assert_eq!(rec.source_mut().push(&[99]), 0);
        let mut got = vec![0i16; capacity];
        consumer.read(&mut got).unwrap();
        assert_eq!(&got[..capacity - 2], &prefix);
        assert_eq!(&got[capacity - 2..], &[1, 2]);
        assert_eq!(rec.source_mut().push(&[7, 8]), 2);
        // The five rejected samples are now represented as a gap rather
        // than silently compressing the capture timeline.
        let mut after = [0; 7];
        let report = consumer.read(&mut after).unwrap_err();
        assert_eq!(report.gaps, 5);
        assert_eq!(after, [0, 0, 0, 0, 0, 7, 8]);
    }

    #[test]
    fn partial_write_commits_only_frame_aligned_samples() {
        let (mut producer, mut consumer) = RingBuffer::spsc(4);
        let capacity = producer.capacity();
        let prefix = vec![42i16; capacity - 2];
        assert_eq!(write_samples_to_ring(&mut producer, &prefix, 2), prefix.len());
        assert_eq!(write_samples_to_ring(&mut producer, &[1, 2, 3, 4, 5, 6], 2), 2);
        assert_eq!(write_samples_to_ring(&mut producer, &[99, 99], 2), 0);
        let mut got = vec![0i16; capacity];
        consumer.read(&mut got).unwrap();
        assert_eq!(&got[..capacity - 2], &prefix);
        assert_eq!(&got[capacity - 2..], &[1, 2]);
    }

    #[test]
    fn non_power_of_two_frames_and_silence_respect_free_space() {
        let (mut producer, mut consumer) = RingBuffer::spsc(8);
        let capacity = producer.capacity();
        let whole = capacity / 3 * 3;
        let prefix = vec![17i16; whole - 3];
        assert_eq!(write_samples_to_ring(&mut producer, &prefix, 3), prefix.len());
        assert_eq!(write_silence_to_ring(&mut producer, 7, 3), 3);
        assert_eq!(write_samples_to_ring(&mut producer, &[9, 9, 9], 3), 0);
        assert_eq!(write_silence_to_ring(&mut producer, 3, 3), 0);
        let mut got = vec![1i16; whole];
        consumer.read(&mut got).unwrap();
        assert_eq!(&got[..whole - 3], &prefix);
        assert_eq!(&got[whole - 3..], &[0, 0, 0]);
        assert_eq!(write_samples_to_ring(&mut producer, &[3, 4, 5, 6, 7], 3), 3);
        let mut after = [0; 3];
        consumer.read(&mut after).unwrap();
        assert_eq!(after, [3, 4, 5]);
    }

    #[test]
    fn pause_and_resume_gate_capture() {
        let (producer, mut consumer) = RingBuffer::spsc(128);
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        );
        let control = AudioRecorderControl::default();
        rec.init(producer, format(1, 48_000), control).unwrap();
        rec.on_event(AudioRecorderEvent::Start);
        assert_eq!(rec.source_mut().push(&[1, 2]), 2);
        rec.on_event(AudioRecorderEvent::Pause);
        assert_eq!(rec.source_mut().push(&[3, 4]), 0);
        rec.on_event(AudioRecorderEvent::Start); // resume/start again
        assert_eq!(rec.source_mut().push(&[5, 6]), 2);
        let mut got = [0i16; 4];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [1, 2, 5, 6]);
    }

    #[test]
    fn late_old_failure_cannot_pause_replacement() {
        let old_control = AudioRecorderControl::default();
        let old_gate = CaptureGate::new(old_control.clone());
        assert!(old_gate.start());
        old_gate.close();
        let new_control = AudioRecorderControl::default();
        let new_gate = CaptureGate::new(new_control.clone());
        assert!(new_gate.start());
        old_gate.fail();
        assert!(new_control.is_running());
        assert!(new_gate.try_running().is_some());
    }

    #[test]
    fn failure_before_start_cannot_revive_capture() {
        let control = AudioRecorderControl::default();
        let gate = CaptureGate::new(control.clone());
        gate.fail();
        assert!(!gate.start());
        assert!(!control.is_running());
        assert!(gate.try_running().is_none());
    }

    #[test]
    fn lease_revocation_before_and_after_init() {
        for before in [true, false] {
            let lease = Arc::new(MicrophoneLease::default());
            let (producer, _) = RingBuffer::spsc(32);
            let control = AudioRecorderControl::default();
            let mut rec = MicrophoneCapture::new(
                MicrophonePermission::grant_user_consent(),
                MicrophoneConfig::default(),
                SyntheticMicrophoneSource::new(),
            ).with_lease(lease.clone());
            if before { lease.revoke(); }
            let result = rec.init(producer, format(1, 16000), control.clone());
            if before { assert!(result.is_err()); } else {
                result.unwrap();
                rec.on_event(AudioRecorderEvent::Start);
                assert!(control.is_running());
                lease.revoke();
                assert!(control.is_failed());
                assert_eq!(rec.source_mut().push(&[9]), 0);
            }
            rec.on_event(AudioRecorderEvent::Start);
            assert!(!control.is_running());
            assert!(!rec.source().is_started());
        }
    }

    #[test]
    fn async_backend_error_invalidates_capture_and_pauses_control() {
        let (producer, mut consumer) = RingBuffer::spsc(128);
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            SyntheticMicrophoneSource::new(),
        );
        let control = AudioRecorderControl::default();
        rec.init(producer, format(1, 48_000), control.clone()).unwrap();
        rec.on_event(AudioRecorderEvent::Start);
        assert!(control.is_running());
        rec.source_mut().set_error();
        assert!(!control.is_running());
        assert!(control.is_failed());
        // The awakened transport stops the recorder; this event also observes failure.
        rec.on_event(AudioRecorderEvent::DrainedDataFromRing);
        assert!(!control.is_running());
        assert!(!rec.source().is_started());
        // Further Start should not resume dead stream.
        rec.on_event(AudioRecorderEvent::Start);
        assert!(!control.is_running());
        let mut got = [0i16; 4];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [0, 0, 0, 0]);
    }

    #[derive(Clone)]
    struct BarrierMicrophoneSource {
        start_barrier: Arc<std::sync::Barrier>,
        resume_barrier: Arc<std::sync::Barrier>,
        stop_count: Arc<std::sync::atomic::AtomicUsize>,
        state: Arc<Mutex<Option<SyntheticStarted>>>,
    }

    impl BarrierMicrophoneSource {
        fn new(start_barrier: Arc<std::sync::Barrier>, resume_barrier: Arc<std::sync::Barrier>) -> Self {
            Self {
                start_barrier,
                resume_barrier,
                stop_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                state: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl MicrophoneSource for BarrierMicrophoneSource {
        fn start(
            &mut self,
            ring: RingProducer<i16>,
            format: AudioStreamBasicDescription,
            control: AudioRecorderControl,
            gate: CaptureGate,
        ) -> Result<(), CaptureError> {
            self.start_barrier.wait();
            self.start_barrier.wait();
            let channels = format.channels_per_frame.max(1) as usize;
            *self.state.lock().unwrap() = Some(SyntheticStarted { ring, control, gate, channels, handoff: CaptureHandoff::default() });
            Ok(())
        }

        fn pause(&mut self) {}

        fn resume(&mut self) {
            self.resume_barrier.wait();
            self.resume_barrier.wait();
        }

        fn stop(&mut self) {
            self.stop_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self.state.lock().unwrap() = None;
        }
    }

    #[test]
    fn revoke_during_driver_startup_prevents_capture_and_cleans_up() {
        let start_barrier = Arc::new(std::sync::Barrier::new(2));
        let resume_barrier = Arc::new(std::sync::Barrier::new(2));
        let source = BarrierMicrophoneSource::new(start_barrier.clone(), resume_barrier);
        let stop_count = source.stop_count.clone();
        let lease = Arc::new(MicrophoneLease::default());
        let (producer, mut consumer) = RingBuffer::spsc(64);
        let control = AudioRecorderControl::default();
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            source,
        )
        .with_lease(lease.clone());
        rec.init(producer, format(1, 16_000), control.clone()).unwrap();

        let handle = std::thread::spawn(move || {
            rec.on_event(AudioRecorderEvent::Start);
            rec
        });

        start_barrier.wait();
        lease.revoke();
        assert!(control.is_failed());
        start_barrier.wait();

        let mut rec = handle.join().unwrap();
        assert!(control.is_failed());
        assert!(!control.is_running());
        assert!(stop_count.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        rec.on_event(AudioRecorderEvent::Start);
        assert!(!control.is_running());
        let mut got = [7i16; 3];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [0, 0, 0]);
    }

    #[test]
    fn revoke_during_driver_resume_prevents_capture_and_cleans_up() {
        let start_barrier = Arc::new(std::sync::Barrier::new(2));
        let resume_barrier = Arc::new(std::sync::Barrier::new(2));
        let source = BarrierMicrophoneSource::new(start_barrier.clone(), resume_barrier.clone());
        let stop_count = source.stop_count.clone();
        let lease = Arc::new(MicrophoneLease::default());
        let (producer, mut consumer) = RingBuffer::spsc(64);
        let control = AudioRecorderControl::default();
        let mut rec = MicrophoneCapture::new(
            MicrophonePermission::grant_user_consent(),
            MicrophoneConfig::default(),
            source,
        )
        .with_lease(lease.clone());
        rec.init(producer, format(1, 16_000), control.clone()).unwrap();

        // Complete initial start; source.start waits on barriers we release immediately.
        let handle = std::thread::spawn(move || {
            rec.on_event(AudioRecorderEvent::Start);
            rec
        });
        start_barrier.wait();
        start_barrier.wait();
        let mut rec = handle.join().unwrap();
        assert!(control.is_running());

        rec.on_event(AudioRecorderEvent::Pause);
        assert!(!control.is_running());

        let handle = std::thread::spawn(move || {
            rec.on_event(AudioRecorderEvent::Start); // resume path
            rec
        });
        resume_barrier.wait();
        lease.revoke();
        assert!(control.is_failed());
        resume_barrier.wait();

        let mut rec = handle.join().unwrap();
        assert!(control.is_failed());
        assert!(!control.is_running());
        assert!(stop_count.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        rec.on_event(AudioRecorderEvent::Start);
        let mut got = [7i16; 3];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [0, 0, 0]);
    }
}
