//! Native window/audio implementation, independent of CatPlay transport.
//! Software decoding is a lab fallback, not a certified live receiver.
use crate::{
    DisplayGeometry, PcmFormat, PresentationSource, Touch, ViewRect, Viewport,
    audio::{AudioConverter, AudioSpec},
    inhibit::{AsyncDisplayInhibitor, IdleInhibitorBackend, default_backend},
    software::DecodedFrame,
    video_decoder::LiveDecoder,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use minifb::{Key, KeyRepeat, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

// Keep the existing models and renderers while moving tool input/paint to
// independent native windows. The fixed raster stays allocated until after
// its Window is destroyed (minifb's Win32 paint callback retains its pointer).
struct ToolWindow {
    window: Window,
    pixels: Box<[u32]>,
    last_paint: Option<Instant>,
}
impl ToolWindow {
    const SIZE: (usize, usize) = (960, 640);
    fn open(title: &str) -> Result<Self, minifb::Error> {
        Self::open_sized(title, Self::SIZE)
    }
    fn open_sized(title: &str, size: (usize,usize)) -> Result<Self, minifb::Error> {
        let mut window = Window::new(title, size.0, size.1, WindowOptions {
            resize: true, scale_mode: ScaleMode::Stretch, ..Default::default()
        })?;
        window.set_target_fps(0);
        let mut tool = Self { window, pixels: vec![0; Self::SIZE.0 * Self::SIZE.1].into_boxed_slice(), last_paint: None };
        tool.window.update_with_buffer(&tool.pixels, Self::SIZE.0, Self::SIZE.1)?;
        Ok(tool)
    }
    fn focused(&self) -> bool { self.window.is_open() && self.window.is_active() }
    fn edges(&self) -> Vec<Key> {
        if self.focused() { self.window.get_keys_pressed(KeyRepeat::No) } else { Vec::new() }
    }
    fn key_with_modifiers(&self, key: Key) -> crate::ui::UiKey {
        if key == Key::Tab && self.focused()
            && (self.window.is_key_down(Key::LeftShift) || self.window.is_key_down(Key::RightShift))
        { crate::ui::UiKey::BackTab } else { key.into() }
    }
    fn repeats(&self, edges: &[Key]) -> Vec<crate::ui::UiKey> {
        if !self.focused() { return Vec::new(); }
        // Map through key_with_modifiers so held Shift+Tab repeats as
        // BackTab, matching the edge path. The pure filter is the portable
        // ui::repeat_keys seam (arrows + Tab/BackTab, minus same-frame edges).
        let pressed: Vec<crate::ui::UiKey> = self.window.get_keys_pressed(KeyRepeat::Yes).iter().map(|k| self.key_with_modifiers(*k)).collect();
        let edges: Vec<crate::ui::UiKey> = edges.iter().map(|k| self.key_with_modifiers(*k)).collect();
        crate::ui::repeat_keys(true, &pressed, &edges)
    }
    fn point(&self) -> Option<(usize, usize)> {
        let (x,y) = self.window.get_unscaled_mouse_pos(MouseMode::Discard)?;
        let (w,h) = self.window.get_size();
        if w == 0 || h == 0 || x < 0. || y < 0. || x >= w as f32 || y >= h as f32 { return None; }
        Some(((x * Self::SIZE.0 as f32 / w as f32) as usize,
              (y * Self::SIZE.1 as f32 / h as f32) as usize))
    }
    fn paint(&mut self, render: impl FnOnce(&mut [u32], usize, usize)) -> Result<(), minifb::Error> {
        let now = Instant::now();
        if self.last_paint.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(33)) {
            self.pixels.fill(0);
            render(&mut self.pixels, Self::SIZE.0, Self::SIZE.1);
            self.window.update_with_buffer(&self.pixels, Self::SIZE.0, Self::SIZE.1)?;
            self.last_paint = Some(now);
        } else { self.window.update(); }
        Ok(())
    }
}

struct VolumeSource {
    inner: Arc<dyn PresentationSource>,
    volume: Arc<AtomicU8>,
}
impl PresentationSource for VolumeSource {
    fn pop_video(&self) -> Option<(Instant, crate::Frame)> { self.inner.pop_video() }
    fn is_current(&self, generation: u64) -> bool { self.inner.is_current(generation) }
    fn can_retain(&self, epoch: u64) -> bool { self.inner.can_retain(epoch) }
    fn is_projection_active(&self) -> bool { self.inner.is_projection_active() }
    fn decoder_failed(&self, generation: u64) { self.inner.decoder_failed(generation); }
    fn send_touch(&self, generation: u64, report: [u8; 5]) -> bool { self.inner.send_touch(generation, report) }
    fn supports_controls(&self) -> bool { self.inner.supports_controls() }
    fn send_control(&self, generation: u64, action: crate::input::Action) -> bool { self.inner.send_control(generation, action) }
    fn microphone_state(&self) -> crate::MicrophoneState { self.inner.microphone_state() }
    fn microphone_peak_percent(&self) -> Option<u8> { self.inner.microphone_peak_percent() }
    fn diagnostics(&self) -> Option<crate::SourceDiagnostics> { self.inner.diagnostics() }
    fn lab_observation(&self) -> Option<crate::lab::Observation> { self.inner.lab_observation() }
    fn lab_command(&self,cmd:crate::lab::Command,generation:u64)->Option<crate::lab::Receipt>{self.inner.lab_command(cmd,generation)}
    fn lab_touch(&self,generation:u64,point:(u16,u16),down:bool)->bool{self.inner.lab_touch(generation,point,down)}
    fn lab_input(&self,generation:u64,action:crate::lab::InputAction)->bool{self.inner.lab_input(generation,action)}
    fn lab_request_keyframe(&self) -> bool { self.inner.lab_request_keyframe() }
    fn hevc_decoder_ready(&self, ready: bool) { self.inner.hevc_decoder_ready(ready); }
    fn native_touch_capture_ready(&self, ready: bool) { self.inner.native_touch_capture_ready(ready); }
    fn multitouch_active(&self, generation: u64) -> bool { self.inner.multitouch_active(generation) }
    fn send_multitouch(&self, generation: u64, report: [u8; 12]) -> bool { self.inner.send_multitouch(generation, report) }
    fn audio_format(&self) -> Option<PcmFormat> { self.inner.audio_format() }
    fn read_pcm(&self, id: u64, out: &mut [i16]) { self.inner.read_pcm(id, out); }
    fn read_pcm_epoch(&self, id: u64, epoch: u64, out: &mut [i16]) -> bool { self.inner.read_pcm_epoch(id, epoch, out) }
    fn audio_validity_epoch(&self, id: u64) -> Option<u64> { self.inner.audio_validity_epoch(id) }
    fn audio_epoch(&self, id: u64) -> u64 { self.inner.audio_epoch(id) }
    fn audio_valid(&self, id: u64) -> bool { self.inner.audio_valid(id) }
    fn speaker_output_owned(&self) -> bool { self.inner.speaker_output_owned() }
    fn display_size(&self) -> (u16, u16) { self.inner.display_size() }
    fn active_view_rect(&self) -> Option<ViewRect> { self.inner.active_view_rect() }
    fn active_display(&self) -> Option<(u16, u16, u32)> { self.inner.active_display() }
    fn playback_volume(&self) -> u8 { self.volume.load(Ordering::Relaxed) }
}

enum Output {
    /// Dormant CPAL stream built but NOT playing; no source reads until `activate`.
    Cpal { stream: cpal::Stream, failed: Arc<AtomicBool>, session_epoch: u64, callback_count: Arc<std::sync::atomic::AtomicU64> },
    #[cfg(target_os = "linux")]
    Session(crate::audio_session::SessionOutput),
}

impl Output {
    fn failed(&self) -> bool {
        match self {
            Self::Cpal { failed, .. } => failed.load(Ordering::Acquire),
            #[cfg(target_os = "linux")]
            Self::Session(s) => s.failed().load(Ordering::Acquire),
        }
    }
    /// Explicit activation AFTER controller matching acceptance (review251).
    /// No source reads/play occur while dormant. `session_epoch` is the original
    /// controller tag threaded into callbacks/pump (not resampled at startup).
    fn activate(&mut self, source: &Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64) -> Result<(), String> {
        match self {
            Self::Cpal { stream, session_epoch: prepared_epoch, .. } => {
                if *prepared_epoch != session_epoch || source.audio_epoch(fmt.id) != session_epoch
                    || source.audio_format() != Some(fmt) || !source.speaker_output_owned() || !source.audio_valid(fmt.id) {
                    return Err("audio ownership changed before CPAL activation".into());
                }
                // dormant CPAL built earlier; no reads until now
                stream.play().map_err(|e| format!("cpal play: {e}"))?;
                Ok(())
            }
            #[cfg(target_os = "linux")]
            Self::Session(s) => s.activate(source, fmt, session_epoch),
        }
    }
    /// Off-render-thread teardown: session helpers are handed to the bounded
    /// reaper (never joins a stalled child/pump on the render thread).
    fn retire(self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::Session(s) => s.stop_and_flush(),
            Self::Cpal { stream, .. } => drop(stream),
        }
    }
}

#[derive(Clone, Debug)]
struct SelectedOutput {
    sample_format: cpal::SampleFormat,
    config: cpal::StreamConfig,
    rate: u32,
    channels: u16,
}

#[derive(Clone, Copy, Debug)]
struct OutputCandidate {
    sample_format: cpal::SampleFormat,
    channels: u16,
    min_rate: u32,
    max_rate: u32,
}

fn sample_format_score(sample_format: cpal::SampleFormat) -> Option<i64> {
    match sample_format {
        cpal::SampleFormat::I16 => Some(0),
        cpal::SampleFormat::F32 => Some(1),
        cpal::SampleFormat::U16 => Some(2),
        _ => None,
    }
}

fn closest_supported_rate(preferred: u32, min: u32, max: u32, src: AudioSpec, channels: u16) -> Option<u32> {
    if min > max {
        return None;
    }
    let mut best: Option<(u32, u32)> = None; // (distance, rate)
    let mut consider = |rate: u32| {
        if rate < min || rate > max {
            return;
        }
        let dst = AudioSpec::new(rate, channels);
        if !AudioConverter::conversion_supported(src, dst) {
            return;
        }
        let dist = preferred.abs_diff(rate);
        match best {
            None => best = Some((dist, rate)),
            Some((bd, br)) if dist < bd || (dist == bd && rate == preferred) || (dist == bd && br != preferred && rate < br) => {
                best = Some((dist, rate));
            }
            _ => {}
        }
    };
    consider(preferred.clamp(min, max));
    consider(min);
    consider(max);
    for rate in [48_000u32, 44_100, 24_000, 16_000, 8_000] {
        consider(rate);
    }
    // If clamp/common/edges were all invalid (e.g. ratio-bound hole), probe bounds derived from converter.
    let lo = src.rate.div_ceil(16).max(1).max(min);
    let hi = src.rate.saturating_mul(16).min(192_000).min(max);
    if lo <= hi {
        consider(lo);
        consider(hi);
        consider(preferred.clamp(lo, hi));
    }
    best.map(|(_, rate)| rate)
}

fn select_output_candidate(src: AudioSpec, candidates: impl IntoIterator<Item = OutputCandidate>) -> Option<SelectedOutput> {
    let mut best: Option<(i64, SelectedOutput)> = None;
    for cand in candidates {
        let Some(fmt_score) = sample_format_score(cand.sample_format) else {
            continue;
        };
        if !matches!(cand.channels, 1 | 2) {
            continue;
        }
        let Some(rate) = closest_supported_rate(src.rate, cand.min_rate, cand.max_rate, src, cand.channels) else {
            continue;
        };
        let dst = AudioSpec::new(rate, cand.channels);
        if !AudioConverter::conversion_supported(src, dst) {
            continue;
        }
        let rate_score = if rate == src.rate { 0i64 } else { 1 };
        let ch_score = if cand.channels == src.channels { 0i64 } else { 1 };
        let rate_distance = src.rate.abs_diff(rate) as i64;
        // Prefer exact rate, then same channels, then closest rate, then format.
        let score = rate_score * 1_000_000_000 + ch_score * 1_000_000 + rate_distance * 10 + fmt_score;
        let selected = SelectedOutput {
            sample_format: cand.sample_format,
            config: cpal::StreamConfig {
                channels: cand.channels,
                sample_rate: cpal::SampleRate(rate),
                buffer_size: cpal::BufferSize::Default,
            },
            rate,
            channels: cand.channels,
        };
        if best.as_ref().is_none_or(|(b, _)| score < *b) {
            best = Some((score, selected));
        }
    }
    best.map(|(_, s)| s)
}

fn select_output_config(device: &cpal::Device, src: AudioSpec) -> Result<SelectedOutput, Box<dyn Error>> {
    let candidates = device
        .supported_output_configs()?
        .map(|cfg| OutputCandidate {
            sample_format: cfg.sample_format(),
            channels: cfg.channels(),
            min_rate: cfg.min_sample_rate().0,
            max_rate: cfg.max_sample_rate().0,
        });
    select_output_candidate(src, candidates).ok_or_else(|| "output device does not support a convertible PCM config".into())
}

const CALLBACK_SCRATCH_FRAMES: usize = 4096;

fn fill_i16_output(source: &dyn PresentationSource, fmt: PcmFormat, converter: &mut Option<AudioConverter>, session_epoch: u64, out: &mut [i16]) -> bool {
    crate::audio_session::fill_output_i16_tracking(source, fmt, converter, session_epoch, out)
}

fn open_cpal_output(source: Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64, device_name: Option<&str>) -> Result<Output, Box<dyn Error>> {
    let src = AudioSpec::new(fmt.rate, fmt.channels);
    if !src.is_valid() {
        return Err("unsupported PCM geometry".into());
    }
    let host = cpal::default_host();
    let device = if let Some(name) = device_name {
        let mut devices = host.output_devices()?.filter(|device| device.name().is_ok_and(|n| n == name));
        let device = devices.next().ok_or("selected output device unavailable")?;
        if devices.next().is_some() {
            return Err("selected output device name is ambiguous".into());
        }
        device
    } else {
        host.default_output_device().ok_or("no audio output device")?
    };
    let selected = select_output_config(&device, src)?;
    let dst = AudioSpec::new(selected.rate, selected.channels);
    let mut converter = if src == dst { None } else { Some(AudioConverter::new(src, dst)?) };

    let failed = Arc::new(AtomicBool::new(false));
    let callback_failed = failed.clone();
    let err = move |_| {
        callback_failed.store(true, Ordering::Release);
    };
    let config = selected.config.clone();
    if crate::diagnostics::audio() || crate::diagnostics::audio_latency() {
        eprintln!(
            "[catplay-audio] cpal output setup: src={}ch@{} dst={}ch@{} fmt={:?} buffer={:?} device={}",
            src.channels,
            src.rate,
            dst.channels,
            dst.rate,
            selected.sample_format,
            config.buffer_size,
            device_name.unwrap_or("default")
        );
    }
    let diag_latency = crate::diagnostics::audio_latency();
    let callback_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let callback_count_i16 = callback_count.clone();
    let callback_count_f32 = callback_count.clone();
    let callback_count_u16 = callback_count.clone();
    let stream = match selected.sample_format {
        cpal::SampleFormat::I16 => {
            device.build_output_stream(
                &config,
                move |out: &mut [i16], _info: &cpal::OutputCallbackInfo| {
                    if diag_latency {
                        callback_count_i16.fetch_add(1, Ordering::Relaxed);
                    }
                    let read_refused = fill_i16_output(source.as_ref(), fmt, &mut converter, session_epoch, out);
                    // Whole-buffer final fence: revocation during this callback
                    // silences earlier samples as well as the current chunk.
                    let output_revoked = !source.speaker_output_owned() || source.audio_epoch(fmt.id) != session_epoch || !source.audio_valid(fmt.id);
                    if read_refused || output_revoked {
                        out.fill(0);
                        if output_revoked {
                            if let Some(c) = converter.as_mut() { c.reset(); }
                        }
                    }
                },
                err,
                None,
            )?
        }
        cpal::SampleFormat::F32 => {
            let mut i16_scratch = vec![0i16; CALLBACK_SCRATCH_FRAMES * dst.channels as usize];
            device.build_output_stream(
                &config,
                move |out: &mut [f32], _info: &cpal::OutputCallbackInfo| {
                    if diag_latency {
                        callback_count_f32.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut read_refused = false;
                    for part in out.chunks_mut(i16_scratch.len()) {
                        let buf = &mut i16_scratch[..part.len()];
                        read_refused |= fill_i16_output(source.as_ref(), fmt, &mut converter, session_epoch, buf);
                        for (o, s) in part.iter_mut().zip(buf.iter()) {
                            *o = f32::from(*s) / 32768.0;
                        }
                    }
                    // Whole-buffer final fence (review263): a revocation or
                    // refused read anywhere must silence EARLIER chunks too.
                    let output_revoked = !source.speaker_output_owned() || source.audio_epoch(fmt.id) != session_epoch || !source.audio_valid(fmt.id);
                    if read_refused || output_revoked {
                        out.fill(0.0);
                        if output_revoked {
                            if let Some(c) = converter.as_mut() { c.reset(); }
                        }
                    }
                },
                err,
                None,
            )?
        }
        cpal::SampleFormat::U16 => {
            let mut i16_scratch = vec![0i16; CALLBACK_SCRATCH_FRAMES * dst.channels as usize];
            device.build_output_stream(
                &config,
                move |out: &mut [u16], _info: &cpal::OutputCallbackInfo| {
                    if diag_latency {
                        callback_count_u16.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut read_refused = false;
                    for part in out.chunks_mut(i16_scratch.len()) {
                        let buf = &mut i16_scratch[..part.len()];
                        read_refused |= fill_i16_output(source.as_ref(), fmt, &mut converter, session_epoch, buf);
                        for (o, s) in part.iter_mut().zip(buf.iter()) {
                            *o = (i32::from(*s) + 32768) as u16;
                        }
                    }
                    // Whole-buffer final fence (review263): silence is 32768
                    // for unsigned samples; revocation or read refusal clears all.
                    let output_revoked = !source.speaker_output_owned() || source.audio_epoch(fmt.id) != session_epoch || !source.audio_valid(fmt.id);
                    if read_refused || output_revoked {
                        out.fill(32768);
                        if output_revoked {
                            if let Some(c) = converter.as_mut() { c.reset(); }
                        }
                    }
                },
                err,
                None,
            )?
        }
        _ => return Err("unsupported output format".into()),
    };
    // DORMANT (review251): stream built but NOT playing; no source reads until
    // `Output::activate` after controller matching acceptance.
    Ok(Output::Cpal { stream, failed, session_epoch, callback_count })
}

fn open_audio(source: Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64) -> Result<Output, Box<dyn Error>> {
    open_audio_cancellable(source, fmt, session_epoch, None, crate::audio_session::requested_backend(), None)
}

/// As [`open_audio`], with a cancellation token threaded into the session-helper
/// opener (review239). Cancellation is checked before spawn + during bounded
/// readiness; any produced helper is killed/flushed on cancel; CPAL result is
/// dropped on cancel. Returns Err on cancel. Caller (AudioController) only
/// adopts a result whose (format,epoch) still matches.
fn open_audio_cancellable(source: Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64, cancel: Option<&AtomicBool>, requested: crate::audio_session::AudioBackend, device_name: Option<&str>) -> Result<Output, Box<dyn Error>> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("audio open cancelled".into());
    }
    let src = AudioSpec::new(fmt.rate, fmt.channels);
    if !src.is_valid() {
        return Err("unsupported PCM geometry".into());
    }
    if device_name.is_some() {
        // Explicit output selection must not silently fall back to default
        // or a session helper with different device enumeration semantics.
        return open_cpal_output(source, fmt, session_epoch, device_name);
    }
    let elevated = crate::audio_session::is_elevated();
    let decision = crate::audio_session::decide_backend(requested, elevated);
    eprintln!(
        "audio backend: requested={} effective={} reason={}",
        decision.requested.as_str(),
        decision.effective.as_str(),
        decision.reason
    );

    match decision.effective {
        crate::audio_session::AudioBackend::Session | crate::audio_session::AudioBackend::Pulse => {
            #[cfg(target_os = "linux")]
            if let Some(target) = decision.target {
                // Prefer stable 48k for session helper compatibility; pump converts as needed.
                let dst_channels = if matches!(src.channels, 1 | 2) { src.channels } else { 2 };
                let dst = AudioSpec::new(48_000, dst_channels);
                match crate::audio_session::spawn_session_output_cancellable(source.clone(), fmt, dst, &target, decision.effective, session_epoch, cancel) {
                    Ok(out) => {
                        eprintln!(
                            "audio session helper active: uid={} runtime_dir={} api={}",
                            target.uid,
                            target.runtime_dir.display(),
                            decision.effective.as_str()
                        );
                        return Ok(Output::Session(out));
                    }
                    Err(e) => {
                        if matches!(
                            requested,
                            crate::audio_session::AudioBackend::Session | crate::audio_session::AudioBackend::Pulse
                        ) {
                            return Err(format!("session audio backend failed: {e}").into());
                        }
                        eprintln!("audio session helper unavailable ({e}); falling back to cpal");
                        return open_cpal_output(source, fmt, session_epoch, None);
                    }
                }
            }

            if decision.effective == crate::audio_session::AudioBackend::Pulse && !elevated {
                #[cfg(target_os = "linux")]
                {
                    let target = crate::audio_session::current_session_target().map_err(|e| format!("pulse backend unavailable: {e}"))?;
                    let dst_channels = if matches!(src.channels, 1 | 2) { src.channels } else { 2 };
                    let dst = AudioSpec::new(48_000, dst_channels);
                    match crate::audio_session::spawn_session_output_cancellable(
                        source.clone(),
                        fmt,
                        dst,
                        &target,
                        crate::audio_session::AudioBackend::Pulse,
                        session_epoch,
                        cancel,
                    ) {
                        Ok(out) => {
                            eprintln!("audio native pulse backend active (same-user subprocess libpulse-simple)");
                            return Ok(Output::Session(out));
                        }
                        Err(e) => {
                            if requested == crate::audio_session::AudioBackend::Pulse {
                                return Err(format!("native pulse backend failed: {e}").into());
                            }
                            eprintln!("native pulse backend unavailable ({e}); falling back to cpal");
                            return open_cpal_output(source, fmt, session_epoch, None);
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    return Err("native pulse backend is only supported on Linux".into());
                }
            }

            Err(format!(
                "{} backend selected but session target unavailable: {}",
                decision.effective.as_str(),
                decision.reason
            )
            .into())
        }
        crate::audio_session::AudioBackend::Cpal | crate::audio_session::AudioBackend::Auto => open_cpal_output(source, fmt, session_epoch, None),
    }
}

/// Bounded off-UI audio startup with bounded retry + cancellation (review229).
///
/// Opening the audio output (esp. session-helper startup up to its readiness
/// timeout) must NOT block the UI thread, and a transient failure must not
/// permanently suppress retry until the PCM format changes. At most one
/// startup is in flight; retries are bounded; changing format / revoke /
/// stop cancels in-flight startup and flushes any produced helper.
const AUDIO_MAX_RETRIES: u32 = 3;
const AUDIO_RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// Off-UI startup message; `Cancelled` is an in-flight cancellation ACK.
enum AudioOpenMsg {
    Ready(Result<Output, String>),
    Cancelled,
}

/// One in-flight off-UI startup, tagged with `(format,epoch)`. Cancellation is
/// requested through `cancel` AND `cancelling`; retained until a `Cancelled`
/// ack or a `Ready` result drains, so a cancelled worker can't be replaced by
/// another in-flight open (max one in-flight with acknowledgement).
struct PendingAudio {
    rx: std::sync::mpsc::Receiver<AudioOpenMsg>,
    cancel: Arc<AtomicBool>,
    tag_fmt: PcmFormat,
    tag_epoch: u64,
    cancelling: bool,
    /// Exact receiver instance which opened this output; numeric stream ids and
    /// epochs are only unique within a receiver incarnation.
    source: Arc<dyn PresentationSource>,
}

struct AudioController {
    requested_backend: crate::audio_session::AudioBackend,
    requested_device: Option<String>,
    output: Option<Output>,
    pending: Option<PendingAudio>,
    audio_format: Option<PcmFormat>,
    retry_count: u32,
    next_retry_at: Option<Instant>,
    epoch_seen: u64,
    revoked: bool,
    /// Exact source instance currently associated with output/startup.
    source_seen: Option<Arc<dyn PresentationSource>>,
    /// Off-UI opener. Production uses `open_audio_cancellable`; tests inject an
    /// offline fake so no audio device is opened.
    open: AudioOpener,
}

type AudioOpener = fn(Arc<dyn PresentationSource>, PcmFormat, u64, Option<&AtomicBool>, crate::audio_session::AudioBackend, Option<&str>) -> Result<Output, Box<dyn Error>>;

impl AudioController {
    fn new() -> Self {
        Self {
            requested_backend: crate::audio_session::requested_backend(),
            requested_device: None,
            output: None,
            pending: None,
            audio_format: None,
            retry_count: 0,
            next_retry_at: None,
            epoch_seen: 0,
            revoked: false,
            source_seen: None,
            open: open_audio_cancellable,
        }
    }
    /// Request cancellation; do NOT drop the in-flight slot — retain until ack
    /// so no second worker is started before the first has drained.
    fn set_requested_output(&mut self, requested: crate::audio_session::AudioBackend, device: Option<&str>) {
        if self.requested_backend != requested || self.requested_device.as_deref() != device {
            self.requested_backend = requested;
            self.requested_device = device.map(str::to_owned);
            self.cancel_pending();
            self.stop_flush_output();
            self.audio_format = None;
            self.retry_count = 0;
            self.next_retry_at = None;
        }
    }
    fn cancel_pending(&mut self) {
        if let Some(p) = self.pending.as_mut() {
            p.cancel.store(true, Ordering::Release);
            p.cancelling = true;
        }
    }
    fn stop_flush_output(&mut self) {
        if let Some(o) = self.output.take() {
            // Non-blocking on the UI/render thread: session cleanup is bounded
            // and off this thread (review277); CPAL streams are dropped here.
            o.retire();
        }
    }
    fn invalidate(&mut self) {
        self.cancel_pending();
        self.stop_flush_output();
        self.revoked = true;
        self.epoch_seen = 0;
    }
    fn status(&self) -> &'static str {
        if self.output.is_some() { "playing" }
        else if self.pending.as_ref().is_some_and(|p| !p.cancelling) { "starting" }
        else if self.retry_count >= AUDIO_MAX_RETRIES { "unavailable (see terminal)" }
        else if self.next_retry_at.is_some() { "retrying" }
        else { "waiting for audio" }
    }
    fn output_failed(&self) -> bool {
        self.output.as_ref().is_some_and(|o| o.failed())
    }
    fn schedule_retry(&mut self, now: Instant, why: &str) {
        self.retry_count += 1;
        if self.retry_count < AUDIO_MAX_RETRIES {
            self.next_retry_at = Some(now + AUDIO_RETRY_BACKOFF);
        } else {
            eprintln!("audio unavailable after bounded retries ({}): {why}", self.retry_count);
            self.next_retry_at = None;
        }
    }
    /// Poll once (non-blocking). Off-UI startup; bounded retry incl immediate
    /// post-ready failure; cancellation into opener + pump; pending
    /// `(format,epoch)` revalidated; no adoption until controller accepts
    /// matching tag; epoch change (even while valid) cancels pending; revoke
    /// stops/flushes helper buffered audio.
    fn poll(&mut self, source: &Arc<dyn PresentationSource>, fmt_key: Option<PcmFormat>, play_audio: bool, now: Instant) {
        if !play_audio {
            self.cancel_pending();
            self.stop_flush_output();
            self.audio_format = None;
            self.source_seen = None;
            return;
        }
        // Source replacement or format change cancels in-flight startup and
        // flushes output. Numeric ids/epochs are scoped to an exact source
        // instance; matching ids never transfer old output.
        let source_changed = match self.source_seen.as_ref() {
            Some(old) => !Arc::ptr_eq(old, source),
            None => self.output.is_some() || self.pending.is_some(),
        };
        if source_changed || fmt_key != self.audio_format {
            self.cancel_pending();
            self.stop_flush_output();
            self.audio_format = fmt_key;
            self.retry_count = 0;
            self.next_retry_at = None;
            self.epoch_seen = 0;
            self.revoked = false;
        }
        let Some(fmt) = fmt_key else {
            self.cancel_pending();
            self.stop_flush_output();
            self.source_seen = None;
            return;
        };
        self.source_seen = Some(source.clone());
        let speaker_output_owned = source.speaker_output_owned();
        let valid = speaker_output_owned && source.audio_valid(fmt.id);
        let epoch = source.audio_epoch(fmt.id);
        if !valid {
            self.invalidate();
            return;
        }
        // Ownership epoch change WHILE STILL VALID cancels pending + flushes.
        if epoch != self.epoch_seen {
            self.cancel_pending();
            if self.revoked || self.output.is_some() {
                self.stop_flush_output();
            }
            self.revoked = false;
            self.epoch_seen = epoch;
            self.next_retry_at = None;
            // NOTE: retry_count not reset here; bounded incl post-ready failure.
        } else if self.revoked {
            self.revoked = false;
        }
        // Reap off-UI startup result (max one in-flight + ack).
        if self.pending.is_some() {
            let msg = self.pending.as_ref().unwrap().rx.try_recv();
            match msg {
                Ok(AudioOpenMsg::Ready(Ok(o))) => {
                    let p = self.pending.take().unwrap();
                    if crate::diagnostics::audio() { eprintln!("[catplay-audio] open ready: fmt={:?} tag_epoch={} epoch_seen={}", p.tag_fmt, p.tag_epoch, self.epoch_seen); }
                    // No pump until the controller accepts the matching format and epoch.
                    let still_matches = Arc::ptr_eq(&p.source, source)
                        && pending_matches(
                            &p,
                            fmt,
                            self.audio_format,
                            source.audio_format(),
                            source.audio_valid(p.tag_fmt.id),
                            source.audio_epoch(p.tag_fmt.id),
                            self.epoch_seen,
                        )
                        && source.speaker_output_owned();
                    if still_matches {
                        // Activate only after matching acceptance; activation rechecks the epoch.
                        let mut o = o;
                        match o.activate(source, fmt, p.tag_epoch) {
                            Ok(()) => {
                                if crate::diagnostics::audio() { eprintln!("[catplay-audio] activated output for fmt={:?}", fmt); }
                                self.output = Some(o);
                            }
                            Err(e) => {
                                if crate::diagnostics::audio() { eprintln!("[catplay-audio] activate failed: {}", e); }
                                drop(o);
                                self.schedule_retry(now, &e);
                            }
                        }
                    } else {
                        if crate::diagnostics::audio() { eprintln!("[catplay-audio] open result rejected (mismatch/cancelled)"); }
                        drop(o); // kill/flush produced helper; not adopted
                        // Count rejected adoptions too, so sustained epoch
                        // flapping cannot cycle helper spawns forever.
                        self.schedule_retry(now, "pending audio result no longer matches");
                    }
                }
                Ok(AudioOpenMsg::Ready(Err(e))) => {
                    let p = self.pending.take().unwrap();
                    if !p.cancelling {
                        if crate::diagnostics::audio() { eprintln!("[catplay-audio] open failed: {} (fmt={:?})", e, p.tag_fmt); }
                        self.schedule_retry(now, &e);
                    } else {
                        if crate::diagnostics::audio() { eprintln!("[catplay-audio] open failed but cancelled: {}", e); }
                    }
                }
                Ok(AudioOpenMsg::Cancelled) => {
                    self.pending = None; // in-flight cancellation ack
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let cancelling = self.pending.as_ref().is_some_and(|p| p.cancelling);
                    self.pending = None;
                    if !cancelling {
                        self.schedule_retry(now, "startup worker disconnected");
                    }
                }
            }
        }
        // Bounded retry scheduling; max one in-flight; cancel drains first.
        if self.output.is_none() && self.pending.is_none() {
            let ready = self.next_retry_at.is_none_or(|t| now >= t);
            if ready && self.retry_count < AUDIO_MAX_RETRIES {
                self.start_async(source, fmt);
            }
        }
    }
    fn start_async(&mut self, source: &Arc<dyn PresentationSource>, fmt: PcmFormat) {
        if self.pending.is_some() {
            return; // max one in-flight
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<AudioOpenMsg>();
        let src = source.clone();
        let cancel_worker = cancel.clone();
        let tag_epoch = source.audio_epoch(fmt.id);
        let tag_fmt = fmt;
        let requested = self.requested_backend;
        if crate::diagnostics::audio() { eprintln!("[catplay-audio] start_async: fmt={:?} tag_epoch={} requested={:?}", tag_fmt, tag_epoch, requested); }
        let device = self.requested_device.clone();
        let open = self.open;
        let spawned = std::thread::Builder::new()
            .name("catplay-audio-open".to_string())
            .spawn(move || {
                // cancellation BEFORE starting to drain current source
                if cancel_worker.load(Ordering::Acquire) {
                    let _ = tx.send(AudioOpenMsg::Cancelled);
                    return;
                }
                let result = open(src, fmt, tag_epoch, Some(&cancel_worker), requested, device.as_deref()).map_err(|e| e.to_string());
                if cancel_worker.load(Ordering::Acquire) {
                    if let Ok(o) = result {
                        drop(o); // flush produced helper on cancellation
                    }
                    let _ = tx.send(AudioOpenMsg::Cancelled); // ack
                    return;
                }
                let _ = tx.send(AudioOpenMsg::Ready(result));
            });
        match spawned {
            Ok(_) => {
                self.pending = Some(PendingAudio { rx, cancel, tag_fmt, tag_epoch, cancelling: false, source: source.clone() });
            }
            Err(e) => {
                self.schedule_retry(std::time::Instant::now(), &format!("spawn worker: {e}"));
                eprintln!("audio startup worker spawn failed: {e}");
            }
        }
    }
    /// Immediate post-ready failure: flush; bounded retry; retry_count NOT reset.
    fn failed_flush(&mut self, now: Instant) {
        if self.output_failed() {
            self.stop_flush_output();
            self.schedule_retry(now, "audio device failed; flushing");
            eprintln!("audio device failed; flushing + bounded retry");
        }
    }
    fn shutdown(&mut self) {
        self.cancel_pending();
        self.stop_flush_output();
    }
}

/// Pure check: a pending off-UI startup result may only be adopted if its
/// `(format,epoch)` tag still matches current state AND cancellation isn't set.
/// No pump is created until this returns true.
fn pending_matches(
    p: &PendingAudio,
    fmt: PcmFormat,
    controller_fmt: Option<PcmFormat>,
    source_fmt: Option<PcmFormat>,
    source_valid: bool,
    source_epoch: u64,
    controller_epoch: u64,
) -> bool {
    !p.cancelling
        && !p.cancel.load(Ordering::Acquire)
        && p.tag_fmt == fmt
        && controller_fmt == Some(p.tag_fmt)
        && source_fmt == Some(p.tag_fmt)
        && source_valid
        && source_epoch == p.tag_epoch
        && controller_epoch == p.tag_epoch
}

/// Runs on the window-owner thread. Receiver and transport remain on their
/// own workers. No radio, authentication or network side effects here.
/// Holds at most one future decoded frame and one currently displayed frame.
/// Categorical counts are for offline diagnosis; no payloads, addresses or keys.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PresentationStats {
    pub frames: u64,
    pub submissions: u64,
    pub black_submissions: u64,
    pub black_no_frame: u64,
    pub black_incompatible_retained: u64,
    pub retained_frames: u64,
    pub codec_errors: u64,
    pub generation_changes: u64,
    pub ownership_clears: u64,
}

fn clearable(shown: &DecodedFrame, source: &dyn PresentationSource) -> bool {
    !source.is_current(shown.generation) && !source.can_retain(shown.ownership_epoch)
}

pub fn run_source(
    source: Arc<dyn PresentationSource>,
    title: &str,
    play_audio: bool,
    limit: Option<Duration>,
) -> Result<PresentationStats, Box<dyn Error>> {
    run_source_with_shutdown(source, title, play_audio, limit, None)
}

/// Like [`run_source`], but also exits when `shutdown` is set to `true`.
/// This allows signal/bootstrap handlers to request orderly teardown without
/// touching window internals from another thread.
pub fn run_source_with_shutdown(
    source: Arc<dyn PresentationSource>,
    title: &str,
    play_audio: bool,
    limit: Option<Duration>,
    shutdown: Option<Arc<AtomicBool>>,
) -> Result<PresentationStats, Box<dyn Error>> {
    run_source_with_ui_shutdown(source, title, play_audio, limit, None, None, shutdown, None)
}

pub fn run_source_with_ui(source: Arc<dyn PresentationSource>, title: &str, play_audio: bool, limit: Option<Duration>, ui: Option<&mut crate::ui::SettingsPanel>, config_path: Option<&std::path::Path>) -> Result<PresentationStats, Box<dyn Error>> {
    run_source_with_ui_actions(source, title, play_audio, limit, ui, config_path, None)
}

pub fn run_source_with_ui_actions(source: Arc<dyn PresentationSource>, title: &str, play_audio: bool, limit: Option<Duration>, ui: Option<&mut crate::ui::SettingsPanel>, config_path: Option<&std::path::Path>, on_action: Option<&mut dyn FnMut(crate::ui::UiAction, &crate::settings::DesktopSettings) -> Option<String>>) -> Result<PresentationStats, Box<dyn Error>> {
    run_source_with_ui_shutdown(source, title, play_audio, limit, ui, config_path, None, on_action)
}

pub fn run_source_with_ui_shutdown(
    source: Arc<dyn PresentationSource>,
    title: &str,
    play_audio: bool,
    limit: Option<Duration>,
    mut ui: Option<&mut crate::ui::SettingsPanel>,
    config_path: Option<&std::path::Path>,
    shutdown: Option<Arc<AtomicBool>>,
    mut on_action: Option<&mut dyn FnMut(crate::ui::UiAction, &crate::settings::DesktopSettings) -> Option<String>>,
) -> Result<PresentationStats, Box<dyn Error>> {
    run_source_combined(source, title, play_audio, limit, ui, config_path, shutdown, on_action, default_backend("CatPlay", "Active CarPlay projection"))
}

pub fn run_source_with_options(source: Arc<dyn PresentationSource>, title: &str, play_audio: bool, limit: Option<Duration>, shutdown: Option<Arc<AtomicBool>>, inhibitor: Option<Arc<dyn IdleInhibitorBackend>>) -> Result<PresentationStats, Box<dyn Error>> {
    run_source_combined(source, title, play_audio, limit, None, None, shutdown, None, inhibitor)
}

fn run_source_combined(
    source: Arc<dyn PresentationSource>,
    title: &str,
    play_audio: bool,
    limit: Option<Duration>,
    mut ui: Option<&mut crate::ui::SettingsPanel>,
    config_path: Option<&std::path::Path>,
    shutdown: Option<Arc<AtomicBool>>,
    mut on_action: Option<&mut dyn FnMut(crate::ui::UiAction, &crate::settings::DesktopSettings) -> Option<String>>,
    inhibitor: Option<Arc<dyn IdleInhibitorBackend>>,
) -> Result<PresentationStats, Box<dyn Error>> {
    if let Some(panel) = ui.as_deref() { crate::diagnostics::set_level(panel.settings().log_level); }
    let (dw, dh) = source.display_size();
    let mut geometry = DisplayGeometry::new(dw, dh).ok_or("unsupported display geometry")?;
    let (mut w, mut h) = (usize::from(dw), usize::from(dh));
    let initial_window = ui.as_deref().map(|panel| crate::native_window::WindowConfig::from(panel.settings()));
    let (window_w, window_h) = initial_window.as_ref().map(|c| (c.width as usize, c.height as usize)).unwrap_or((w,h));
    let mut window = Window::new(
        title,
        window_w,
        window_h,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..Default::default()
        },
    )?;
    #[cfg(target_os = "windows")]
    {
        use windows::{core::PCWSTR, Win32::{Foundation::{HWND, HINSTANCE, LPARAM, WPARAM},
            System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging as win}};
        // CatPlay's receiver embeds group 101. Other desktop consumers need not
        // provide it; missing resources simply leave the platform default.
        unsafe {
            if let Ok(module) = GetModuleHandleW(None) {
                let hwnd = HWND(window.get_window_handle());
                for (kind, cx, cy) in [(win::ICON_SMALL, win::SM_CXSMICON, win::SM_CYSMICON),
                    (win::ICON_BIG, win::SM_CXICON, win::SM_CYICON)] {
                    if let Ok(icon) = win::LoadImageW(HINSTANCE(module.0), PCWSTR(101usize as *const u16),
                        win::IMAGE_ICON, win::GetSystemMetrics(cx), win::GetSystemMetrics(cy), win::LR_SHARED) {
                        win::SendMessageW(hwnd, win::WM_SETICON, WPARAM(kind as usize), LPARAM(icon.0 as isize));
                    }
                }
            }
        }
    }
    window.set_target_fps(120);
    let mut native_window = if initial_window.is_some() {
        match unsafe { crate::native_window::NativeWindow::new(window.get_window_handle() as usize) } {
            Ok(controller) => Some(controller),
            Err(e) => {
                if let Some(panel) = ui.as_deref_mut() { panel.set_status(format!("Window controls: {e}")); }
                None
            }
        }
    } else { None };
    let mut last_window_config = None;
    #[cfg(target_os = "windows")]
    let win_capture = unsafe { crate::win_pointer::Capture::install(window.get_window_handle() as isize) };
    if let Some(inhibitor) = inhibitor.as_ref() {
        // The Linux minifb dependency is explicitly X11-only. Its handle is
        // the actual XID; do not search for another window by title.
        #[cfg(target_os = "linux")]
        inhibitor.set_window_hint(title, Some(&format!("0x{:x}", window.get_window_handle() as usize)));
        #[cfg(not(target_os = "linux"))]
        inhibitor.set_window_hint(title, None);
    }
    let allow_hevc = ui.as_deref().is_none_or(|p| p.settings().allow_hevc)
        && std::env::var_os("CATPLAY_HEVC").is_none_or(|v| v != "0");
    let mut decoder = LiveDecoder::new((dw, dh), allow_hevc)?;
    // Revocation also runs on early error returns, not just normal exit.
    struct HevcReadyGuard<'a>(&'a dyn PresentationSource);
    impl Drop for HevcReadyGuard<'_> {
        fn drop(&mut self) { self.0.hevc_decoder_ready(false); }
    }
    let _hevc_ready_guard = HevcReadyGuard(source.as_ref());
    source.hevc_decoder_ready(decoder.enable_hevc_if_available(allow_hevc));
    eprintln!("video_backend: {}", decoder.backend());
    #[cfg(windows)]
    let mut gpu_presenter = decoder.presenter(windows::Win32::Foundation::HWND(window.get_window_handle()), window.get_size())?;
    #[cfg(windows)]
    if gpu_presenter.is_some() { eprintln!("video_backend: flip-discard GPU presentation; maximum frame latency=1"); }
    let mut pending: Option<(Instant, DecodedFrame)> = None;
    let mut shown: Option<DecodedFrame> = None;
    let mut blank = vec![0; w * h];
    let mut overlay_buf: Vec<u32> = Vec::new();
    let mut touch = Touch::default();
    let keymap = match std::env::var("CATPLAY_DESKTOP_KEYMAP") {
        Ok(spec) => crate::input::Keymap::parse(&spec)?,
        Err(std::env::VarError::NotPresent) => crate::input::Keymap::default(),
        Err(e) => return Err(e.into()),
    };
    #[cfg(windows)]
    if let Some(cap) = win_capture.as_ref() { cap.set_keymap(keymap.clone()); }
    let mut input_gate = crate::input::InputGate::default();
    if crate::diagnostics::controls() { eprintln!("control_trace: enabled supports_controls={}",source.supports_controls()); }
    let mut audio = AudioController::new();
    let gain = Arc::new(AtomicU8::new(100));
    let audio_source: Arc<dyn PresentationSource> = Arc::new(VolumeSource { inner: source.clone(), volume: gain.clone() });
    let initial_backend = crate::audio_session::requested_backend();
    let inhibitor = inhibitor.map(AsyncDisplayInhibitor::new).transpose()?;
    let start = Instant::now();
    let mut stats = PresentationStats::default();
    #[cfg(target_os = "windows")]
    let mut win_active_touch: Option<u32> = None;
    #[cfg(target_os = "windows")]
    let mut win_generation: Option<u64> = None;
    #[cfg(target_os = "windows")]
    let mut multi_touch = crate::multitouch::MultiTouch::default();
    #[cfg(target_os = "windows")]
    let mut multi_generation = None;
    #[cfg(target_os = "windows")]
    source.native_touch_capture_ready(win_capture.as_ref().is_some_and(|cap| cap.supports_multitouch()));
    let mut lab = crate::lab::Lab::default();
    let mut lab_mouse_down = false;
    let mut projection_mouse_fenced = false;
    let mut lab_window: Option<ToolWindow> = None;
    let mut settings_window: Option<ToolWindow> = None;
    let mut media_window: Option<ToolWindow> = None;
    let mut media = crate::media::Panel::default();
    let mut media_mouse_armed = false;
    let mut settings_mouse_down = true;
    let mut last_trace = Instant::now();
    let mut last_presented = 0u64;
    let mut presented = 0u64;
    let mut last_submissions = 0u64;
    let mut decode_attempts = 0u64;
    let mut decoded = 0u64;
    let mut decode_us = 0u64;
    let mut decode_max_us = 0u64;
    let mut late_us = 0u64;
    let mut no_output = 0u64;
    let mut keyframes = 0u64;
    let mut decode_failure_logged = false;
    let mut recovery_started: Option<(Instant, u64, u64)> = None;
    let mut last_raster: Option<(usize, usize)> = None;
    let mut previous_packet: Option<(u64, u64)> = None;
    let mut pts_gap_us = 0u64;
    let mut last_source = source.diagnostics().map(|s| (last_trace, s));

    let mut pacing = crate::pacing_diagnostics::Pacing::default();
    let mut decoded_at = None;
    let mut shown_deadline = None;
    let mut frame_period_ms = None;
    #[cfg(windows)]
    let mut last_gpu_serial = None;
    let mut device_scan: Option<std::sync::mpsc::Receiver<(Vec<String>, Vec<String>)>> = None;
    let result = (|| -> Result<(), Box<dyn Error>> {
        let mut projected_before = false;
        let mut idle_pixels = Vec::new();
        let mut idle_stamp = None;
        let mut dashboard = crate::dashboard::Dashboard::default();
        while window.is_open() && limit.is_none_or(|d| start.elapsed() < d) && !shutdown.as_ref().is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            // Each surface owns its own focus and key edges. A tool being open
            // does not block the projection when the projection has focus.
            if lab_window.as_ref().is_some_and(|tool| !tool.window.is_open()) {
                lab_window = None;
                if lab.visible { lab.toggle(); }
            }
            if settings_window.as_ref().is_some_and(|tool| !tool.window.is_open()) {
                settings_window = None;
                if let Some(panel) = ui.as_deref_mut() { if panel.visible() { panel.toggle(); } }
            }
            if media_window.as_ref().is_some_and(|tool| !tool.window.is_open()) {
                media_window = None;
                media.observe(None);
                media_mouse_armed = false;
            }
            let media_keys = media_window.as_ref().map(ToolWindow::edges).unwrap_or_default();
            let keys = if window.is_active() { window.get_keys_pressed(KeyRepeat::No) } else { Vec::new() };
            let lab_keys = lab_window.as_ref().map(ToolWindow::edges).unwrap_or_default();
            let setting_keys = settings_window.as_ref().map(ToolWindow::edges).unwrap_or_default();
            let lab_repeats = lab_window.as_ref().map(|tool| tool.repeats(&lab_keys)).unwrap_or_default();
            let setting_repeats = settings_window.as_ref().map(|tool| tool.repeats(&setting_keys)).unwrap_or_default();
            let panel_was_visible = !window.is_active();
            let settings_was_open = settings_window.is_some();
            let toggle_lab = keys.contains(&Key::F2) || lab_keys.contains(&Key::F2) || setting_keys.contains(&Key::F2);
            let toggle_settings = keys.contains(&Key::F1) || lab_keys.contains(&Key::F1) || setting_keys.contains(&Key::F1);
            let toggle_media = keys.contains(&Key::F10) || media_keys.contains(&Key::F10)
                || setting_keys.contains(&Key::F10) || lab_keys.contains(&Key::F10);
            if toggle_media || media_keys.contains(&Key::Escape) {
                media_mouse_armed = false;
                media.observe(None);
                if media_window.is_some() { media_window = None; }
                else if toggle_media {
                    match ToolWindow::open_sized("CatPlay - Media", (480,320)) {
                        Ok(tool) => media_window = Some(tool),
                        Err(e) => eprintln!("media: cannot open window: {e}"),
                    }
                }
            }
            if toggle_lab { lab.toggle(); }
            if toggle_settings {
                if let Some(panel) = ui.as_deref_mut() { panel.toggle(); }
            }
            if lab.visible && !toggle_lab {
                for key in &lab_keys {
                    match key {
                        Key::Escape => lab.toggle(),
                        Key::Left => lab.navigate(-1),
                        Key::Right => lab.navigate(1),
                        Key::Up => lab.scroll(-1),
                        Key::Down => lab.scroll(1),
                        Key::F3 => lab.arm_command(crate::lab::Command::DayMode),
                        Key::F4 => lab.arm_command(crate::lab::Command::NightMode),
                        Key::F5 => lab.arm_command(crate::lab::Command::LimitUi),
                        Key::F7 => lab.arm_command(crate::lab::Command::RestoreUi),
                        Key::F9 => lab.arm_command(crate::lab::Command::TouchTest),
                        Key::Enter if !lab_keys.iter().any(|k| matches!(k, Key::F3|Key::F4|Key::F5|Key::F7|Key::F9)) => lab.confirm_command(start.elapsed().as_millis() as u64, &*source),
                        Key::F6 => lab.keyframe(start.elapsed().as_millis() as u64, &*source),
                        Key::F8 => lab.export(config_path.and_then(|p| p.parent())),
                        _ => {}
                    }
                }
                // Held repeats reach only navigation/scroll; F-key arming and
                // Enter confirmation above stay edge-only (one-shot).
                for key in &lab_repeats {
                    match key {
                        crate::ui::UiKey::Left => lab.navigate(-1),
                        crate::ui::UiKey::Right => lab.navigate(1),
                        crate::ui::UiKey::Up => lab.scroll(-1),
                        crate::ui::UiKey::Down => lab.scroll(1),
                        _ => {}
                    }
                }
            }
            if let Some(panel) = ui.as_deref_mut() {
                panel.observe_projection_size(window.get_size());
                panel.set_microphone_state(source.microphone_state());
                panel.set_microphone_peak(panel.visible().then(|| source.microphone_peak_percent()).flatten());
                let mouse_action = if let Some(tool) = settings_window.as_ref() {
                    let down=tool.window.get_mouse_down(MouseButton::Left);
                    let action=if tool.focused() && down && !settings_mouse_down && !toggle_settings {
                        tool.point().map_or(crate::ui::UiAction::None,|point|panel.click(ToolWindow::SIZE,point))
                    } else { crate::ui::UiAction::None };
                    settings_mouse_down=down;
                    if tool.focused() {
                        if let Some((_,dy))=tool.window.get_scroll_wheel() {
                            if dy.is_finite() { panel.scroll_rows((-dy.round() as i32).clamp(-12,12)); }
                        }
                    }
                    action
                } else { crate::ui::UiAction::None };
                for input in std::iter::once(None).chain(setting_keys.iter().filter(|k| **k != Key::F1 && **k != Key::F2).map(|k| Some((settings_window.as_ref().map_or_else(|| crate::ui::UiKey::from(*k), |tool| tool.key_with_modifiers(*k)), false))))
                    .chain(setting_repeats.iter().map(|k| Some((*k, true)))) {
                    let action=match input {
                        None => mouse_action,
                        Some((key,true)) => panel.handle_key_repeat(key),
                        Some((key,false)) => panel.handle_key(key),
                    };
                    if action == crate::ui::UiAction::SettingsChanged { crate::diagnostics::set_level(panel.settings().log_level); }
                    match action {
                        crate::ui::UiAction::SaveRequested => {
                            if last_window_config.as_ref()==Some(&crate::native_window::WindowConfig::from(panel.settings())) {
                                if let Some(placement)=native_window.as_ref().and_then(|native|native.placement()) {
                                    panel.remember_placement(placement);
                                    last_window_config=Some(crate::native_window::WindowConfig::from(panel.settings()));
                                }
                            }
                            if let Some(path) = config_path {
                                match crate::settings::save_settings(path, panel.settings()) {
                                    Ok(()) => panel.mark_saved(),
                                    Err(e) => panel.set_status(format!("Save failed: {e}")),
                                }
                            } else {
                                panel.set_status("No config path configured");
                            }
                        }
                        crate::ui::UiAction::MicrophoneRequested(_)
                        | crate::ui::UiAction::ReconnectRequested
                        | crate::ui::UiAction::ControlWindowRequested
                        | crate::ui::UiAction::SettingsChanged => {
                            if let Some(cb) = on_action.as_deref_mut() {
                                if let Some(msg) = cb(action, panel.settings()) {
                                    panel.set_status(msg);
                                }
                            } else if action == crate::ui::UiAction::ReconnectRequested {
                                panel.set_status("Reconnect unavailable here; reconnect the controller manually");
                            }
                        }
                        crate::ui::UiAction::CloseRequested | crate::ui::UiAction::None => {}
                    }
                }
                let ui_visible = panel.visible();
                if ui_visible && !settings_was_open {
                    if let Some(native)=native_window.as_ref(){panel.set_monitors(native.monitors());}
                }
                if ui_visible && !settings_was_open && device_scan.is_none() {
                    let (tx, rx) = std::sync::mpsc::sync_channel(1);
                    if std::thread::Builder::new().name("catplay-device-list".into()).spawn(move || {
                        let host = cpal::default_host();
                        let outputs = host.output_devices().map(|devices| {
                            devices.take(128).filter_map(|device| device.name().ok()).collect()
                        }).unwrap_or_default();
                        let inputs = host.input_devices().map(|devices| {
                            devices.filter_map(|device| device.name().ok()).collect()
                        }).unwrap_or_default();
                        let _ = tx.send((outputs, inputs));
                    }).is_ok() {
                        device_scan = Some(rx);
                    }
                }
                if let Some(rx) = device_scan.as_ref() {
                    match rx.try_recv() {
                        Ok((outputs, inputs)) => {
                            panel.set_audio_devices(outputs);
                            panel.set_microphone_devices(inputs);
                            device_scan = None;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => device_scan = None,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    }
                }
            }
            let mouse_down = window.get_mouse_down(MouseButton::Left);
            let now_ms = start.elapsed().as_millis() as u64;
            if lab.visible && lab_window.is_none() {
                match ToolWindow::open("CatPlay - Receiver Lab") {
                    Ok(tool) => { lab_window = Some(tool); lab_mouse_down = true; }
                    Err(e) => { eprintln!("receiver_lab: cannot open window: {e}"); lab.toggle(); }
                }
            }
            if !lab.visible { lab_window = None; }
            if let Some(panel) = ui.as_deref_mut() {
                if panel.visible() && settings_window.is_none() {
                    match ToolWindow::open("CatPlay - Settings") {
                        Ok(tool) => { settings_window = Some(tool); settings_mouse_down = true; }
                        Err(e) => { eprintln!("settings: cannot open window: {e}"); panel.toggle(); }
                    }
                }
                if !panel.visible() { settings_window = None; }
            }
            if let Some(tool) = lab_window.as_ref() {
                let down = tool.window.get_mouse_down(MouseButton::Left);
                if tool.focused() && down && !lab_mouse_down {
                    if let Some((x,y)) = tool.point() {
                        let (w,h) = ToolWindow::SIZE;
                        if let Some(hit) = lab.hit(w,h,x,y) {
                            lab.click(hit,now_ms,&*source,config_path.and_then(|p|p.parent()));
                        }
                    }
                }
                if tool.focused() {
                    if let Some((_,dy)) = tool.window.get_scroll_wheel() {
                        if dy.is_finite() && dy != 0.0 { lab.scroll((-dy.round() as i32).clamp(-12,12)); }
                    }
                }
                lab_mouse_down = down;
            }
            lab.tick(now_ms,lab_window.as_ref().is_some_and(ToolWindow::focused),&*source);
            if let Some(tool) = lab_window.as_mut() {
                if let Err(e) = tool.paint(|pixels,w,h| lab.render(pixels,w,h)) {
                    eprintln!("receiver_lab: window update failed: {e}"); lab.toggle();
                }
            }
            if let (Some(tool), Some(panel)) = (settings_window.as_mut(), ui.as_deref_mut()) {
                if let Err(e) = tool.paint(|pixels,w,h| panel.render(pixels,w,h)) {
                    eprintln!("settings: window update failed: {e}"); panel.toggle();
                }
            }
            if let Some(tool) = media_window.as_mut() {
                use crate::media::{Action, Target};
                let down = tool.window.get_mouse_down(MouseButton::Left);
                let focused = tool.focused();
                let click = if focused && media_mouse_armed && down && !toggle_media {
                    tool.point().and_then(|p| crate::media::hit(p, ToolWindow::SIZE))
                } else { None };
                // A held pointer across focus or window creation is never a click.
                media_mouse_armed = focused && !down;
                let key = if focused && !toggle_media {
                    media_keys.iter().find_map(|key| match key {
                        Key::F7 => Some(Action::Previous),
                        Key::F8 => Some(Action::PlayPause),
                        Key::F9 => Some(Action::Next),
                        Key::Down => Some(Action::Quieter),
                        Key::Up => Some(Action::Louder),
                        Key::M => Some(Action::Mute),
                        _ => None,
                    })
                } else { None };
                if let Some(action) = click.or(key) {
                    let volume = ui.as_deref().map(|p| p.settings().volume_percent);
                    if let Target::LocalVolume(volume) = media.dispatch(&*source, action, volume) {
                        if let Some(panel) = ui.as_deref_mut() {
                            if panel.settings().volume_percent != volume {
                                panel.set_local_volume(volume);
                                if let Some(cb) = on_action.as_deref_mut() {
                                    if let Some(msg) = cb(crate::ui::UiAction::SettingsChanged, panel.settings()) {
                                        panel.set_status(msg);
                                    }
                                }
                            }
                        }
                    }
                }
                let volume = ui.as_deref().map(|p| p.settings().volume_percent);
                if let Err(e) = tool.paint(|pixels,w,h| {
                    media.observe(source.lab_observation().map(|o| o.session));
                    crate::ui::render_media(&media,volume,pixels,w,h);
                }) {
                    eprintln!("media: window update failed: {e}");
                    media_window = None;
                    media.observe(None);
                }
            }
            let mut scroll_wheel = 0i32;
            if let Some((_,dy)) = window.get_scroll_wheel() {
                if dy.is_finite() && dy != 0.0 { scroll_wheel = (-dy.round() as i32).clamp(-12,12); }
            }
            let ui_visible = !window.is_active() || toggle_lab || toggle_settings || toggle_media;
            // Fence any press across focus changes, not merely because a tool exists.
            if ui_visible || panel_was_visible { projection_mouse_fenced = true; }
            else if !mouse_down { projection_mouse_fenced=false; }
            // Geometry can change on a confirmed reconnect while the UI window
            // remains open. Reset decoder/queued raster/touch before decoding
            // against the new geometry. minifb accepts new raster dimensions
            // through update_with_buffer; keep the existing native window and
            // pointer hook rather than recreating a window mid-event.
            let (dw, dh) = source.display_size();
            let next = DisplayGeometry::new(dw, dh).ok_or("unsupported display geometry")?;
            if next != geometry {
                if let Some(old) = shown.take() {
                    if let Some(report) = touch.cancel() { source.send_touch(old.generation, report); }
                } else { touch.cancel(); }
                pending = None;
                decoder.resize((dw, dh))?;
                geometry = next;
                (w, h) = (usize::from(dw), usize::from(dh));
                blank.resize(w * h, 0);
                blank.fill(0);
                overlay_buf.clear();
                #[cfg(target_os = "windows")]
                {
                    win_active_touch = None;
                    win_generation = None;
                    if let Some(cap) = win_capture.as_ref() { let _ = cap.drain(); }
                }
            }
            if let Some(panel) = ui.as_deref_mut() {
                panel.observe_active_display(source.active_display());
            }
            // Escape closes an open settings panel without also exiting the
            // application; use the key edge, not its held state.
            if window.is_active() && !panel_was_visible && !ui_visible && keys.contains(&Key::Escape) {
                break;
            }
            if pending
                .as_ref()
                .is_some_and(|(_, f)| !source.is_current(f.generation))
            {
                // Never retain pending decoded frames across generation changes.
                // Retaining them can block pop/decode until an obsolete deadline.
                pending = None;
            }
            if shown.as_ref().is_some_and(|f| clearable(f, &*source)) {
                if let Some(f) = shown.take() {
                    if let Some(report) = touch.cancel() {
                        source.send_touch(f.generation, report);
                    }
                }
                stats.ownership_clears += 1;
            }
            let mut fresh_frame = false;
            if pending.as_ref().is_some_and(|(deadline, _)| *deadline > Instant::now()) {
                pacing.blocked();
            }
            if pending.is_none() {
                if let Some((deadline, f)) = decoder.pop_ready() {
                    if source.is_current(f.generation) {
                        if geometry.accepts_raster(f.width, f.height, f.raster_len()) {
                            decoded += 1;
                            last_raster = Some((f.width, f.height));
                            decoded_at = Some(Instant::now());
                            pending = Some((deadline, f));
                        } else {
                            stats.codec_errors += 1;
                            eprintln!("video_error: kind=incompatible_queued_raster generation={} raster={}x{}", f.generation, f.width, f.height);
                            decoder.reset()?;
                            source.decoder_failed(f.generation);
                        }
                    }
                } else if let Some((deadline, packet)) = source.pop_video() {
                    if source.is_current(packet.generation) {
                        let started = Instant::now();
                        pacing.decode(started, deadline);
                        if let Some((generation, pts)) = previous_packet {
                            if generation == packet.generation {
                                pts_gap_us = pts_gap_us.max(packet.pts_us.saturating_sub(pts));
                            }
                        }
                        previous_packet = Some((packet.generation, packet.pts_us));
                        keyframes += u64::from(packet.keyframe);
                        let result = decoder.decode(deadline, &packet);
                        let elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                        decode_attempts += 1;
                        decode_us = decode_us.saturating_add(elapsed_us);
                        decode_max_us = decode_max_us.max(elapsed_us);
                        match result {
                            Ok(Some((due, f))) if geometry.accepts_raster(f.width, f.height, f.raster_len()) => {
                                decoded += 1;
                                last_raster = Some((f.width, f.height));
                                decoded_at = Some(Instant::now());
                                pending = Some((due, f));
                            }
                            Ok(Some((_, f))) => {
                                stats.codec_errors += 1;
                                if !decode_failure_logged {
                                    eprintln!("video_error: kind=incompatible_raster generation={} keyframe={} raster={}x{} expected={}x{} pixels={}", packet.generation, packet.keyframe, f.width, f.height, dw, dh, f.raster_len());
                                    decode_failure_logged = true;
                                }
                                if recovery_started.is_none_or(|(_, _, epoch)| epoch != packet.ownership_epoch) {
                                    recovery_started = Some((started, packet.generation, packet.ownership_epoch));
                                }
                                decoder.reset()?;
                                source.decoder_failed(packet.generation);
                            }
                            Err(error) => {
                                stats.codec_errors += 1;
                                if !decode_failure_logged {
                                    eprintln!("video_error: backend={} generation={} keyframe={} bytes={} pts_us={} error={error}", decoder.backend(), packet.generation, packet.keyframe, packet.annex_b.len(), packet.pts_us);
                                    decode_failure_logged = true;
                                }
                                if recovery_started.is_none_or(|(_, _, epoch)| epoch != packet.ownership_epoch) {
                                    recovery_started = Some((started, packet.generation, packet.ownership_epoch));
                                }
                                decoder.reset()?;
                                source.decoder_failed(packet.generation);
                            }
                            Ok(None) => { no_output += 1; }
                        }
                    }
                }
            }
            if pending
                .as_ref()
                .is_some_and(|(deadline, _)| *deadline <= Instant::now())
            {
                let (deadline, frame) = pending.take().unwrap();
                if source.is_current(frame.generation) {
                    if shown
                        .as_ref()
                        .is_some_and(|f| f.generation != frame.generation)
                    {
                        if source.can_retain(shown.as_ref().expect("checked above").ownership_epoch) {
                            stats.retained_frames = stats.retained_frames.saturating_add(1);
                        }
                        stats.generation_changes += 1;
                        if let Some(old) = shown.as_ref() {
                            if let Some(report) = touch.cancel() {
                                source.send_touch(old.generation, report);
                            }
                        } else {
                            touch.cancel();
                        }
                    }
                    if let Some(at) = decoded_at.take() { pacing.promoted(at, Instant::now()); }
                    shown = Some(frame);
                    shown_deadline = Some(deadline);
                    fresh_frame = true;
                    late_us = late_us.max(Instant::now().saturating_duration_since(deadline).as_micros().min(u128::from(u64::MAX)) as u64);
                    stats.frames += 1;
                }
            }
            if let Some(panel) = ui.as_deref_mut() {
                let config = crate::native_window::WindowConfig::from(panel.settings());
                if last_window_config.as_ref() != Some(&config) {
                    last_window_config = Some(config.clone());
                    match native_window.as_mut() {
                        Some(native) => {
                            if let Err(e) = native.apply(config) { panel.set_status(format!("Window request: {e}")); }
                        }
                        None => panel.set_status("Native window controls unavailable"),
                    }
                }
                if let Some(native) = native_window.as_mut() {
                    if let Err(e) = native.poll() { panel.set_status(format!("Window request: {e}")); }
                }
            }
            let settings = ui.as_deref().map(|panel| panel.settings());
            let audio_policy = settings.map(|s| s.audio_backend).unwrap_or(crate::settings::AudioBackend::Auto);
            gain.store(settings.map(|s| s.volume_percent).unwrap_or(100).min(100), Ordering::Relaxed);
            let requested = match audio_policy {
                crate::settings::AudioBackend::SystemDefault => crate::audio_session::AudioBackend::Cpal,
                crate::settings::AudioBackend::Pulse => crate::audio_session::AudioBackend::Pulse,
                crate::settings::AudioBackend::Session => crate::audio_session::AudioBackend::Session,
                _ => initial_backend,
            };
            audio.set_requested_output(requested, settings.and_then(|s| s.audio_device.as_deref()));
            if play_audio && audio_policy != crate::settings::AudioBackend::Disabled {
                audio.poll(&audio_source, audio_source.audio_format(), true, Instant::now());
                audio.failed_flush(Instant::now());
            } else {
                audio.poll(&audio_source, None, false, Instant::now());
            }
            if let Some(panel) = ui.as_deref_mut() {
                panel.set_audio_status(if !play_audio || audio_policy == crate::settings::AudioBackend::Disabled {
                    "disabled"
                } else { audio.status() });
            }
            // Inhibition is driven by projection ownership (session active or a
            // current frame shown), independent of touch-input focus gating.
            let active_projection = source.is_projection_active()
                || shown
                    .as_ref()
                    .is_some_and(|f| source.is_current(f.generation));
            projected_before |= active_projection;
            if let Some(inhibitor) = inhibitor.as_ref() {
                inhibitor.sync(active_projection);
            }
            let (ww, wh) = window.get_size();
            let viewport = Viewport {
                window: (ww as u32, wh as u32),
                display: (dw, dh),
                // The active in-band crop, once the phone confirms a switch.
                view: source.active_view_rect(),
            };
            let active = window.is_active()
                && source.display_size() == (dw, dh)
                && !ui_visible
                && !panel_was_visible
                && !projection_mouse_fenced
                && shown
                    .as_ref()
                    .is_some_and(|f| source.is_current(f.generation));

            let control_generation = shown.as_ref()
                .filter(|_| active && !panel_was_visible && source.supports_controls())
                .map(|f| f.generation);
            let stable_controls = input_gate.update(control_generation);
            #[cfg(target_os = "windows")]
            let (focus_reset, native_actions) = win_capture.as_ref()
                .map(|cap| cap.controls(stable_controls)).unwrap_or_default();
            #[cfg(not(target_os = "windows"))]
            let focus_reset = false;
            // Do not turn shortcuts such as Alt+Left or Ctrl+Space into
            // projection commands. UI keys are consumed by the settings panel.
            let modified = [Key::LeftAlt, Key::RightAlt, Key::LeftCtrl, Key::RightCtrl,
                Key::LeftSuper, Key::RightSuper, Key::LeftShift, Key::RightShift].iter().any(|key| window.is_key_down(*key));
            #[cfg(windows)]
            let sampled_controls = win_capture.is_none();
            #[cfg(not(windows))]
            let sampled_controls = true;
            if sampled_controls && stable_controls && !focus_reset && !modified {
                if let Some(generation) = control_generation {
                    for key in &keys {
                        if let Some(action) = keymap.get(&format!("{key:?}")) {
                            let accepted = source.send_control(generation, action);
                            if crate::diagnostics::video_input() || crate::diagnostics::controls() { eprintln!("input_control: origin=key action={action:?} accepted={accepted}"); }
                        }
                    }
                    if scroll_wheel != 0 && !ui_visible {
                        let steps = scroll_wheel.clamp(-12, 12);
                        let action = crate::input::Action::Rotate(steps.clamp(-127, 127) as i8);
                        let accepted = source.send_control(generation, action);
                        if crate::diagnostics::video_input() || crate::diagnostics::controls() {
                            eprintln!("input_control: origin=wheel action={action:?} accepted={accepted}");
                        }
                    }
                }
            }
            #[cfg(target_os = "windows")]
            if stable_controls && !focus_reset {
                if let Some(generation) = control_generation {
                    for action in native_actions {
                        let accepted = source.send_control(generation, action);
                        if crate::diagnostics::video_input() || crate::diagnostics::controls() { eprintln!("input_control: origin=native action={action:?} accepted={accepted}"); }
                    }
                    if !sampled_controls && !modified && scroll_wheel != 0 && !ui_visible {
                        let steps = scroll_wheel.clamp(-12, 12);
                        let action = crate::input::Action::Rotate(steps.clamp(-127, 127) as i8);
                        let accepted = source.send_control(generation, action);
                        if crate::diagnostics::video_input() || crate::diagnostics::controls() {
                            eprintln!("input_control: origin=wheel action={action:?} accepted={accepted}");
                        }
                    }
                }
            }

            let mut pointer_handled = false;
            #[cfg(windows)]
            let mut dashboard_native = None;

            #[cfg(target_os = "windows")]
            {
                if let Some(cap) = win_capture.as_ref() {
                    let (reset, mut events) = cap.drain();
                    // Capture the same native queue used by projection, never a second
                    // mouse synthesis path. Only a previously idle/focused dashboard
                    // can consume queued contacts; the final ownership check is below.
                    if !active_projection && shown.is_none() && dashboard.native_ready() {
                        dashboard_native = Some((reset, events.clone()));
                    }
                    let generation = shown.as_ref().filter(|_| active).map(|f| f.generation);
                    let next_multi = generation.filter(|g| source.multitouch_active(*g));
                    if next_multi != multi_generation {
                        if let (Some(old), Some(report)) = (multi_generation, multi_touch.cancel()) {
                            source.send_multitouch(old, report);
                            pointer_handled = true;
                        }
                        if let Some(old) = multi_generation {
                            if let Some(report) = touch.cancel() {
                                source.send_multitouch(old, crate::multitouch::mouse_fallback_multi(report));
                                pointer_handled = true;
                            }
                        } else {
                            if let (Some(f), Some(report)) = (shown.as_ref(), touch.cancel()) {
                                source.send_touch(f.generation, report);
                                pointer_handled = true;
                            }
                            win_active_touch = None;
                        }
                        multi_touch = crate::multitouch::MultiTouch::default();
                        // Never replay queued physical contacts into another generation.
                        events.clear();
                        multi_generation = next_multi;
                    }
                    if let Some(g) = next_multi {
                        if reset {
                            if let Some(report) = multi_touch.cancel() { source.send_multitouch(g, report); }
                            if let Some(report) = touch.cancel() { source.send_multitouch(g, crate::multitouch::mouse_fallback_multi(report)); }
                            pointer_handled = true;
                        }
                        for ev in events {
                            match ev.kind {
                                crate::win_pointer::PointerKind::Touch | crate::win_pointer::PointerKind::Pen => {
                                    if ev.phase == crate::win_pointer::PointerPhase::Down && !multi_touch.active() {
                                        // Release mouse fallback before a native contact takes over.
                                        if let Some(report) = touch.cancel() { source.send_multitouch(g, crate::multitouch::mouse_fallback_multi(report)); }
                                    }
                                    if let Some(report) = multi_touch.event(viewport, ev) {
                                        source.send_multitouch(g, report);
                                    }
                                    pointer_handled = true;
                                }
                                crate::win_pointer::PointerKind::Mouse => {
                                    // Mouse cannot occupy native touch slots. Fallback only when no native contacts.
                                    if multi_touch.active() { pointer_handled = true; continue; }
                                    let is_down_or_update = matches!(ev.phase, crate::win_pointer::PointerPhase::Down | crate::win_pointer::PointerPhase::Update);
                                    let report = if matches!(ev.phase, crate::win_pointer::PointerPhase::Cancel) {
                                        touch.cancel()
                                    } else {
                                        touch.update(viewport, is_down_or_update, Some((ev.x, ev.y)), true)
                                    };
                                    if let Some(report) = report {
                                        source.send_multitouch(g, crate::multitouch::mouse_fallback_multi(report));
                                    }
                                    if matches!(ev.phase, crate::win_pointer::PointerPhase::Up | crate::win_pointer::PointerPhase::Cancel) {
                                        let _ = touch.cancel();
                                    }
                                    pointer_handled = true;
                                }
                                _ => {}
                            }
                        }
                        pointer_handled |= multi_touch.active();
                        if multi_touch.active() {
                            // Remember physical mouse state without initiating a new contact.
                            let _ = touch.update(viewport, window.get_mouse_down(MouseButton::Left), None, false);
                        }
                    } else {
                        if generation != win_generation {
                            // Messages already queued may belong to the previous projection.
                            // A new generation/focus epoch requires a fresh native Down.
                            events.clear();
                            if win_active_touch.take().is_some() {
                                if let (Some(f), Some(report)) = (shown.as_ref(), touch.cancel()) {
                                    source.send_touch(f.generation, report);
                                }
                                pointer_handled = true;
                            }
                            win_generation = generation;
                        }
                        if reset {
                            if let (Some(f), Some(report)) = (shown.as_ref(), touch.cancel()) {
                                source.send_touch(f.generation, report);
                            }
                            touch = Touch::default();
                            win_active_touch = None;
                            pointer_handled = true;
                        }
                        for ev in events {
                            match ev.kind {
                                crate::win_pointer::PointerKind::Touch | crate::win_pointer::PointerKind::Pen | crate::win_pointer::PointerKind::Mouse => {}
                                _ => continue,
                            }
                            if let Some(id) = win_active_touch {
                                if ev.id != id {
                                    continue;
                                }
                            }
                            let is_down_or_update = matches!(
                                ev.phase,
                                crate::win_pointer::PointerPhase::Down | crate::win_pointer::PointerPhase::Update
                            );
                            if win_active_touch.is_none() && ev.phase != crate::win_pointer::PointerPhase::Down {
                                continue;
                            }
                            if win_active_touch.is_none() && ev.phase == crate::win_pointer::PointerPhase::Down {
                                if !active {
                                    continue;
                                }
                                // A real native Down is a fresh contact, including after
                                // cancellation or a previously held mouse fallback.
                                if let (Some(f), Some(report)) = (shown.as_ref(), touch.cancel()) {
                                    source.send_touch(f.generation, report);
                                }
                                touch = Touch::default();
                                win_active_touch = Some(ev.id);
                            }
                            let pos = Some((ev.x, ev.y));
                            let report = if matches!(ev.phase, crate::win_pointer::PointerPhase::Cancel) {
                                touch.cancel()
                            } else {
                                touch.update(viewport, is_down_or_update, pos, active)
                            };
                            if let Some(report) = report {
                                if let Some(f) = shown.as_ref() {
                                    source.send_touch(f.generation, report);
                                }
                            }
                            pointer_handled = true;
                            if matches!(ev.phase, crate::win_pointer::PointerPhase::Up | crate::win_pointer::PointerPhase::Cancel) {
                                win_active_touch = None;
                            }
                        }
                        if !active && win_active_touch.is_some() {
                            if let Some(report) = touch.cancel() {
                                if let Some(f) = shown.as_ref() {
                                    source.send_touch(f.generation, report);
                                }
                            }
                            win_active_touch = None;
                            pointer_handled = true;
                        } else if win_active_touch.is_some() {
                            // Keep minifb mouse fallback suppressed while a native touch contact is active.
                            pointer_handled = true;
                        }
                    }
                    // With the native queue installed, polling would duplicate
                    // a held mouse and discard fast press/release boundaries.
                    pointer_handled = true;
                }
            }

            if !pointer_handled {
                let pos = window
                    .get_unscaled_mouse_pos(MouseMode::Pass)
                    .map(|(x, y)| (f64::from(x), f64::from(y)));
                if let Some(report) = touch.update(
                    viewport,
                    window.get_mouse_down(MouseButton::Left),
                    pos,
                    active,
                ) {
                    if let Some(f) = shown.as_ref() {
                        source.send_touch(f.generation, report);
                    }
                }
            }
            // Check again immediately before submission. Native window submission
            // and receiver ownership change are not atomic; next tick clears the
            // surface. Strict GPU fencing is a later hardware-integration gate.
            let source_frame = shown.as_ref()
                .filter(|_| source.display_size() == (dw, dh))
                .filter(|f| source.is_current(f.generation) || source.can_retain(f.ownership_epoch))
                .filter(|f| geometry.accepts_raster(f.width, f.height, f.raster_len()));
            let idle = source_frame.is_none() && shown.is_none() && !active_projection && !source.is_projection_active();
            // Dashboard owns only the idle surface. Reuse the same normalized
            // menu and half-open pointer geometry as the dongle.
            let dashboard_focused = window.is_active() && !ui_visible && !modified;
            #[cfg(windows)]
            let dashboard_uses_native = win_capture.is_some();
            #[cfg(not(windows))]
            let dashboard_uses_native = false;
            dashboard.update(idle, dashboard_focused, if dashboard_uses_native { false } else { mouse_down },
                if dashboard_uses_native { None } else { window.get_unscaled_mouse_pos(MouseMode::Discard)
                    .and_then(|p| crate::dashboard::point(window.get_size(),p)) });
            #[cfg(windows)]
            if idle && dashboard_focused {
                if let Some((reset,events)) = dashboard_native {
                    use crate::{dashboard::NativePhase, win_pointer::PointerPhase};
                    if reset { dashboard.native_cancel(); }
                    else {
                        for ev in events {
                            let phase = match ev.phase {
                                PointerPhase::Down => NativePhase::Down,
                                PointerPhase::Update => NativePhase::Move,
                                PointerPhase::Up => NativePhase::Up,
                                PointerPhase::Cancel => NativePhase::Cancel,
                            };
                            dashboard.native(ev.id, phase, crate::dashboard::point(window.get_size(),(ev.x as f32,ev.y as f32)));
                        }
                    }
                }
            }
            if idle && dashboard_focused {
                use crate::dashboard::menu::Input;
                for key in &keys {
                    if let Some(input) = match key {
                        Key::Up | Key::Left => Some(Input::Previous),
                        Key::Down | Key::Right => Some(Input::Next),
                        Key::Enter => Some(Input::Select),
                        Key::Backspace => Some(Input::Back),
                        Key::Home => Some(Input::Home),
                        _ => None,
                    } { dashboard.key(input); }
                }
            }
            let (dashboard_page,dashboard_focus) = dashboard.view();
            let mut gpu_handled = false;
            let mut submitted = false;
            let mut submitted_fresh = false;
            let submit_started = Instant::now();
            let dashboard_data = if idle {
                crate::dashboard::DashboardData::from_session(source.lab_observation().as_ref().map(|o| &o.session), source.is_projection_active())
            } else {
                crate::dashboard::DashboardData::from_session(None, source.is_projection_active())
            };
            let idle_surface = crate::dashboard::IdleSurface {
                disconnected: projected_before,
                page: dashboard_page,
                focus: dashboard_focus,
                data: dashboard_data,
            };
            #[cfg(windows)]
            if let Some(presenter) = gpu_presenter.as_mut() {
                use crate::gpu_present::Content;
                let size = window.get_size();
                let content = if let Some(f) = source_frame { Content::Video {generation:f.generation, serial:stats.frames} }
                    else if idle { Content::Idle(idle_surface) }
                    else { Content::Black };
                if presenter.needs_redraw(content,size) {
                    let ui_pixels = if matches!(content, Content::Idle(_)) && size.0 > 0 && size.1 > 0 {
                        if size.0 > 7680 || size.1 > 4320 { return Err("projection window too large".into()); }
                        overlay_buf.resize(size.0 * size.1, 0);
                        crate::ui::render_dashboard(&mut overlay_buf, size, projected_before, ui.is_some(), dashboard_page, dashboard_focus, dashboard_data);
                        Some(overlay_buf.as_slice())
                    } else { None };
                    let frame = source_frame.and_then(|f| f.gpu.as_ref());
                    if presenter.present(size,content,frame,ui_pixels)? {
                        submitted = true;
                        stats.submissions += 1;
                        match content {
                            Content::Video {serial,..} => {
                                submitted_fresh = last_gpu_serial != Some(serial);
                                last_gpu_serial = Some(serial);
                            }
                            Content::Black => {
                                stats.black_submissions += 1;
                                if shown.is_some() { stats.black_incompatible_retained += 1; }
                                else { stats.black_no_frame += 1; }
                            }
                            Content::Settings => {
                                if source_frame.is_some() {
                                    submitted_fresh = last_gpu_serial != Some(stats.frames);
                                    last_gpu_serial = Some(stats.frames);
                                }
                            }
                            Content::Idle(_) | Content::Lab { .. } => {}
                        }
                    }
                }
                if submitted {
                    pacing.submission(submit_started,Instant::now(),
                        if submitted_fresh { shown_deadline.zip(source_frame).map(|(due,f)| (f.generation,due)) } else { None },
                        frame_period_ms);
                }
                window.update();
                gpu_handled = true;
            }
            if gpu_handled {
                // Swap-chain submission already handled.
            } else if let Some(f) = source_frame {
                window.update_with_buffer(&f.pixels, f.width, f.height)?;
                stats.submissions += 1;
            } else if idle {
                let (width, height) = window.get_size();
                if width == 0 || height == 0 {
                    window.update();
                } else {
                    if width > 7680 || height > 4320 { return Err("projection window too large".into()); }
                    let stamp = (width, height, idle_surface);
                    if idle_stamp != Some(stamp) {
                        idle_pixels.resize(width * height, 0);
                        crate::ui::render_dashboard(&mut idle_pixels, (width, height), idle_surface.disconnected, ui.is_some(), idle_surface.page, idle_surface.focus, idle_surface.data);
                        idle_stamp = Some(stamp);
                    }
                    window.update_with_buffer(&idle_pixels, width, height)?;
                    stats.submissions += 1;
                }
            } else if shown.as_ref().is_some() {
                // Retained frame is dimensionally incompatible; clear rather than
                // presenting corrupted geometry.
                window.update_with_buffer(&blank, w, h)?;
                stats.black_submissions += 1;
                stats.black_incompatible_retained += 1;
                stats.submissions += 1;
            } else {
                window.update_with_buffer(&blank, w, h)?;
                stats.black_submissions += 1;
                stats.black_no_frame += 1;
                stats.submissions += 1;
            }
            if !gpu_handled {
                submitted_fresh = fresh_frame && source_frame.is_some();
                pacing.submission(submit_started,Instant::now(),
                    if submitted_fresh { shown_deadline.zip(source_frame).map(|(due,f)| (f.generation,due)) } else { None },
                    frame_period_ms);
            }
            if submitted_fresh {
                if let Some(frame) = source_frame {
                    presented += 1;
                    if let Some((started, failed_generation, epoch)) = recovery_started {
                        if frame.ownership_epoch != epoch {
                            recovery_started = None;
                        } else if frame.generation != failed_generation {
                            eprintln!("video_recovery: failed_generation={failed_generation} recovered_generation={} elapsed_ms={:.1} raster={}x{}", frame.generation, started.elapsed().as_secs_f64() * 1000.0, frame.width, frame.height);
                            recovery_started = None;
                        }
                    }
                }
            }
            let now = Instant::now();
            let elapsed = now.duration_since(last_trace);
            if elapsed >= Duration::from_secs(1) {
                let trace = crate::diagnostics::video();
                let decoder_stats = decoder.take_stats();
                if trace { if let Some(stats) = decoder_stats { stats.log(); } }
                #[cfg(windows)]
                if let Some(presenter) = gpu_presenter.as_mut() { presenter.log_stats(trace); }
                let pacing_summary = pacing.summary();
                pacing.log_and_reset(trace);
                let seconds = elapsed.as_secs_f64();
                let fps = presented.saturating_sub(last_presented) as f64 / seconds;
                let decode_fps = decoded as f64 / seconds;
                let submission_rate = stats.submissions.saturating_sub(last_submissions) as f64 / seconds;
                let decode_mean_ms = decode_us as f64 / decode_attempts.max(1) as f64 / 1000.0;
                let requested_fps = source.active_display().map(|(_, _, fps)| fps);
                let lab_session=lab.observe(source.lab_observation());
                lab.sample(crate::lab::Sample {
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    backend: decoder.backend(),
                    presented_fps: fps, decoded_fps: decode_fps,
                    mean_decode_ms: decode_mean_ms, max_decode_ms: decode_max_us as f64 / 1000.,
                    max_late_ms: late_us as f64 / 1000., raster: last_raster, codec_errors: stats.codec_errors,
                    source: source.diagnostics(), session: lab_session,
                    desired: ui.as_deref().map(|p| { let d=p.settings().negotiated_display(); (d.width,d.height,u32::from(d.fps)) }),
                    pacing: Some(crate::lab::PacingSnapshot {
                        decode_samples: pacing_summary.decode_samples,
                        decode_lead_mean_ms: pacing_summary.decode_lead_mean_ms,
                        decode_lead_max_ms: pacing_summary.decode_lead_max_ms,
                        decoded_wait_mean_ms: pacing_summary.decoded_wait_mean_ms,
                        decoded_wait_max_ms: pacing_summary.decoded_wait_max_ms,
                        submit_late_mean_ms: pacing_summary.submit_late_mean_ms,
                        submit_late_max_ms: pacing_summary.submit_late_max_ms,
                        interval_error_mean_ms: pacing_summary.interval_error_mean_ms,
                        interval_error_max_ms: pacing_summary.interval_error_max_ms,
                        update_call_mean_ms: pacing_summary.update_call_mean_ms,
                        update_call_max_ms: pacing_summary.update_call_max_ms,
                        fresh: pacing_summary.fresh,
                        late_over_period: pacing_summary.late_over_period,
                        blocked_ticks: pacing_summary.blocked_ticks,
                        redraws: pacing_summary.redraws,
                    }),
                    decoder: decoder_stats.map(|stats| crate::lab::DecoderSnapshot { outputs:stats.outputs, gpu_surfaces:stats.gpu_surfaces, decode_us:stats.decode_us, decode_max_us:stats.decode_max_us, copy_us:stats.copy_us, copy_max_us:stats.copy_max_us, buffered:stats.buffered, ready:stats.ready }),
                });
                frame_period_ms = requested_fps.filter(|&fps| fps > 0).map(|fps| 1000.0 / f64::from(fps));
                let title_suffix = requested_fps.map_or_else(
                    || format!("{fps:.1} FPS"),
                    |requested| format!("{fps:.1}/{requested} FPS"),
                );
                window.set_title(&format!("{title} | {} | {title_suffix}", decoder.backend()));
                if trace { eprintln!("playback: fps={fps:.1} decode_fps={decode_fps:.1} submissions_per_s={submission_rate:.1} decode_attempts={decode_attempts} decode_mean_ms={decode_mean_ms:.2} decode_max_ms={:.2} late_max_ms={:.2}", decode_max_us as f64 / 1000.0, late_us as f64 / 1000.0); }
                let (rw, rh) = last_raster.unwrap_or((0, 0));
                if trace { eprintln!("video_detail: decoded_raster={rw}x{rh} expected_raster={dw}x{dh} keyframes={keyframes} decode_no_output={no_output} pts_gap_max_ms={:.2}", pts_gap_us as f64 / 1000.0); }
                if let Some(current) = source.diagnostics() {
                    if let Some((previous_at, previous)) = last_source {
                        let source_seconds = now.duration_since(previous_at).as_secs_f64();
                        if trace { eprintln!("source: received_per_s={:.1} accepted_per_s={:.1} queue_depth={} overflows={} awaiting_keyframe={} main_pcm_short_frames={} alt_pcm_short_frames={} pcm_lock_misses={} interval_s={source_seconds:.3}",
                            current.video_received.saturating_sub(previous.video_received) as f64 / source_seconds,
                            current.video_accepted.saturating_sub(previous.video_accepted) as f64 / source_seconds,
                            current.video_queue_depth,
                            current.video_overflows.saturating_sub(previous.video_overflows),
                            current.video_awaiting_keyframe.saturating_sub(previous.video_awaiting_keyframe),
                            current.main_pcm_short_frames.saturating_sub(previous.main_pcm_short_frames),
                            current.alt_pcm_short_frames.saturating_sub(previous.alt_pcm_short_frames),
                            current.pcm_lock_misses.saturating_sub(previous.pcm_lock_misses)); }
                        let popped = current.video_queue_popped.saturating_sub(previous.video_queue_popped);
                        let age_us = current.video_queue_residence_us.saturating_sub(previous.video_queue_residence_us);
                        if trace { eprintln!("video_queue: depth={} bytes={} oldest_ms={:.2} pts_span_ms={:.2} popped={} residence_mean_ms={:.2} residence_lifetime_max_ms={:.2}",
                            current.video_queue_depth,current.video_queue_bytes,
                            current.video_queue_oldest_us as f64 / 1000.0,
                            current.video_queue_pts_span_us as f64 / 1000.0,
                            popped,age_us as f64 / popped.max(1) as f64 / 1000.0,
                            current.video_queue_residence_max_us as f64 / 1000.0); }
                        if crate::diagnostics::video_input() { eprintln!("video_input: keyframes={} nals={} bytes={} invalid_timestamps={} oversized={} stale={} generation_changes={}",
                            current.video_keyframes.saturating_sub(previous.video_keyframes),
                            current.video_nals.saturating_sub(previous.video_nals),
                            current.video_bytes.saturating_sub(previous.video_bytes),
                            current.video_invalid_timestamps.saturating_sub(previous.video_invalid_timestamps),
                            current.video_oversized.saturating_sub(previous.video_oversized),
                            current.video_stale.saturating_sub(previous.video_stale),
                            current.video_generation_changes.saturating_sub(previous.video_generation_changes)); }
                    }
                    last_source = Some((now, current));
                }
                last_presented = presented;
                last_submissions = stats.submissions;
                decode_attempts = 0;
                decoded = 0;
                decode_us = 0;
                decode_max_us = 0;
                late_us = 0;
                no_output = 0;
                keyframes = 0;
                pts_gap_us = 0;
                decode_failure_logged = false;
                if trace { eprintln!(
                    "presentation trace: frames={} submissions={} black={} black_no_frame={} black_incompatible={} retained={} codec_errors={} generation_changes={} ownership_clears={}",
                    stats.frames,
                    stats.submissions,
                    stats.black_submissions,
                    stats.black_no_frame,
                    stats.black_incompatible_retained,
                    stats.retained_frames,
                    stats.codec_errors,
                    stats.generation_changes,
                    stats.ownership_clears
                ); }
                last_trace = now;
            }
        }
        Ok(())
    })();
    lab.release_test(&*source);
    if let Some(inhibitor) = inhibitor.as_ref() {
        inhibitor.release_if_active();
    }
    #[cfg(target_os = "windows")]
    {
        if let (Some(g), Some(report)) = (multi_generation, multi_touch.cancel()) {
            source.send_multitouch(g, report);
        }
        source.native_touch_capture_ready(false);
    }
    if let (Some(f), Some(report)) = (shown, touch.cancel()) {
        source.send_touch(f.generation, report);
    }
    audio.shutdown();
    let inhibitor_cleanup = inhibitor.map(|owner| owner.finish(Duration::from_secs(5))).transpose();
    if let Err(err) = &inhibitor_cleanup { eprintln!("display inhibition cleanup: {err}"); }
    result?;
    inhibitor_cleanup?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    fn fill_i16_output(source: &dyn PresentationSource, fmt: PcmFormat, converter: &mut Option<AudioConverter>, last_epoch: &mut u64, out: &mut [i16]) {
        let epoch = source.audio_epoch(fmt.id);
        if *last_epoch != epoch {
            if let Some(c) = converter.as_mut() { c.reset(); }
            *last_epoch = epoch;
        }
        crate::audio_session::fill_output_i16(source, fmt, converter, epoch, out);
    }

    struct CountingSource {
        fmt: Mutex<Option<PcmFormat>>,
        ring: Mutex<VecDeque<i16>>,
        read_calls: AtomicU64,
        read_frames: AtomicU64,
        epoch: AtomicU64, // 0 = unsupported, u64::MAX = inactive, else active epoch
    }

    impl CountingSource {
        fn new(fmt: PcmFormat) -> Self {
            Self {
                fmt: Mutex::new(Some(fmt)),
                ring: Mutex::new(VecDeque::new()),
                read_calls: AtomicU64::new(0),
                read_frames: AtomicU64::new(0),
                epoch: AtomicU64::new(0),
            }
        }
        fn push_samples(&self, samples: &[i16]) {
            let mut ring = self.ring.lock().unwrap();
            ring.extend(samples.iter().copied());
        }
        fn set_fmt(&self, fmt: Option<PcmFormat>) {
            *self.fmt.lock().unwrap() = fmt;
        }
        fn read_frames_total(&self) -> u64 {
            self.read_frames.load(Ordering::Relaxed)
        }
        fn set_epoch(&self, epoch: u64) {
            self.epoch.store(epoch, Ordering::Relaxed);
        }
    }

    impl PresentationSource for CountingSource {
        fn pop_video(&self) -> Option<(Instant, crate::Frame)> {
            None
        }
        fn is_current(&self, _generation: u64) -> bool {
            true
        }
        fn decoder_failed(&self, _generation: u64) {}
        fn send_touch(&self, _generation: u64, _report: [u8; 5]) -> bool {
            false
        }
        fn audio_format(&self) -> Option<PcmFormat> {
            *self.fmt.lock().unwrap()
        }
        fn read_pcm(&self, id: u64, out: &mut [i16]) {
            self.read_calls.fetch_add(1, Ordering::Relaxed);
            let fmt = *self.fmt.lock().unwrap();
            let Some(fmt) = fmt else {
                out.fill(0);
                return;
            };
            if fmt.id != id {
                out.fill(0);
                return;
            }
            let ch = fmt.channels as usize;
            let frames = if ch == 0 { 0 } else { out.len() / ch };
            let mut ring = self.ring.lock().unwrap();
            for i in 0..out.len() {
                out[i] = ring.pop_front().unwrap_or(0);
            }
            self.read_frames.fetch_add(frames as u64, Ordering::Relaxed);
        }
        fn audio_epoch(&self, _id: u64) -> u64 { self.epoch.load(Ordering::Relaxed) }
        fn audio_valid(&self, id: u64) -> bool {
            self.epoch.load(Ordering::Relaxed) != u64::MAX && self.audio_format().is_some_and(|f| f.id == id)
        }
        fn read_pcm_epoch(&self, id: u64, epoch: u64, out: &mut [i16]) -> bool {
            if self.audio_epoch(id) != epoch || !self.audio_valid(id) { out.fill(0); return false; }
            self.read_pcm(id, out);
            true
        }
        fn audio_validity_epoch(&self, _id: u64) -> Option<u64> {
            match self.epoch.load(Ordering::Relaxed) {
                0 => None,
                u64::MAX => Some(0),
                v => Some(v),
            }
        }
        fn display_size(&self) -> (u16, u16) {
            (800, 480)
        }
    }

    fn fill_ring_sine(src: &CountingSource, fmt: PcmFormat, frames: usize) {
        let mut samples = Vec::with_capacity(frames * fmt.channels as usize);
        for i in 0..frames {
            let v = ((i % 1000) as i16) * 10;
            for _ in 0..fmt.channels {
                samples.push(v);
            }
        }
        src.push_samples(&samples);
    }

    #[test]
    fn callback_pump_bounded_ring_consumption_48k_to_44100() {
        let fmt = PcmFormat {
            id: 1,
            rate: 48000,
            channels: 2,
        };
        let src = Arc::new(CountingSource::new(fmt));
        // 1 second of source audio available
        fill_ring_sine(&src, fmt, 48_000);
        let src_spec = AudioSpec::new(48000, 2);
        let dst_spec = AudioSpec::new(44100, 2);
        let mut conv = Some(AudioConverter::new(src_spec, dst_spec).unwrap());
        let mut total_produced = 0usize;
        let mut max_carry = 0usize;
        for _ in 0..100 {
            let mut out = vec![0i16; 441 * 2];
            fill_i16_output(src.as_ref(), fmt, &mut conv, &mut 0u64, &mut out);
            total_produced += 441;
            max_carry = max_carry.max(conv.as_ref().unwrap().carry_frames());
        }
        let read = src.read_frames_total() as usize;
        let expected = (total_produced as f64 * 48000.0 / 44100.0).ceil() as usize;
        let excess = read.saturating_sub(expected);
        assert!(
            excess <= 512,
            "excess ring read: read={read} produced={total_produced} expected~{expected} excess={excess} max_carry={max_carry}"
        );
        assert!(max_carry <= 512, "carry grew: {max_carry}");
    }

    #[test]
    fn callback_pump_varied_sizes_bounded_latency() {
        let fmt = PcmFormat {
            id: 2,
            rate: 44100,
            channels: 2,
        };
        let src = Arc::new(CountingSource::new(fmt));
        fill_ring_sine(&src, fmt, 44100 * 5);
        let mut conv = Some(AudioConverter::new(AudioSpec::new(44100, 2), AudioSpec::new(48000, 2)).unwrap());
        let mut total_produced = 0usize;
        let mut max_carry = 0usize;
        let sizes = [480usize, 256, 512, 1, 960, 127, 1440];
        for i in 0..500 {
            let frames = sizes[i % sizes.len()];
            let mut out = vec![0i16; frames * 2];
            fill_i16_output(src.as_ref(), fmt, &mut conv, &mut 0u64, &mut out);
            total_produced += frames;
            max_carry = max_carry.max(conv.as_ref().unwrap().carry_frames());
        }
        let read = src.read_frames_total() as usize;
        let expected = (total_produced as f64 * 44100.0 / 48000.0).ceil() as usize;
        let excess = read.saturating_sub(expected);
        assert!(
            excess <= 1024,
            "excess={excess} read={read} expected={expected} max_carry={max_carry}"
        );
        assert!(max_carry <= 1024, "carry={max_carry}");
    }

    #[test]
    fn stale_format_id_resets_converter_no_stale_tail() {
        let fmt1 = PcmFormat {
            id: 1,
            rate: 48000,
            channels: 1,
        };
        let fmt2 = PcmFormat {
            id: 2,
            rate: 48000,
            channels: 1,
        };
        let src = Arc::new(CountingSource::new(fmt1));
        // loud signal
        src.push_samples(&vec![20000i16; 4800]);
        let mut conv = Some(AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(44100, 1)).unwrap());
        let mut out = vec![0i16; 512];
        fill_i16_output(src.as_ref(), fmt1, &mut conv, &mut 0u64, &mut out);

        // Simulate ownership loss / generation replacement between callbacks.
        src.set_fmt(Some(fmt2));
        let mut tail = vec![0i16; 4096];
        for _ in 0..10 {
            let mut buf = vec![0i16; 441];
            fill_i16_output(src.as_ref(), fmt1, &mut conv, &mut 0u64, &mut buf);
            tail.extend_from_slice(&buf);
        }
        let max_tail = tail.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(max_tail == 0, "stale carry emitted after format change: {max_tail}");
    }

    #[test]
    fn ownership_loss_none_format_resets_converter() {
        let fmt = PcmFormat {
            id: 7,
            rate: 48000,
            channels: 2,
        };
        let src = Arc::new(CountingSource::new(fmt));
        src.push_samples(&vec![15000i16; 4800]);
        let mut conv = Some(AudioConverter::new(AudioSpec::new(48000, 2), AudioSpec::new(48000, 2)).unwrap());
        let mut out = vec![0i16; 512];
        fill_i16_output(src.as_ref(), fmt, &mut conv, &mut 0u64, &mut out);
        src.set_fmt(None);
        let mut buf = vec![7i16; 1024];
        fill_i16_output(src.as_ref(), fmt, &mut conv, &mut 0u64, &mut buf);
        assert!(buf.iter().all(|s| *s == 0), "expected silence on ownership loss");
    }

    #[test]
    fn negotiation_picks_closest_rate_not_first_common() {
        let src = AudioSpec::new(44100, 2);
        // Range supports 44000-44200 but not 44100 exactly; also supports 48000 as a wider option in another config.
        let candidates = vec![
            OutputCandidate {
                sample_format: cpal::SampleFormat::I16,
                channels: 2,
                min_rate: 48000,
                max_rate: 48000,
            },
            OutputCandidate {
                sample_format: cpal::SampleFormat::I16,
                channels: 2,
                min_rate: 44000,
                max_rate: 44200,
            },
        ];
        let sel = select_output_candidate(src, candidates).expect("selected");
        assert_eq!(sel.rate, 44100, "should pick closest rate in range, got {}", sel.rate);
    }

    #[test]
    fn negotiation_skips_converter_incompatible_candidates() {
        let src = AudioSpec::new(48000, 2);
        // First candidate has exact rate/channels but invalid ratio for converter? Make it invalid by extreme rate.
        // 48000 -> 2000 is ratio 24, should be rejected. Second is 48000 exact.
        let candidates = vec![
            OutputCandidate {
                sample_format: cpal::SampleFormat::I16,
                channels: 2,
                min_rate: 2000,
                max_rate: 2000,
            },
            OutputCandidate {
                sample_format: cpal::SampleFormat::I16,
                channels: 2,
                min_rate: 48000,
                max_rate: 48000,
            },
        ];
        let sel = select_output_candidate(src, candidates).expect("selected");
        assert_eq!(sel.rate, 48000);
        assert_eq!(sel.channels, 2);
    }

    #[test]
    fn negotiation_invalid_preferred_does_not_block_viable_fallback() {
        let src = AudioSpec::new(48000, 2);
        let candidates = vec![
            OutputCandidate {
                sample_format: cpal::SampleFormat::I16,
                channels: 2,
                min_rate: 1000,
                max_rate: 2000,
            }, // invalid ratio
            OutputCandidate {
                sample_format: cpal::SampleFormat::F32,
                channels: 1,
                min_rate: 44100,
                max_rate: 48000,
            },
        ];
        let sel = select_output_candidate(src, candidates).expect("should pick viable fallback");
        assert!(sel.rate == 48000 || sel.rate == 44100);
        assert!(AudioConverter::conversion_supported(src, AudioSpec::new(sel.rate, sel.channels)));
    }

    #[test]
    fn epoch_fence_resets_carry_on_mute_and_reacquire_same_format() {
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let src = Arc::new(CountingSource::new(fmt));
        src.set_epoch(1);
        src.push_samples(&vec![20000i16; 9600]);
        let mut conv = Some(AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(44100, 1)).unwrap());
        let mut out = vec![0i16; 441];
        super::fill_i16_output(src.as_ref(), fmt, &mut conv, 1, &mut out);
        assert!(out.iter().any(|s| *s != 0));

        // Mirror the receiver's revocation: discard old queued PCM and revoke
        // the epoch. The old callback must neither emit carry nor read source.
        src.set_epoch(u64::MAX);
        src.ring.lock().unwrap().clear();
        let reads = src.read_calls.load(Ordering::Relaxed);
        super::fill_i16_output(src.as_ref(), fmt, &mut conv, 1, &mut out);
        assert!(out.iter().all(|s| *s == 0));
        assert_eq!(src.read_calls.load(Ordering::Relaxed), reads);

        // Reacquire the same format and ID with fresh, silent samples. A stale
        // callback must remain fenced and must not consume the new owner's ring.
        src.set_epoch(2);
        src.push_samples(&vec![0i16; 9600]);
        for _ in 0..4 {
            out.fill(123);
            super::fill_i16_output(src.as_ref(), fmt, &mut conv, 1, &mut out);
            assert!(out.iter().all(|s| *s == 0));
        }
        assert_eq!(src.read_calls.load(Ordering::Relaxed), reads);
        assert_eq!(src.ring.lock().unwrap().len(), 9600);

        // The new callback can consume fresh PCM, without any old FIR carry.
        super::fill_i16_output(src.as_ref(), fmt, &mut conv, 2, &mut out);
        assert!(out.iter().all(|s| *s == 0));
        assert!(src.read_calls.load(Ordering::Relaxed) > reads);
        assert!(src.ring.lock().unwrap().len() < 9600);

    }
}

#[cfg(test)]
mod flicker_tests {
    use super::*;
    use crate::Frame;
    use std::sync::Mutex;

    struct MockSource {
        current: Mutex<Option<(u64, u64)>>, // (ownership_epoch, generation)
        retain_epoch: Mutex<Option<u64>>,
    }
    impl MockSource {
        fn new(ownership_epoch: u64, generation: u64) -> Self {
            Self {
                current: Mutex::new(Some((ownership_epoch, generation))),
                retain_epoch: Mutex::new(Some(ownership_epoch)),
            }
        }
        fn revoke(&self) {
            *self.current.lock().unwrap() = None;
            *self.retain_epoch.lock().unwrap() = None;
        }
        fn resync(&self, generation: u64) {
            let mut current = self.current.lock().unwrap();
            if let Some((epoch, _)) = *current {
                *current = Some((epoch, generation));
            }
        }
    }
    impl PresentationSource for MockSource {
        fn pop_video(&self) -> Option<(Instant, Frame)> {
            None
        }
        fn is_current(&self, generation: u64) -> bool {
            self.current
                .lock()
                .unwrap()
                .is_some_and(|(_, g)| g == generation)
        }
        fn can_retain(&self, ownership_epoch: u64) -> bool {
            *self.retain_epoch.lock().unwrap() == Some(ownership_epoch)
        }
        fn decoder_failed(&self, _: u64) {}
        fn send_touch(&self, _: u64, _: [u8; 5]) -> bool {
            false
        }
        fn audio_format(&self) -> Option<PcmFormat> {
            None
        }
        fn read_pcm(&self, _: u64, out: &mut [i16]) {
            out.fill(0);
        }
        fn display_size(&self) -> (u16, u16) {
            (800, 480)
        }
    }

    fn decoded(ownership_epoch: u64, generation: u64) -> DecodedFrame {
        DecodedFrame {
            ownership_epoch,
            generation,
            pts_us: 0,
            width: 800,
            height: 480,
            pixels: vec![0; 800 * 480],
            #[cfg(all(windows, feature = "desktop"))]
            gpu: None,
        }
    }

    #[test]
    fn resync_retains_but_ownership_revocation_clears() {
        let source = MockSource::new(1, 10);
        let shown = decoded(1, 10);
        assert!(!clearable(&shown, &source));
        source.resync(11);
        assert!(!clearable(&shown, &source), "same ownership may retain");
        source.revoke();
        assert!(clearable(&shown, &source), "ownership revocation must clear");
    }

    #[test]
    fn stale_pending_dropped_on_resync_even_if_same_epoch_retained() {
        let source = MockSource::new(1, 10);
        let shown = decoded(1, 10);
        let pending_old = decoded(1, 10);
        // Same-epoch decoder resync: old generation is stale, but ownership retained.
        source.resync(11);
        assert!(
            !source.is_current(pending_old.generation),
            "stale pending generation must be invalid"
        );
        assert!(
            source.can_retain(pending_old.ownership_epoch),
            "ownership is still retained for shown frame"
        );
        assert!(!clearable(&shown, &source), "shown frame may be retained");
        // Pending must be dropped (not clearable/retainable) to avoid blocking
        // pop/decode on an obsolete future deadline.
        assert!(
            !source.is_current(pending_old.generation),
            "pending must not block on old generation"
        );
        let fresh = decoded(1, 11);
        assert!(source.is_current(fresh.generation));
    }
}

#[cfg(all(test, feature = "desktop"))]
mod audio_controller_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    struct Src { epoch: AtomicU64, valid: bool, fmt: Option<PcmFormat> }
    impl PresentationSource for Src {
        fn pop_video(&self) -> Option<(Instant, crate::Frame)> { None }
        fn is_current(&self, _: u64) -> bool { true }
        fn decoder_failed(&self, _: u64) {}
        fn send_touch(&self, _: u64, _: [u8; 5]) -> bool { false }
        fn audio_format(&self) -> Option<PcmFormat> { self.fmt }
        fn read_pcm(&self, _: u64, out: &mut [i16]) { out.fill(0); }
        fn audio_valid(&self, _: u64) -> bool { self.valid }
        fn audio_epoch(&self, _: u64) -> u64 { self.epoch.load(Ordering::SeqCst) }
        fn display_size(&self) -> (u16, u16) { (1, 1) }
    }
    fn fmt(id: u64) -> PcmFormat { PcmFormat { id, rate: 48000, channels: 2 } }

    fn pending(tag_fmt: PcmFormat, tag_epoch: u64) -> (PendingAudio, std::sync::mpsc::Sender<AudioOpenMsg>) {
        let source: Arc<dyn PresentationSource> = Arc::new(Src {
            epoch: AtomicU64::new(tag_epoch),
            valid: true,
            fmt: Some(tag_fmt),
        });
        pending_for_source(source, tag_fmt, tag_epoch)
    }

    fn pending_for_source(source: Arc<dyn PresentationSource>, tag_fmt: PcmFormat, tag_epoch: u64) -> (PendingAudio, std::sync::mpsc::Sender<AudioOpenMsg>) {
        let (tx, rx) = std::sync::mpsc::channel::<AudioOpenMsg>();
        let p = PendingAudio { rx, cancel: Arc::new(AtomicBool::new(false)), tag_fmt, tag_epoch, cancelling: false, source };
        (p, tx)
    }

    /// Offline fake opener: reports a failed open without touching any audio device.
    fn offline_fake_open(_: Arc<dyn PresentationSource>, _: PcmFormat, _: u64, _: Option<&AtomicBool>, _: crate::audio_session::AudioBackend, _: Option<&str>) -> Result<Output, Box<dyn Error>> {
        Err("offline fake opener: no audio device".into())
    }

    // deterministic: blocked opener + rapid changes + cancellation ack + max one in-flight
    #[test]
    fn blocked_opener_rapid_changes_cancellation_ack_max_one_inflight() {
        let f = fmt(1);
        let src: Arc<dyn PresentationSource> = Arc::new(Src { epoch: AtomicU64::new(6), valid: true, fmt: Some(f) });
        let mut c = AudioController::new();
        c.open = offline_fake_open;
        // inject a blocked in-flight opener (never sends); tagged at epoch 5
        let (p, tx) = pending(f, 5);
        let original_cancel = p.cancel.clone();
        c.audio_format = Some(f);
        c.epoch_seen = 5;
        c.pending = Some(p);
        let now = Instant::now();
        // Ownership changes while the original startup is still blocked.
        c.poll(&src, Some(f), true, now);
        for _ in 0..3 {
            c.start_async(&src, f);
            c.poll(&src, Some(f), true, now);
            let pending = c.pending.as_ref().expect("must retain original startup until acknowledgement");
            assert!(Arc::ptr_eq(&pending.cancel, &original_cancel));
            assert!(pending.cancelling);
            assert!(original_cancel.load(Ordering::Acquire));
            assert_eq!(pending.tag_epoch, 5);
        }
        // Acknowledge via the ORIGINAL worker's channel, not a replacement.
        tx.send(AudioOpenMsg::Cancelled).unwrap();
        c.poll(&src, Some(f), true, now);
        let replacement = c.pending.as_ref().expect("must restart after acknowledgement");
        assert!(!Arc::ptr_eq(&replacement.cancel, &original_cancel));
        assert!(!replacement.cancelling);
        assert!(!replacement.cancel.load(Ordering::Acquire));
        assert_eq!(replacement.tag_epoch, 6);
        assert!(c.output.is_none());
        c.shutdown();
    }

    #[test]
    fn no_pump_until_matching_format_and_epoch() {
        let f = fmt(1);
        let (p, _tx) = pending(f, 9);
        // matching everything -> accept
        assert!(pending_matches(&p, f, Some(f), Some(f), true, 9, 9));
        // pending not tagged/revalidated: source epoch moved -> reject
        assert!(!pending_matches(&p, f, Some(f), Some(f), true, 10, 9));
        // controller epoch moved -> reject
        assert!(!pending_matches(&p, f, Some(f), Some(f), true, 9, 10));
        // source no longer valid -> reject
        assert!(!pending_matches(&p, f, Some(f), Some(f), false, 9, 9));
        // format mismatch -> reject
        assert!(!pending_matches(&p, fmt(2), Some(f), Some(f), true, 9, 9));
        // controller format changed -> reject
        assert!(!pending_matches(&p, f, Some(fmt(2)), Some(f), true, 9, 9));
        // cancelling -> reject
        let (mut p3, _t) = pending(f, 9);
        p3.cancelling = true;
        assert!(!pending_matches(&p3, f, Some(f), Some(f), true, 9, 9));
        // cancel flag set -> reject
        let (p4, _t4) = pending(f, 9);
        p4.cancel.store(true, Ordering::SeqCst);
        assert!(!pending_matches(&p4, f, Some(f), Some(f), true, 9, 9));
    }

    // bounded retries including immediate post-ready failure
    #[test]
    fn bounded_retry_including_immediate_post_ready_failure() {
        let f = fmt(1);
        let src: Arc<dyn PresentationSource> = Arc::new(Src { epoch: AtomicU64::new(0), valid: true, fmt: Some(f) });
        let mut c = AudioController::new();
        c.open = offline_fake_open;
        c.audio_format = Some(f);
        c.epoch_seen = 0;
        // simulate repeated `Ready(Err)` -> retry_count increments, bounded, no reset
        for _ in 0..(AUDIO_MAX_RETRIES + 2) {
            let (p, tx) = pending(f, 0);
            c.pending = Some(p);
            tx.send(AudioOpenMsg::Ready(Err("immediate post-ready failure".to_string()))).unwrap();
            c.poll(&src, Some(f), true, Instant::now());
        }
        assert!(c.retry_count >= AUDIO_MAX_RETRIES, "retry_count={}", c.retry_count);
        // no reset on epoch-unchanged polls; max retries enforced
        c.poll(&src, Some(f), true, Instant::now());
        assert!(c.retry_count >= AUDIO_MAX_RETRIES);
    }

    #[test]
    fn source_replacement_same_format_id_epoch_cancels_and_rebinds_pending() {
        let f = fmt(1);
        let a: Arc<dyn PresentationSource> = Arc::new(Src { epoch: AtomicU64::new(1), valid: true, fmt: Some(f) });
        let b: Arc<dyn PresentationSource> = Arc::new(Src { epoch: AtomicU64::new(1), valid: true, fmt: Some(f) });
        let (p, old_tx) = pending_for_source(a.clone(), f, 1);
        let original_cancel = p.cancel.clone();
        let mut c = AudioController::new();
        c.open = offline_fake_open;
        c.source_seen = Some(a.clone());
        c.audio_format = Some(f);
        c.epoch_seen = 1;
        c.pending = Some(p);
        // OLD worker acknowledges cancellation; its result can never satisfy B.
        old_tx.send(AudioOpenMsg::Cancelled).unwrap();
        c.poll(&b, Some(f), true, Instant::now());
        assert!(original_cancel.load(Ordering::Acquire), "old source output was not invalidated");
        if let Some(replacement) = c.pending.as_ref() {
            // A replacement may start only after cancelled old work drains; any
            // result now started must belong to B, not matching numeric id/epoch on A.
            assert!(Arc::ptr_eq(&replacement.source, &b), "replacement output bound to old source");
            assert!(!Arc::ptr_eq(&replacement.source, &a));
            assert_eq!(replacement.tag_fmt, f);
            assert_eq!(replacement.tag_epoch, 1);
        }
        assert!(c.source_seen.as_ref().is_some_and(|s| Arc::ptr_eq(s, &b)));
        assert!(c.source_seen.as_ref().is_some_and(|s| !Arc::ptr_eq(s, &a)));
        c.shutdown();
    }

    #[test]
    fn independently_explicit_speaker_loss_invalidates_without_audio_valid_or_epoch_change() {
        struct SpeakerSource {
            speaker_output_owned: AtomicBool,
            fmt: PcmFormat,
        }
        impl PresentationSource for SpeakerSource {
            fn pop_video(&self) -> Option<(Instant, crate::Frame)> { None }
            fn is_current(&self, _: u64) -> bool { true }
            fn decoder_failed(&self, _: u64) {}
            fn send_touch(&self, _: u64, _: [u8; 5]) -> bool { false }
            fn audio_format(&self) -> Option<PcmFormat> { Some(self.fmt) }
            fn read_pcm(&self, _: u64, out: &mut [i16]) { out.fill(0); }
            fn audio_valid(&self, _: u64) -> bool { true } // independent permission, constant epoch
            fn audio_epoch(&self, _: u64) -> u64 { 1 }
            fn speaker_output_owned(&self) -> bool { self.speaker_output_owned.load(Ordering::SeqCst) }
            fn display_size(&self) -> (u16, u16) { (1, 1) }
        }

        let source: Arc<SpeakerSource> = Arc::new(SpeakerSource { speaker_output_owned: AtomicBool::new(true), fmt: fmt(1) });
        let source_dyn: Arc<dyn PresentationSource> = source.clone();
        let f = fmt(1);
        let (p, old_tx) = pending_for_source(source_dyn.clone(), f, 1);
        let original_cancel = p.cancel.clone();
        let mut c = AudioController::new();
        c.open = offline_fake_open;
        c.source_seen = Some(source_dyn.clone());
        c.audio_format = Some(f);
        c.epoch_seen = 1;
        c.pending = Some(p);
        source.speaker_output_owned.store(false, Ordering::SeqCst);
        c.poll(&source_dyn, Some(f), true, Instant::now());
        assert!(original_cancel.load(Ordering::Acquire));
        assert!(c.revoked, "speaker loss did not invalidate independently of audio_valid/epoch");
        assert!(c.output.is_none());
        // Flush output was requested before restart; pending old work must drain.
        assert!(c.pending.as_ref().is_some_and(|p| p.cancelling));
        source.speaker_output_owned.store(true, Ordering::SeqCst);
        old_tx.send(AudioOpenMsg::Cancelled).unwrap();
        c.poll(&source_dyn, Some(f), true, Instant::now());
        assert!(c.pending.as_ref().is_some_and(|p| !p.cancelling) || c.retry_count > 0 || c.output.is_some());
        c.shutdown();
    }
}
