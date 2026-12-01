use catplay_carplay::{
    audio::{AudioRecorder, AudioRecorderControl, AudioRecorderEvent, AudioStreamBasicDescription, RingProducer},
    rtsp_frame::{RtspError, RtspResult},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

/// Explicit opt-in token. Microphone capture must never start without one.
/// This type is intentionally not constructible from arbitrary external code
/// except through [`MicrophonePermission::grant_user_consent`].
#[derive(Debug, Clone, Copy)]
pub struct MicrophonePermission {
    _private: (),
}

impl MicrophonePermission {
    /// Caller must have obtained explicit user consent before invoking this.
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

/// Capture source abstraction. Real device backends and synthetic tests implement
/// this. `start` is called only after a negotiated stream Start event.
pub trait MicrophoneSource: Send + 'static {
    fn start(
        &mut self,
        ring: RingProducer<i16>,
        format: AudioStreamBasicDescription,
        control: AudioRecorderControl,
        running: Arc<AtomicBool>,
        generation: Arc<AtomicU64>,
        active_generation: u64,
    ) -> Result<(), CaptureError>;
    fn pause(&mut self);
    fn resume(&mut self);
    fn stop(&mut self);
    /// Non-blocking check for async backend failure. When true, capture should
    /// be invalidated and control paused by the owner.
    fn poll_error(&mut self) -> bool {
        false
    }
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
    /// Optional preallocated converter/resampler seam. When `None`, capture
    /// requires the source to deliver the negotiated format directly.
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
    error: bool,
}

struct SyntheticStarted {
    ring: RingProducer<i16>,
    control: AudioRecorderControl,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    active_generation: u64,
    channels: usize,
}

impl SyntheticMicrophoneSource {
    pub fn new() -> Self {
        Self { state: None, error: false }
    }

    pub fn is_started(&self) -> bool {
        self.state.is_some()
    }

    pub fn set_error(&mut self) {
        self.error = true;
    }

    /// Push interleaved i16 samples. Writes only when running and generation matches.
    /// Returns samples written into the ring.
    pub fn push(&mut self, samples: &[i16]) -> usize {
        let Some(state) = self.state.as_mut() else {
            return 0;
        };
        if !state.running.load(Ordering::Acquire)
            || state.generation.load(Ordering::Acquire) != state.active_generation
        {
            return 0;
        }
        let n = write_samples_to_ring(&mut state.ring, samples, state.channels);
        if n > 0 {
            state.control.added_data_to_ring();
        }
        n
    }

    /// Push silence for `frames` frames, used for underrun handling.
    pub fn push_silence(&mut self, frames: usize) -> usize {
        let Some(state) = self.state.as_mut() else {
            return 0;
        };
        if !state.running.load(Ordering::Acquire)
            || state.generation.load(Ordering::Acquire) != state.active_generation
        {
            return 0;
        }
        let samples = frames.saturating_mul(state.channels);
        let n = write_silence_to_ring(&mut state.ring, samples, state.channels);
        if n > 0 {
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
        running: Arc<AtomicBool>,
        generation: Arc<AtomicU64>,
        active_generation: u64,
    ) -> Result<(), CaptureError> {
        let channels = format.channels_per_frame.max(1) as usize;
        self.state = Some(SyntheticStarted {
            ring,
            control,
            running,
            generation,
            active_generation,
            channels,
        });
        Ok(())
    }

    fn pause(&mut self) {}

    fn resume(&mut self) {}

    fn stop(&mut self) {
        self.state = None;
    }

    fn poll_error(&mut self) -> bool {
        self.error
    }
}

/// Backend-neutral microphone capture implementing `AudioRecorder<i16>`.
/// The actual device/source is injected; this keeps protocol behavior testable
/// and avoids live device access in tests.
pub struct MicrophoneCapture<S: MicrophoneSource> {
    _permission: MicrophonePermission,
    _config: MicrophoneConfig,
    source: S,
    init: Option<InitState>,
    control: Option<AudioRecorderControl>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    active_generation: u64,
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
            .field("active_generation", &self.active_generation)
            .field("started", &self.started)
            .finish()
    }
}

impl<S: MicrophoneSource> MicrophoneCapture<S> {
    pub fn new(permission: MicrophonePermission, config: MicrophoneConfig, source: S) -> Self {
        let _ = permission;
        Self {
            _permission: MicrophonePermission { _private: () },
            _config: config,
            source,
            init: None,
            control: None,
            running: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            active_generation: 0,
            started: false,
            failed: false,
        }
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    fn pause_control(&self) {
        if let Some(control) = self.control.as_ref() {
            control.pause();
        }
    }

    fn invalidate(&mut self) {
        self.running.store(false, Ordering::Release);
        self.started = false;
        self.pause_control();
        self.source.stop();
        self.init = None;
        self.control = None;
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
        if self.init.is_some() || self.started {
            return Err(RtspError::DisconnectNow);
        }
        if format.channels_per_frame == 0 || format.sample_rate == 0 {
            return Err(RtspError::DisconnectNow);
        }
        self.active_generation = self.active_generation.wrapping_add(1);
        self.generation.store(self.active_generation, Ordering::Release);
        self.running.store(false, Ordering::Release);
        self.failed = false;
        if let Some(conv) = self._config.converter.as_ref() {
            if let Ok(mut conv) = conv.lock() {
                conv.reset();
            }
        }
        self.control = Some(control.clone());
        self.init = Some(InitState { ring, format, control });
        Ok(())
    }

    fn on_event(&mut self, event: AudioRecorderEvent) {
        if self.started && self.source.poll_error() {
            self.failed = true;
            self.running.store(false, Ordering::Release);
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.invalidate();
        }
        match event {
            AudioRecorderEvent::Start => {
                if self.failed {
                    self.pause_control();
                    return;
                }
                if self.started {
                    self.running.store(true, Ordering::Release);
                    self.source.resume();
                    if let Some(control) = self.control.as_ref() {
                        control.start();
                    }
                    return;
                }
                let Some(init) = self.init.take() else {
                    self.pause_control();
                    return;
                };
                self.running.store(true, Ordering::Release);
                let control = init.control.clone();
                match self.source.start(
                    init.ring,
                    init.format,
                    init.control,
                    self.running.clone(),
                    self.generation.clone(),
                    self.active_generation,
                ) {
                    Ok(()) => {
                        if self.source.poll_error() {
                            self.running.store(false, Ordering::Release);
                            self.generation.fetch_add(1, Ordering::AcqRel);
                            self.started = false;
                            self.failed = true;
                            self.source.stop();
                            self.init = None;
                            self.control = None;
                            control.pause();
                        } else {
                            self.started = true;
                            self.failed = false;
                            control.start();
                        }
                    }
                    Err(_) => {
                        self.running.store(false, Ordering::Release);
                        self.started = false;
                        self.failed = true;
                        control.pause();
                    }
                }
            }
            AudioRecorderEvent::Pause => {
                self.running.store(false, Ordering::Release);
                self.source.pause();
                self.pause_control();
                if let Some(conv) = self._config.converter.as_ref() {
                    if let Ok(mut conv) = conv.lock() {
                        conv.reset();
                    }
                }
            }
            AudioRecorderEvent::Stop => {
                self.running.store(false, Ordering::Release);
                self.generation.fetch_add(1, Ordering::AcqRel);
                self.invalidate();
            }
            AudioRecorderEvent::DrainedDataFromRing => {}
        }
    }
}

impl<S: MicrophoneSource> Drop for MicrophoneCapture<S> {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.source.stop();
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

/// Type alias for backend convenience.
pub type MicrophoneBackend = Box<dyn MicrophoneSource>;

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::audio::RingBuffer;

    fn format(channels: u8, rate: u32) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(rate, 16, 16, channels, false)
    }

    fn read_all(consumer: &mut catplay_carplay::audio::RingConsumer<i16>, n: usize) -> Vec<i16> {
        let mut out = vec![0i16; n];
        let _ = consumer.read(&mut out);
        out
    }

    #[test]
    fn permission_is_explicit_opt_in() {
        let _p = MicrophonePermission::grant_user_consent();
    }

    #[test]
    fn no_capture_before_negotiated_start() {
        let (mut producer, mut consumer) = RingBuffer::spsc(256);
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
    fn stop_on_ownership_loss_disconnect_generation_isolation() {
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
        let gen_before = rec.active_generation;
        rec.on_event(AudioRecorderEvent::Stop);
        // After stop, old source is gone and generation bumped.
        assert!(!rec.source().is_started());
        assert_eq!(rec.source_mut().push(&[9, 9]), 0);
        let mut got = [0i16; 3];
        let _ = consumer.read(&mut got);
        assert_eq!(got, [1, 2, 3]);
        // Re-init is not allowed in same instance after stop in our design? init state is None but started false;
        // generation was bumped. Another init should work as a fresh generation.
        let (producer2, mut consumer2) = RingBuffer::spsc(64);
        let control2 = AudioRecorderControl::default();
        rec.init(producer2, format(1, 16_000), control2).unwrap();
        assert_ne!(rec.active_generation, gen_before);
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
        let running = Arc::new(AtomicBool::new(true));
        let generation = Arc::new(AtomicU64::new(1));
        let control = AudioRecorderControl::default();
        src.start(producer, format(1, 48_000), control, running.clone(), generation.clone(), 1)
            .unwrap();
        assert_eq!(src.push(&[1, 2]), 2);
        generation.store(2, Ordering::Release);
        assert_eq!(src.push(&[3, 4]), 0);
        running.store(false, Ordering::Release);
        generation.store(1, Ordering::Release);
        assert_eq!(src.push(&[5, 6]), 0);
        let mut got = [0i16; 4];
        let _ = consumer.read(&mut got);
        assert_eq!(&got[..2], &[1, 2]);
        assert_eq!(&got[2..], &[0, 0]);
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
        let mut after = [0; 2];
        consumer.read(&mut after).unwrap();
        assert_eq!(after, [7, 8]);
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
        // Next event observes poll_error and invalidates.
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
}
