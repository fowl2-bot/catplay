//! Offline desktop presentation primitives. No transport, radio, authentication
//! or hardware side effects. The receiver adapter must own the session generation.
use catplay_hid::TouchScreenSingleReport;
use std::{collections::VecDeque, time::Instant};

pub mod settings;
pub mod diagnostics;
pub mod input;
pub mod lab;
pub mod split;
pub mod split_audio;
#[cfg(any(feature = "split-preview", feature = "desktop"))]
pub mod split_window;
#[cfg(feature = "software-video")]
pub mod split_preview;

/// Explicit access-unit codec; never infer the codec from payload bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VideoCodec {
    #[default]
    H264,
    HevcMain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub codec: VideoCodec,
    pub ownership_epoch: u64,
    pub generation: u64,
    pub pts_us: u64,
    pub keyframe: bool,
    pub annex_b: Vec<u8>,
}

/// Negotiated interleaved signed 16-bit PCM, scoped to an audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub id: u64,
    pub rate: u32,
    pub channels: u16,
}

pub mod audio;
pub mod dashboard;
pub mod media;
#[cfg(target_os = "linux")]
pub mod audio_pulse;
pub mod audio_session;

/// Cumulative source counters; snapshots contain no media or identifying data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceDiagnostics {
    pub video_received: u64,
    pub video_keyframes: u64,
    pub video_nals: u64,
    pub video_bytes: u64,
    pub video_invalid_timestamps: u64,
    pub video_oversized: u64,
    pub video_stale: u64,
    pub video_generation_changes: u64,
    pub video_accepted: u64,
    pub video_overflows: u64,
    pub video_awaiting_keyframe: u64,
    pub video_queue_depth: usize,
    pub video_queue_bytes: usize,
    pub video_queue_oldest_us: u64,
    pub video_queue_pts_span_us: u64,
    pub video_queue_popped: u64,
    pub video_queue_residence_us: u64,
    pub video_queue_residence_max_us: u64,
    pub main_pcm_short_frames: u64,
    pub alt_pcm_short_frames: u64,
    pub main_pcm_underrun_events: u64,
    pub alt_pcm_underrun_events: u64,
    pub pcm_lock_misses: u64,
    pub main_ring_readable_samples: u64,
    pub alt_ring_readable_samples: u64,
    pub main_ring_capacity_samples: u64,
    pub alt_ring_capacity_samples: u64,
    pub main_ring_overflow_samples: u64,
    pub alt_ring_overflow_samples: u64,
    /// Timeline samples skipped by explicit overflow recovery, not a count of intact PCM.
    pub main_recovery_skipped_samples: u64,
    pub alt_recovery_skipped_samples: u64,
}

/// Permission/lease status, including capture gate running (not a signal-quality claim).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MicrophoneState {
    #[default]
    Unavailable,
    Off,
    Enabled,
    Negotiated,
    ReconnectRequired,
    Running,
    Failed,
}

/// Common presentation interface. Implemented by both synthetic media and the
/// actual CatPlay receiver adapter; no radio/protocol work in this crate.
pub trait PresentationSource: Send + Sync + 'static {
    fn lab_observation(&self) -> Option<lab::Observation> { None }
    fn lab_request_keyframe(&self) -> bool { false }
    fn lab_command(&self, _cmd: lab::Command, _generation: u64) -> Option<lab::Receipt> { None }
    fn lab_touch(&self, _generation: u64, _point: (u16, u16), _down: bool) -> bool { false }
    fn lab_input(&self, _generation: u64, _action: lab::InputAction) -> bool { false }
    /// Optional nonblocking snapshot; diagnostic reads must not stall audio.
    fn diagnostics(&self) -> Option<SourceDiagnostics> { None }
    fn microphone_state(&self) -> MicrophoneState { MicrophoneState::Unavailable }
    fn microphone_peak_percent(&self) -> Option<u8> { None }

    fn pop_video(&self) -> Option<(std::time::Instant, Frame)>;
    fn is_current(&self, generation: u64) -> bool;
    /// True when screen ownership is still held for the same ownership epoch,
    /// so a last-good decoded frame may be retained during decoder resync.
    /// False on ownership revocation or session close.
    fn can_retain(&self, _ownership_epoch: u64) -> bool { false }
    /// True while the source owns an active projection/session that should keep
    /// the display awake, even before the first frame is presented.
    fn is_projection_active(&self) -> bool {
        false
    }
    fn decoder_failed(&self, generation: u64);
    fn send_touch(&self, generation: u64, report: [u8; 5]) -> bool;
    fn supports_controls(&self) -> bool { false }
    fn send_control(&self, _generation: u64, _action: input::Action) -> bool { false }
    /// Native capture must be installed before a receiver can advertise multitouch.
    /// Receiver-instance decoder capability, set only after a successful probe.
    fn hevc_decoder_ready(&self, _ready: bool) {}
    fn native_touch_capture_ready(&self, _ready: bool) {}
    /// True only for a current generation using the advertised two-slot descriptor.
    fn multitouch_active(&self, _generation: u64) -> bool { false }
    fn send_multitouch(&self, _generation: u64, _report: [u8; 12]) -> bool { false }
    fn audio_format(&self) -> Option<PcmFormat>;
    fn read_pcm(&self, id: u64, out: &mut [i16]);
    /// Read PCM only for the supplied epoch. Epoch-tracked implementations
    /// must validate under the same lock used to consume source samples:
    /// a check-then-read sequence is not sufficient, because
    /// revoke/reacquire can happen between the checks. On `false` the
    /// caller must treat `out` as silence.
    ///
    /// The default implementation is for untracked (`epoch == 0`) sources:
    /// pre-check epoch/validity, read, post-check, and zero on change. It
    /// is intentionally conservative and never adopts a later epoch.
    fn read_pcm_epoch(&self, id: u64, epoch: u64, out: &mut [i16]) -> bool {
        if epoch != 0 || self.audio_epoch(id) != 0 || !self.audio_valid(id) {
            out.fill(0);
            return false;
        }
        self.read_pcm(id, out);
        let ok = self.audio_epoch(id) == epoch && self.audio_valid(id);
        if !ok {
            out.fill(0);
        }
        ok
    }
    /// Nonblocking callback-side audio validity epoch.
    /// `None` means unsupported (fallback to format check). `Some(0)` means
    /// inactive/muted/ownership-lost for `id`; callback must reset converter and
    /// emit silence. `Some(n)` means active; callback resets converter when `n`
    /// changes.
    fn audio_validity_epoch(&self, _id: u64) -> Option<u64> {
        None
    }
    /// HID coordinate range, which is independent of decoded raster size.
    fn display_size(&self) -> (u16, u16);
    /// Confirmed negotiated geometry of an active session, not staged settings.
    fn active_display(&self) -> Option<(u16, u16, u32)> { None }
    /// Output gain, read on the audio callback without taking a UI lock.
    fn playback_volume(&self) -> u8 { 100 }
    /// Whether audio id is currently valid for playback (ownership/visibility/playing).
    /// Default is conservative: valid only when format matches.
    fn audio_valid(&self, id: u64) -> bool {
        self.audio_format().is_some_and(|f| f.id == id)
    }
    /// Atomic playback validity epoch, paired with [`read_pcm`].
    ///
    /// Sources MUST bump this on every ownership change: stream open/close,
    /// revoke, reacquire, pause, stop, ring replacement, visibility change,
    /// session reset. It is read atomically (no source lock required) and is
    /// snapshotted before reading and rechecked before output; any change
    /// across the read invalidates the samples for this cycle. Default `0`
    /// means "no epoch tracking" (still rechecks `audio_valid`).
    fn audio_epoch(&self, id: u64) -> u64 {
        let _ = id;
        0
    }
}

pub mod bootstrap;
pub mod worker;
pub mod inhibit;

/// Validate negotiated HID geometry independently of decoded raster dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayGeometry { pub width: u16, pub height: u16 }
impl DisplayGeometry {
    pub fn new(width: u16, height: u16) -> Option<Self> {
        (width > 0 && height > 0 && width <= 1920 && height <= 1080)
            .then_some(Self { width, height })
    }
    pub fn accepts_raster(self, width: usize, height: usize, len: usize) -> bool {
        width > 0 && height > 0 && width <= 3840 && height <= 2160
            && width.checked_mul(height) == Some(len)
            && width * usize::from(self.height) == height * usize::from(self.width)
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::*;
    #[test]
    fn changed_aspect_and_scaled_raster() {
        let old = DisplayGeometry::new(800, 480).unwrap();
        let new = DisplayGeometry::new(1280, 720).unwrap();
        assert_ne!(old, new);
        assert!(!old.accepts_raster(1280, 720, 1280 * 720));
        assert!(new.accepts_raster(1280, 720, 1280 * 720));
        assert!(new.accepts_raster(640, 360, 640 * 360));
        assert!(!new.accepts_raster(640, 360, 640 * 360 - 1));
        assert!(DisplayGeometry::new(0, 720).is_none());
    }
}

#[cfg(feature = "desktop")]
pub mod presentation;
#[cfg(feature = "native-window")]
mod native_window;
pub mod ui;

#[cfg(any(test, all(feature = "desktop", windows)))]
pub mod win_pointer;

#[cfg(any(test, all(feature = "desktop", windows)))]
pub mod multitouch;

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Accepted,
    Stale,
    AwaitingKeyframe,
    ResetAndRequestKeyframe,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoQueueStats {
    pub accepted: u64,
    pub stale: u64,
    pub awaiting_keyframe: u64,
    pub overflows: u64,
    pub invalid_timestamps: u64,
    pub oversized: u64,
    pub popped: u64,
    pub residence_us: u64,
    /// Lifetime peak (including previous generations).
    pub residence_max_us: u64,
}

fn micros(d: std::time::Duration) -> u64 {
    d.as_micros().min(u128::from(u64::MAX)) as u64
}

/// A bounded encoded access-unit queue. Overflow loses the decoding chain,
/// not just a frame. The consumer must reset its decoder when reset is returned.
pub struct VideoQueue {
    frames: VecDeque<(Instant, Frame)>,
    bytes: usize,
    max_frames: usize,
    max_bytes: usize,
    generation: Option<u64>,
    last_pts: Option<u64>,
    awaiting_keyframe: bool,
    stats: VideoQueueStats,
}

impl VideoQueue {
    pub fn new(max_frames: usize, max_bytes: usize) -> Self {
        assert!(max_frames > 0 && max_bytes > 0);
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            max_frames,
            max_bytes,
            generation: None,
            last_pts: None,
            awaiting_keyframe: true,
            stats: VideoQueueStats::default(),
        }
    }
    pub fn depth(&self) -> usize { self.frames.len() }
    pub fn queued_bytes(&self) -> usize { self.bytes }
    pub fn max_frames(&self) -> usize { self.max_frames }
    pub fn max_bytes(&self) -> usize { self.max_bytes }
    /// Update queue bounds. Preserves the active decoding chain unless current
    /// buffered depth or bytes already exceed the new limits, in which case the
    /// queue resets and callers must request a fresh keyframe.
    pub fn reconfigure_limits(&mut self, max_frames: usize, max_bytes: usize) -> bool {
        assert!(max_frames > 0 && max_bytes > 0);
        self.max_frames = max_frames;
        self.max_bytes = max_bytes;
        if self.frames.len() > self.max_frames || self.bytes > self.max_bytes {
            self.reset();
            true
        } else {
            false
        }
    }
    pub fn oldest_age_us(&self, now: Instant) -> u64 {
        self.frames.front().map_or(0, |(enqueued, _)| micros(now.saturating_duration_since(*enqueued)))
    }
    pub fn pts_span_us(&self) -> u64 {
        match (self.frames.front(), self.frames.back()) {
            (Some((_, first)), Some((_, last))) => last.pts_us.saturating_sub(first.pts_us),
            _ => 0,
        }
    }
    pub fn stats(&self) -> VideoQueueStats {
        self.stats
    }
    /// Call before accepting frames for a newly negotiated codec configuration.
    pub fn start(&mut self, generation: u64) {
        self.generation = Some(generation);
        self.reset();
    }
    pub fn close(&mut self) {
        self.generation = None;
        self.reset();
    }
    pub fn reset(&mut self) {
        self.frames.clear();
        self.bytes = 0;
        self.last_pts = None;
        self.awaiting_keyframe = true;
    }
    pub fn push(&mut self, frame: Frame) -> Admission {
        self.push_at(frame, Instant::now())
    }
    fn push_at(&mut self, frame: Frame, enqueued: Instant) -> Admission {
        if self.generation != Some(frame.generation) {
            self.stats.stale += 1;
            return Admission::Stale;
        }
        if frame.annex_b.is_empty() || frame.annex_b.len() > self.max_bytes {
            self.stats.oversized += 1;
            self.reset();
            return Admission::ResetAndRequestKeyframe;
        }
        if self.awaiting_keyframe && !frame.keyframe {
            self.stats.awaiting_keyframe += 1;
            return Admission::AwaitingKeyframe;
        }
        if self.last_pts.is_some_and(|p| frame.pts_us < p) {
            self.stats.invalid_timestamps += 1;
            self.reset();
            return Admission::ResetAndRequestKeyframe;
        }
        if self.frames.len() == self.max_frames || frame.annex_b.len() > self.max_bytes - self.bytes {
            self.stats.overflows += 1;
            self.reset();
            return Admission::ResetAndRequestKeyframe;
        }
        self.awaiting_keyframe = false;
        self.last_pts = Some(frame.pts_us);
        self.bytes += frame.annex_b.len();
        self.frames.push_back((enqueued, frame));
        self.stats.accepted += 1;
        Admission::Accepted
    }
    pub fn pop(&mut self) -> Option<Frame> {
        self.pop_at(Instant::now())
    }
    fn pop_at(&mut self, now: Instant) -> Option<Frame> {
        let (enqueued, f) = self.frames.pop_front()?;
        self.bytes -= f.annex_b.len();
        let age = micros(now.saturating_duration_since(enqueued));
        self.stats.popped = self.stats.popped.saturating_add(1);
        self.stats.residence_us = self.stats.residence_us.saturating_add(age);
        self.stats.residence_max_us = self.stats.residence_max_us.max(age);
        Some(f)
    }
}

/// Maps physical client coordinates into the advertised HID range.
#[derive(Debug, Clone, Copy)]
pub struct Viewport {
    pub window: (u32, u32),
    pub display: (u16, u16),
}
impl Viewport {
    pub fn map(self, x: f64, y: f64, clamp: bool) -> Option<(u16, u16)> {
        let (ww, wh) = (f64::from(self.window.0), f64::from(self.window.1));
        let (dw, dh) = (f64::from(self.display.0), f64::from(self.display.1));
        if ww <= 0. || wh <= 0. || dw <= 0. || dh <= 0. || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let scale = (ww / dw).min(wh / dh);
        let (w, h) = (dw * scale, dh * scale);
        let (x, y) = ((x - (ww - w) / 2.) / w, (y - (wh - h) / 2.) / h);
        if !clamp && (!(0. ..1.).contains(&x) || !(0. ..1.).contains(&y)) {
            return None;
        }
        Some(((x.clamp(0., 1.) * dw).round() as u16, (y.clamp(0., 1.) * dh).round() as u16))
    }
}

#[derive(Default)]
pub struct Touch {
    held: bool,
    last: Option<(u16, u16)>,
}
impl Touch {
    pub fn update(&mut self, viewport: Viewport, pressed: bool, pos: Option<(f64, f64)>, active: bool) -> Option<[u8; 5]> {
        let was_held = self.held;
        self.held = pressed;
        if !pressed {
            return self.release(pos, viewport);
        }
        if !active {
            return self.cancel();
        }
        // A press that began outside the projected screen must never become
        // a touch just because the pointer subsequently moves into it.
        if was_held && self.last.is_none() {
            return None;
        }
        let Some((x, y)) = pos.and_then(|(x, y)| viewport.map(x, y, self.last.is_some())) else {
            return self.cancel();
        };
        if self.last == Some((x, y)) {
            return None;
        }
        self.last = Some((x, y));
        Some(TouchScreenSingleReport::new(true, x, y).to_bytes())
    }
    fn release(&mut self, pos: Option<(f64, f64)>, viewport: Viewport) -> Option<[u8; 5]> {
        let Some((lx, ly)) = self.last.take() else {
            return None;
        };
        let (x, y) = pos
            .and_then(|(x, y)| viewport.map(x, y, true))
            .unwrap_or((lx, ly));
        Some(TouchScreenSingleReport::new(false, x, y).to_bytes())
    }
    pub fn cancel(&mut self) -> Option<[u8; 5]> {
        self.last
            .take()
            .map(|(x, y)| TouchScreenSingleReport::new(false, x, y).to_bytes())
    }
}

/// Bounded, preallocated PCM FIFO for the synthetic source. Real receiver
/// integration must adapt its absolute CatPlay ring timeline, not replace it.
pub struct Pcm {
    samples: VecDeque<i16>,
    capacity: usize,
    playing: bool,
    pub missing: u64,
}
impl Pcm {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
            playing: false,
            missing: 0,
        }
    }
    pub fn push(&mut self, data: &[i16]) -> bool {
        if data.len() > self.capacity - self.samples.len() {
            return false;
        }
        self.samples.extend(data.iter().copied());
        true
    }
    pub fn start(&mut self) {
        self.playing = true;
    }
    pub fn pause(&mut self) {
        self.playing = false;
    }
    pub fn stop(&mut self) {
        self.pause();
        self.samples.clear();
    }
    pub fn fill(&mut self, out: &mut [i16]) {
        for v in out {
            *v = if self.playing {
                self.samples.pop_front().unwrap_or_else(|| {
                    self.missing = self.missing.saturating_add(1);
                    0
                })
            } else {
                0
            };
        }
    }
}

#[cfg(feature = "software-video")]
pub mod software;

#[cfg(test)]
mod tests {
    use super::*;
    fn f(g: u64, pts: u64, key: bool) -> Frame {
        Frame {
            codec: VideoCodec::H264,
            ownership_epoch: 1,
            generation: g,
            pts_us: pts,
            keyframe: key,
            annex_b: vec![1, 2],
        }
    }
    #[test]
    fn queue_residence_and_timestamp_span_are_independent() {
        use std::time::Duration;
        let mut q = VideoQueue::new(3, 6);
        q.start(7);
        let t = Instant::now();
        assert_eq!(q.push_at(f(7, 0, true), t), Admission::Accepted);
        assert_eq!(q.push_at(f(7, 33_333, false), t + Duration::from_millis(5)), Admission::Accepted);
        assert_eq!(q.queued_bytes(), 4);
        assert_eq!(q.pts_span_us(), 33_333);
        assert_eq!(q.oldest_age_us(t + Duration::from_millis(10)), 10_000);
        q.pop_at(t + Duration::from_millis(10)).unwrap();
        q.pop_at(t + Duration::from_millis(25)).unwrap();
        assert_eq!(q.stats().popped, 2);
        assert_eq!(q.stats().residence_us, 30_000);
        assert_eq!(q.stats().residence_max_us, 20_000);
        assert_eq!(q.queued_bytes(), 0);
        assert_eq!(q.oldest_age_us(t), 0);
        q.start(8);
        assert_eq!(q.stats().residence_max_us, 20_000);
    }

    #[test]
    fn queue_overflow_requires_new_keyframe() {
        let mut q = VideoQueue::new(2, 4);
        q.start(7);
        assert_eq!(q.push(f(7, 0, false)), Admission::AwaitingKeyframe);
        assert_eq!(q.push(f(7, 0, true)), Admission::Accepted);
        assert_eq!(q.push(f(7, 1, false)), Admission::Accepted);
        assert_eq!(q.push(f(7, 2, false)), Admission::ResetAndRequestKeyframe);
        assert_eq!(q.pop(), None);
        assert_eq!(q.push(f(7, 3, false)), Admission::AwaitingKeyframe);
        assert_eq!(q.push(f(7, 4, true)), Admission::Accepted);
        assert_eq!(q.pop(), Some(f(7, 4, true)));
    }
    #[test]
    fn rejects_stale_or_closed_generation() {
        let mut q = VideoQueue::new(2, 4);
        q.start(1);
        q.start(2);
        assert_eq!(q.push(f(1, 0, true)), Admission::Stale);
        q.close();
        assert_eq!(q.push(f(2, 0, true)), Admission::Stale);
    }
    #[test]
    fn oversize_and_regressed_pts_reset() {
        let mut q = VideoQueue::new(3, 4);
        q.start(1);
        assert_eq!(q.push(f(1, 10, true)), Admission::Accepted);
        q.pop();
        assert_eq!(q.push(f(1, 9, false)), Admission::ResetAndRequestKeyframe);
        let mut frame = f(1, 10, true);
        frame.annex_b = vec![0; 5];
        assert_eq!(q.push(frame), Admission::ResetAndRequestKeyframe);
        let stats = q.stats();
        assert_eq!(stats.invalid_timestamps, 1);
        assert_eq!(stats.oversized, 1);
    }

    #[test]
    fn burst_overflow_recovery_counts_categories() {
        let mut q = VideoQueue::new(4, 64);
        q.start(7);
        for pts in 0..4 {
            let mut frame = f(7, pts, pts == 0);
            frame.annex_b = vec![pts as u8; 8];
            assert_eq!(q.push(frame), Admission::Accepted);
        }
        let mut burst = f(7, 4, false);
        burst.annex_b = vec![9; 8];
        assert_eq!(q.push(burst), Admission::ResetAndRequestKeyframe);
        let stats = q.stats();
        assert_eq!(stats.accepted, 4);
        assert_eq!(stats.overflows, 1);
        assert_eq!(q.pop(), None);
        assert_eq!(q.push(f(7, 5, false)), Admission::AwaitingKeyframe);
        let mut recovery = f(7, 5, true);
        recovery.annex_b = vec![1; 8];
        assert_eq!(q.push(recovery), Admission::Accepted);
        assert_eq!(q.pop().unwrap().pts_us, 5);
    }

    #[test]
    fn reconfigure_limits_preserves_within_bounds_and_resets_when_tightened() {
        let mut q = VideoQueue::new(4, 32);
        q.start(1);
        for pts in 0..3 {
            let mut frame = f(1, pts, pts == 0);
            frame.annex_b = vec![pts as u8; 4];
            assert_eq!(q.push(frame), Admission::Accepted);
        }
        assert_eq!(q.depth(), 3);
        assert_eq!(q.queued_bytes(), 12);

        // Widening or tightening while staying within bounds preserves the chain.
        assert!(!q.reconfigure_limits(8, 64));
        assert_eq!((q.max_frames(), q.max_bytes()), (8, 64));
        assert!(!q.reconfigure_limits(3, 12));
        assert_eq!(q.depth(), 3);
        assert_eq!(q.queued_bytes(), 12);

        // Tightening below buffered occupancy clears queue and requires keyframe.
        assert!(q.reconfigure_limits(2, 12));
        assert_eq!((q.depth(), q.queued_bytes()), (0, 0));
        assert_eq!(q.push(f(1, 3, false)), Admission::AwaitingKeyframe);
        assert_eq!(q.push(f(1, 4, true)), Admission::Accepted);
        assert_eq!(q.pop().unwrap().pts_us, 4);

        // Tightening byte cap below buffered bytes also resets cleanly.
        assert_eq!(q.push(f(1, 5, true)), Admission::Accepted);
        assert_eq!(q.push(f(1, 6, false)), Admission::Accepted);
        assert_eq!(q.queued_bytes(), 4);
        assert!(q.reconfigure_limits(4, 3));
        assert_eq!((q.depth(), q.queued_bytes()), (0, 0));
    }
    #[test]
    fn touch_letterbox_and_release() {
        let v = Viewport {
            window: (1000, 1000),
            display: (800, 480),
        };
        assert_eq!(v.map(500., 500., false), Some((400, 240)));
        assert_eq!(v.map(500., 50., false), None);
        let mut t = Touch::default();
        assert!(t.update(v, true, Some((500., 50.)), true).is_none());
        assert!(t.update(v, true, Some((500., 500.)), true).is_none());
        t.update(v, false, None, true);
        assert_eq!(
            t.update(v, true, Some((500., 500.)), true),
            Some(TouchScreenSingleReport::new(true, 400, 240).to_bytes())
        );
        assert_eq!(
            t.update(v, true, Some((1200., 500.)), true),
            Some(TouchScreenSingleReport::new(true, 800, 240).to_bytes())
        );
        assert_eq!(
            t.update(v, true, None, false),
            Some(TouchScreenSingleReport::new(false, 800, 240).to_bytes())
        );
        assert!(t.cancel().is_none());
        assert!(t.update(v, true, Some((500., 500.)), true).is_none());
        t.update(v, false, None, true);
        assert!(t.update(v, true, Some((500., 500.)), true).is_some());
    }
    #[test]
    fn pcm_lifecycle_and_gap() {
        let mut p = Pcm::new(4);
        assert!(p.push(&[1, 2, 3]));
        assert!(!p.push(&[4, 5]));
        let mut out = [9; 2];
        p.fill(&mut out);
        assert_eq!(out, [0, 0]);
        p.start();
        p.fill(&mut out);
        assert_eq!(out, [1, 2]);
        p.pause();
        p.fill(&mut out);
        assert_eq!(out, [0, 0]);
        p.start();
        p.fill(&mut out);
        assert_eq!(out, [3, 0]);
        assert_eq!(p.missing, 1);
        p.stop();
        p.start();
        p.fill(&mut out);
        assert_eq!(out, [0, 0]);
    }

    #[test]
    fn touch_focus_regain_requires_fresh_physical_down() {
        let v = Viewport {
            window: (1000, 1000),
            display: (800, 480),
        };
        let mut t = Touch::default();
        assert_eq!(
            t.update(v, true, Some((500., 500.)), true),
            Some(TouchScreenSingleReport::new(true, 400, 240).to_bytes())
        );
        // Focus loss while physically held: emit release, but do not allow a new
        // press until the physical button is released.
        assert_eq!(
            t.update(v, true, Some((500., 500.)), false),
            Some(TouchScreenSingleReport::new(false, 400, 240).to_bytes())
        );
        assert_eq!(t.update(v, true, Some((500., 500.)), true), None);
        assert_eq!(t.update(v, true, Some((600., 500.)), true), None);
        // Fresh physical release, then fresh press.
        assert_eq!(t.update(v, false, None, true), None);
        assert_eq!(
            t.update(v, true, Some((600., 500.)), true),
            Some(TouchScreenSingleReport::new(true, 480, 240).to_bytes())
        );
    }

    #[test]
    fn touch_up_uses_final_coordinate_when_valid() {
        let v = Viewport {
            window: (1000, 1000),
            display: (800, 480),
        };
        let mut t = Touch::default();
        assert_eq!(
            t.update(v, true, Some((500., 500.)), true),
            Some(TouchScreenSingleReport::new(true, 400, 240).to_bytes())
        );
        // Final up coordinate is inside content and should be reported.
        assert_eq!(
            t.update(v, false, Some((600., 500.)), true),
            Some(TouchScreenSingleReport::new(false, 480, 240).to_bytes())
        );
    }
}

#[cfg(feature = "desktop")]
mod video_decoder;
#[cfg(all(windows, feature = "desktop"))]
mod media_foundation;

#[cfg(all(windows, feature = "desktop"))]
mod mf_d3d11;

#[cfg(all(windows, feature = "desktop"))]
mod gpu_present;

#[cfg(any(test, feature = "desktop"))]
pub mod pacing_diagnostics;

#[cfg(test)]
mod hevc_qualification;

#[cfg(test)]
mod mf_timestamp_qualification;
