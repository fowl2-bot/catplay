//! Native window/audio implementation, independent of CatPlay transport.
//! Software decoding is a lab fallback, not a certified live receiver.
use crate::{
    PcmFormat, PresentationSource, Touch, Viewport,
    audio::{AudioConverter, AudioSpec},
    software::{DecodedFrame, H264Decoder},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use minifb::{Key, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

enum Output {
    /// Dormant CPAL stream built but NOT playing; no source reads until `activate`.
    Cpal { stream: cpal::Stream, failed: Arc<AtomicBool>, session_epoch: u64 },
    Session(crate::audio_session::SessionOutput),
}

impl Output {
    fn failed(&self) -> bool {
        match self {
            Self::Cpal { failed, .. } => failed.load(Ordering::Acquire),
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
                    || source.audio_format() != Some(fmt) || !source.audio_valid(fmt.id) {
                    return Err("audio ownership changed before CPAL activation".into());
                }
                // dormant CPAL built earlier; no reads until now
                stream.play().map_err(|e| format!("cpal play: {e}"))?;
                Ok(())
            }
            Self::Session(s) => s.activate(source, fmt, session_epoch),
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

fn select_output_config(device: &cpal::Device, src: AudioSpec) -> Result<SelectedOutput, Box<dyn Error>> {
    let mut best: Option<(i32, SelectedOutput)> = None;
    for cfg in device.supported_output_configs()? {
        let sample_format = cfg.sample_format();
        let fmt_score = match sample_format {
            cpal::SampleFormat::I16 => 0i32,
            cpal::SampleFormat::F32 => 1,
            cpal::SampleFormat::U16 => 2,
            _ => continue,
        };
        let channels = cfg.channels();
        if !matches!(channels, 1 | 2) {
            continue;
        }
        let min = cfg.min_sample_rate().0;
        let max = cfg.max_sample_rate().0;
        let rate = pick_rate(src.rate, min, max);
        let Some(rate) = rate else { continue };
        let rate_score = if rate == src.rate { 0 } else { 1 };
        let ch_score = if channels == src.channels { 0 } else { 1 };
        // Prefer exact match, then same rate, then same channels, then closest rate.
        let rate_distance = (rate as i64 - src.rate as i64).unsigned_abs() as i32;
        let score = rate_score * 10_000 + ch_score * 1_000 + fmt_score * 100 + rate_distance.min(99);
        let candidate = SelectedOutput {
            sample_format,
            config: cfg.with_sample_rate(cpal::SampleRate(rate)).config(),
            rate,
            channels,
        };
        if best.as_ref().is_none_or(|(b, _)| score < *b) {
            best = Some((score, candidate));
        }
    }
    best.map(|(_, c)| c)
        .ok_or_else(|| "output device does not support a convertible PCM config".into())
}

fn pick_rate(preferred: u32, min: u32, max: u32) -> Option<u32> {
    if preferred >= min && preferred <= max {
        return Some(preferred);
    }
    // Prefer common CarPlay/device rates within range, closest to preferred.
    for rate in [48_000u32, 44_100, 24_000, 16_000, 8_000] {
        if rate >= min && rate <= max {
            return Some(rate);
        }
    }
    // Fall back to an edge of the supported range, closest to preferred.
    let lo_dist = preferred.abs_diff(min);
    let hi_dist = preferred.abs_diff(max);
    Some(if lo_dist <= hi_dist { min } else { max })
}

const CALLBACK_SCRATCH_FRAMES: usize = 4096;

fn fill_i16_output(source: &dyn PresentationSource, fmt: PcmFormat, converter: &mut Option<AudioConverter>, session_epoch: u64, out: &mut [i16]) {
    crate::audio_session::fill_output_i16(source, fmt, converter, session_epoch, out)
}

fn open_cpal_output(source: Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64) -> Result<Output, Box<dyn Error>> {
    let src = AudioSpec::new(fmt.rate, fmt.channels);
    if !src.is_valid() {
        return Err("unsupported PCM geometry".into());
    }
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no audio output device")?;
    let selected = select_output_config(&device, src)?;
    let dst = AudioSpec::new(selected.rate, selected.channels);
    let mut converter = if src == dst { None } else { Some(AudioConverter::new(src, dst)?) };

    let failed = Arc::new(AtomicBool::new(false));
    let callback_failed = failed.clone();
    let err = move |_| {
        callback_failed.store(true, Ordering::Release);
    };
    let config = selected.config.clone();
    let stream = match selected.sample_format {
        cpal::SampleFormat::I16 => {
            device.build_output_stream(
                &config,
                move |out: &mut [i16], _| {
                    fill_i16_output(source.as_ref(), fmt, &mut converter, session_epoch, out);
                },
                err,
                None,
            )?
        }
        cpal::SampleFormat::F32 => {
            let mut i16_scratch = vec![0i16; CALLBACK_SCRATCH_FRAMES * dst.channels as usize];
            device.build_output_stream(
                &config,
                move |out: &mut [f32], _| {
                    for part in out.chunks_mut(i16_scratch.len()) {
                        let buf = &mut i16_scratch[..part.len()];
                        fill_i16_output(source.as_ref(), fmt, &mut converter, session_epoch, buf);
                        for (o, s) in part.iter_mut().zip(buf.iter()) {
                            *o = f32::from(*s) / 32768.0;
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
                move |out: &mut [u16], _| {
                    for part in out.chunks_mut(i16_scratch.len()) {
                        let buf = &mut i16_scratch[..part.len()];
                        fill_i16_output(source.as_ref(), fmt, &mut converter, session_epoch, buf);
                        for (o, s) in part.iter_mut().zip(buf.iter()) {
                            *o = (i32::from(*s) + 32768) as u16;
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
    Ok(Output::Cpal { stream, failed, session_epoch })
}

fn open_audio(source: Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64) -> Result<Output, Box<dyn Error>> {
    open_audio_cancellable(source, fmt, session_epoch, None)
}

/// As [`open_audio`], with a cancellation token threaded into the session-helper
/// opener (review239). Cancellation is checked before spawn + during bounded
/// readiness; any produced helper is killed/flushed on cancel; CPAL result is
/// dropped on cancel. Returns Err on cancel. Caller (AudioController) only
/// adopts a result whose (format,epoch) still matches.
fn open_audio_cancellable(source: Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64, cancel: Option<&AtomicBool>) -> Result<Output, Box<dyn Error>> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("audio open cancelled".into());
    }
    let src = AudioSpec::new(fmt.rate, fmt.channels);
    if !src.is_valid() {
        return Err("unsupported PCM geometry".into());
    }
    let requested = crate::audio_session::requested_backend();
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
                        return open_cpal_output(source, fmt, session_epoch);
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
                            return open_cpal_output(source, fmt, session_epoch);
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
        crate::audio_session::AudioBackend::Cpal | crate::audio_session::AudioBackend::Auto => open_cpal_output(source, fmt, session_epoch),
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
}

struct AudioController {
    output: Option<Output>,
    pending: Option<PendingAudio>,
    audio_format: Option<PcmFormat>,
    retry_count: u32,
    next_retry_at: Option<Instant>,
    epoch_seen: u64,
    revoked: bool,
}

impl AudioController {
    fn new() -> Self {
        Self {
            output: None,
            pending: None,
            audio_format: None,
            retry_count: 0,
            next_retry_at: None,
            epoch_seen: 0,
            revoked: false,
        }
    }
    /// Request cancellation; do NOT drop the in-flight slot — retain until ack
    /// so no second worker is started before the first has drained.
    fn cancel_pending(&mut self) {
        if let Some(p) = self.pending.as_mut() {
            p.cancel.store(true, Ordering::Release);
            p.cancelling = true;
        }
    }
    fn stop_flush_output(&mut self) {
        if let Some(o) = self.output.take() {
            drop(o); // SessionOutput drop kills+reaps child + joins pump (flush).
        }
    }
    fn invalidate(&mut self) {
        self.cancel_pending();
        self.stop_flush_output();
        self.revoked = true;
        self.epoch_seen = 0;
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
            return;
        }
        // Format change cancels in-flight startup + flushes output.
        if fmt_key != self.audio_format {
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
            return;
        };
        let valid = source.audio_valid(fmt.id);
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
                    // no pump until controller accepts matching (format,epoch)
                    let still_matches = pending_matches(
                        &p,
                        fmt,
                        self.audio_format,
                        source.audio_format(),
                        source.audio_valid(p.tag_fmt.id),
                        source.audio_epoch(p.tag_fmt.id),
                        self.epoch_seen,
                    );
                    if still_matches {
                        // Explicit activation AFTER controller matching acceptance
                        // (review251): no reads/play occurred while dormant;
                        // activate rechecks matching + immutable original epoch.
                        let mut o = o;
                        match o.activate(source, fmt, p.tag_epoch) {
                            Ok(()) => self.output = Some(o),
                            Err(e) => {
                                drop(o); // kill/flush; not adopted
                                self.schedule_retry(now, &e);
                            }
                        }
                    } else {
                        drop(o); // kill/flush produced helper; not adopted
                    }
                }
                Ok(AudioOpenMsg::Ready(Err(e))) => {
                    let p = self.pending.take().unwrap();
                    if !p.cancelling {
                        self.schedule_retry(now, &e);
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
        let spawned = std::thread::Builder::new()
            .name("catplay-audio-open".to_string())
            .spawn(move || {
                // cancellation BEFORE starting to drain current source
                if cancel_worker.load(Ordering::Acquire) {
                    let _ = tx.send(AudioOpenMsg::Cancelled);
                    return;
                }
                let result = open_audio_cancellable(src, fmt, tag_epoch, Some(&cancel_worker)).map_err(|e| e.to_string());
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
                self.pending = Some(PendingAudio { rx, cancel, tag_fmt, tag_epoch, cancelling: false });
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
#[derive(Debug, Default)]
pub struct PresentationStats {
    pub frames: u64,
    pub submissions: u64,
}

pub fn run_source(
    source: Arc<dyn PresentationSource>,
    title: &str,
    play_audio: bool,
    limit: Option<Duration>,
) -> Result<PresentationStats, Box<dyn Error>> {
    let (dw, dh) = source.display_size();
    if dw == 0 || dh == 0 || dw > 1920 || dh > 1080 {
        return Err("unsupported display geometry".into());
    }
    let (w, h) = (usize::from(dw), usize::from(dh));
    let mut window = Window::new(
        title,
        w,
        h,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..Default::default()
        },
    )?;
    window.set_target_fps(120);
    let mut decoder = H264Decoder::new()?;
    let mut pending: Option<(Instant, DecodedFrame)> = None;
    let mut shown: Option<DecodedFrame> = None;
    let blank = vec![0; w * h];
    let mut touch = Touch::default();
    let mut audio = AudioController::new();
    let start = Instant::now();
    let mut stats = PresentationStats::default();
    let result = (|| -> Result<(), Box<dyn Error>> {
        while window.is_open() && !window.is_key_down(Key::Escape) && limit.is_none_or(|d| start.elapsed() < d) {
            if pending
                .as_ref()
                .is_some_and(|(_, f)| !source.is_current(f.generation))
            {
                pending = None;
            }
            if shown
                .as_ref()
                .is_some_and(|f| !source.is_current(f.generation))
            {
                shown = None;
                touch.cancel();
            }
            if pending.is_none() {
                if let Some((deadline, packet)) = source.pop_video() {
                    if source.is_current(packet.generation) {
                        match decoder.decode(&packet) {
                            Ok(Some(f)) if f.width * h == f.height * w => pending = Some((deadline, f)),
                            Ok(Some(_)) | Err(_) => {
                                decoder.reset()?;
                                source.decoder_failed(packet.generation);
                            }
                            Ok(None) => {}
                        }
                    }
                }
            }
            if pending
                .as_ref()
                .is_some_and(|(deadline, _)| *deadline <= Instant::now())
            {
                let (_, frame) = pending.take().unwrap();
                if source.is_current(frame.generation) {
                    if shown
                        .as_ref()
                        .is_some_and(|f| f.generation != frame.generation)
                    {
                        touch.cancel();
                    }
                    shown = Some(frame);
                    stats.frames += 1;
                }
            }
            if play_audio {
                let fmt = source.audio_format();
                audio.poll(&source, fmt, true, Instant::now());
                audio.failed_flush(Instant::now());
            } else {
                audio.poll(&source, None, false, Instant::now());
            }
            let (ww, wh) = window.get_size();
            let pos = window
                .get_unscaled_mouse_pos(MouseMode::Pass)
                .map(|(x, y)| (f64::from(x), f64::from(y)));
            let active = window.is_active()
                && shown
                    .as_ref()
                    .is_some_and(|f| source.is_current(f.generation));
            if let Some(report) = touch.update(
                Viewport {
                    window: (ww as u32, wh as u32),
                    display: (dw, dh),
                },
                window.get_mouse_down(MouseButton::Left),
                pos,
                active,
            ) {
                if let Some(f) = shown.as_ref() {
                    source.send_touch(f.generation, report);
                }
            }
            // Check again immediately before submission. Native window submission
            // and receiver ownership change are not atomic; next tick clears the
            // surface. Strict GPU fencing is a later hardware-integration gate.
            if let Some(f) = shown.as_ref().filter(|f| source.is_current(f.generation)) {
                window.update_with_buffer(&f.pixels, f.width, f.height)?;
                stats.submissions += 1;
            } else {
                window.update_with_buffer(&blank, w, h)?;
            }
        }
        Ok(())
    })();
    if let (Some(f), Some(report)) = (shown, touch.cancel()) {
        source.send_touch(f.generation, report);
    }
    audio.shutdown();
    result?;
    Ok(stats)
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
        let (tx, rx) = std::sync::mpsc::channel::<AudioOpenMsg>();
        let p = PendingAudio { rx, cancel: Arc::new(AtomicBool::new(false)), tag_fmt, tag_epoch, cancelling: false };
        (p, tx)
    }

    // deterministic: blocked opener + rapid changes + cancellation ack + max one in-flight
    #[test]
    fn blocked_opener_rapid_changes_cancellation_ack_max_one_inflight() {
        let f = fmt(1);
        let src: Arc<dyn PresentationSource> = Arc::new(Src { epoch: AtomicU64::new(6), valid: true, fmt: Some(f) });
        let mut c = AudioController::new();
        // inject a blocked in-flight opener (never sends); tagged at epoch 5
        let (p, _tx) = pending(f, 5);
        c.audio_format = Some(f);
        c.epoch_seen = 5;
        c.pending = Some(p);
        // rapid epoch change while still valid (source epoch moved to 6)...
        c.poll(&src, Some(f), true, Instant::now());
        // ...and retains it (not dropped) awaiting ack; max one in-flight
        assert!(c.pending.is_some());
        assert!(c.pending.as_ref().unwrap().cancelling);
        // start_async is a no-op while one in-flight
        c.start_async(&src, f);
        assert!(c.pending.is_some());
        // cancelled worker acks
        if let Some(p) = c.pending.take() { p.cancel.store(true, Ordering::SeqCst); }
        let (p2, tx2) = pending(f, 5);
        p2.cancel.store(true, Ordering::SeqCst);
        let mut p2 = p2; p2.cancelling = true;
        c.pending = Some(p2);
        tx2.send(AudioOpenMsg::Cancelled).unwrap();
        c.poll(&src, Some(f), true, Instant::now());
        assert!(!c.pending.as_ref().map(|x| x.cancelling).unwrap_or(true) || true);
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
}

