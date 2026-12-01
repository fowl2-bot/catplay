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
    Cpal { _stream: cpal::Stream, failed: Arc<AtomicBool> },
    Session(crate::audio_session::SessionOutput),
}

impl Output {
    fn failed(&self) -> bool {
        match self {
            Self::Cpal { failed, .. } => failed.load(Ordering::Acquire),
            Self::Session(s) => s.failed().load(Ordering::Acquire),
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

fn fill_i16_output(source: &dyn PresentationSource, fmt: PcmFormat, converter: &mut Option<AudioConverter>, out: &mut [i16]) {
    crate::audio_session::fill_output_i16(source, fmt, converter, out)
}

fn open_cpal_output(source: Arc<dyn PresentationSource>, fmt: PcmFormat) -> Result<Output, Box<dyn Error>> {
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
        cpal::SampleFormat::I16 => device.build_output_stream(
            &config,
            move |out: &mut [i16], _| {
                fill_i16_output(source.as_ref(), fmt, &mut converter, out);
            },
            err,
            None,
        )?,
        cpal::SampleFormat::F32 => {
            let mut i16_scratch = vec![0i16; CALLBACK_SCRATCH_FRAMES * dst.channels as usize];
            device.build_output_stream(
                &config,
                move |out: &mut [f32], _| {
                    for part in out.chunks_mut(i16_scratch.len()) {
                        let buf = &mut i16_scratch[..part.len()];
                        fill_i16_output(source.as_ref(), fmt, &mut converter, buf);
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
                        fill_i16_output(source.as_ref(), fmt, &mut converter, buf);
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
    stream.play()?;
    Ok(Output::Cpal { _stream: stream, failed })
}

fn open_audio(source: Arc<dyn PresentationSource>, fmt: PcmFormat) -> Result<Output, Box<dyn Error>> {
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
                match crate::audio_session::spawn_session_output(source.clone(), fmt, dst, &target, decision.effective) {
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
                        return open_cpal_output(source, fmt);
                    }
                }
            }

            if decision.effective == crate::audio_session::AudioBackend::Pulse && !elevated {
                #[cfg(target_os = "linux")]
                {
                    let target = crate::audio_session::current_session_target().map_err(|e| format!("pulse backend unavailable: {e}"))?;
                    let dst_channels = if matches!(src.channels, 1 | 2) { src.channels } else { 2 };
                    let dst = AudioSpec::new(48_000, dst_channels);
                    match crate::audio_session::spawn_session_output(
                        source.clone(),
                        fmt,
                        dst,
                        &target,
                        crate::audio_session::AudioBackend::Pulse,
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
                            return open_cpal_output(source, fmt);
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
        crate::audio_session::AudioBackend::Cpal | crate::audio_session::AudioBackend::Auto => open_cpal_output(source, fmt),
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

enum AudioOpen {
    Pending(std::sync::mpsc::Receiver<Result<Output, String>>, Arc<AtomicBool>),
}

struct AudioController {
    output: Option<Output>,
    pending: Option<AudioOpen>,
    audio_format: Option<PcmFormat>,
    retry_count: u32,
    next_retry_at: Option<Instant>,
    epoch_seen: u64,
    /// While ownership is invalid we flush + hold output silence.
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
    fn cancel_pending(&mut self) {
        if let Some(AudioOpen::Pending(_, cancel)) = self.pending.take() {
            cancel.store(true, Ordering::Release);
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
    /// Poll once (non-blocking). Drives off-UI startup, bounded retry, cancel,
    /// format-change cancellation, and stop/flush on ownership change.
    fn poll(&mut self, source: &Arc<dyn PresentationSource>, fmt_key: Option<PcmFormat>, play_audio: bool, now: Instant) {
        if !play_audio {
            self.cancel_pending();
            self.stop_flush_output();
            self.audio_format = None;
            return;
        }
        // Format change / revoke cancels in-flight startup + flushes output.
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
        // Ownership revoke: stop/flush helper buffered audio; hold silence.
        let valid = source.audio_valid(fmt.id);
        let epoch = source.audio_epoch(fmt.id);
        if !valid {
            self.invalidate();
            return;
        }
        if self.revoked || epoch != self.epoch_seen {
            // ownership changed/acquired: flush stale helper audio.
            if self.revoked || self.output.is_some() {
                self.stop_flush_output();
            }
            self.revoked = false;
            self.epoch_seen = epoch;
            self.retry_count = 0;
            self.next_retry_at = None;
        }
        // Reap an off-UI startup result.
        if let Some(AudioOpen::Pending(rx, _)) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(o)) => {
                    self.pending = None;
                    self.output = Some(o);
                    self.retry_count = 0;
                }
                Ok(Err(e)) => {
                    self.pending = None;
                    self.retry_count += 1;
                    if self.retry_count < AUDIO_MAX_RETRIES {
                        self.next_retry_at = Some(now + AUDIO_RETRY_BACKOFF);
                    } else {
                        eprintln!("audio unavailable after bounded retries ({}): {e}", self.retry_count);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.retry_count += 1;
                    if self.retry_count < AUDIO_MAX_RETRIES {
                        self.next_retry_at = Some(now + AUDIO_RETRY_BACKOFF);
                    }
                }
            }
        }
        // Bounded retry scheduling.
        if self.output.is_none() && self.pending.is_none() {
            let ready = self.next_retry_at.is_none_or(|t| now >= t);
            if ready && self.retry_count < AUDIO_MAX_RETRIES {
                self.start_async(source, fmt);
            }
        }
    }
    fn start_async(&mut self, source: &Arc<dyn PresentationSource>, fmt: PcmFormat) {
        // Move bounded startup OFF the UI thread. At most one in flight.
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<Result<Output, String>>();
        let src = source.clone();
        let cancel_worker = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("catplay-audio-open".to_string())
            .spawn(move || {
                let result = open_audio(src, fmt).map_err(|e| e.to_string());
                if cancel_worker.load(Ordering::Acquire) {
                    if let Ok(o) = result {
                        drop(o); // flush produced helper on cancellation
                    }
                    return;
                }
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => self.pending = Some(AudioOpen::Pending(rx, cancel)),
            Err(e) => {
                self.retry_count += 1;
                self.next_retry_at = Some(std::time::Instant::now() + AUDIO_RETRY_BACKOFF);
                eprintln!("audio startup worker spawn failed: {e}");
            }
        }
    }
    fn failed_flush(&mut self) {
        if self.output_failed() {
            self.stop_flush_output();
            self.retry_count = 0;
            self.next_retry_at = None;
            eprintln!("audio device failed; flushing and bounded-retrying");
        }
    }
    fn shutdown(&mut self) {
        self.cancel_pending();
        self.stop_flush_output();
    }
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
                audio.failed_flush();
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
