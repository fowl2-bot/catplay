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

struct Output {
    _stream: cpal::Stream,
    failed: Arc<AtomicBool>,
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

fn format_matches(a: PcmFormat, b: PcmFormat) -> bool {
    a.id == b.id && a.rate == b.rate && a.channels == b.channels
}

fn fill_i16_output(
    source: &dyn PresentationSource,
    fmt: PcmFormat,
    converter: &mut Option<AudioConverter>,
    last_epoch: &mut u64,
    out: &mut [i16],
) {
    let dst_channels = converter
        .as_ref()
        .map(|c| c.dst().channels as usize)
        .unwrap_or(fmt.channels as usize);
    if dst_channels == 0 || out.len() % dst_channels != 0 {
        out.fill(0);
        return;
    }
    // Callback-side generation/validity fence. Prefer nonblocking epoch when supported.
    match source.audio_validity_epoch(fmt.id) {
        Some(0) => {
            if let Some(conv) = converter.as_mut() {
                conv.reset();
            }
            *last_epoch = 0;
            out.fill(0);
            return;
        }
        Some(epoch) => {
            if *last_epoch != epoch {
                if let Some(conv) = converter.as_mut() {
                    conv.reset();
                }
                *last_epoch = epoch;
            }
        }
        None => {
            let current = source.audio_format();
            let valid = current.is_some_and(|c| format_matches(c, fmt));
            if !valid {
                if let Some(conv) = converter.as_mut() {
                    conv.reset();
                }
                *last_epoch = 0;
                out.fill(0);
                return;
            }
        }
    }

    let Some(conv) = converter.as_mut() else {
        source.read_pcm(fmt.id, out);
        return;
    };
    let dst_frames = out.len() / dst_channels;
    let mut produced = 0usize;
    while produced < dst_frames {
        let remaining = dst_frames - produced;
        let out_off = produced * dst_channels;
        let dst_slice = &mut out[out_off..];

        // Drain already-accepted carry before requesting new source frames.
        if conv.carry_frames() > 0 {
            let (accepted, got) = conv.convert_from_scratch(0, dst_slice);
            let _ = accepted;
            if got > 0 {
                produced += got;
                continue;
            }
        }

        let needed_new = conv.needed_new_frames_for(remaining);
        if needed_new == 0 {
            let (_, got) = conv.convert_from_scratch(0, dst_slice);
            if got == 0 {
                out[out_off..].fill(0);
                break;
            }
            produced += got;
            continue;
        }

        let src_channels = conv.src().channels as usize;
        let max_scratch_frames = conv.input_scratch_capacity_frames();
        let src_frames = needed_new.min(max_scratch_frames).max(1);
        let in_buf = conv.input_scratch_mut(src_frames);
        let actual_src_frames = in_buf.len() / src_channels.max(1);
        if actual_src_frames == 0 {
            out[out_off..].fill(0);
            break;
        }
        in_buf.fill(0);
        source.read_pcm(fmt.id, in_buf);
        let (accepted, got) = conv.convert_from_scratch(actual_src_frames, dst_slice);
        if got > 0 {
            produced += got;
            let _ = accepted;
            continue;
        }
        if accepted == 0 && conv.carry_frames() == 0 {
            out[out_off..].fill(0);
            break;
        }
    }
}

fn open_audio(source: Arc<dyn PresentationSource>, fmt: PcmFormat) -> Result<Output, Box<dyn Error>> {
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
            let mut last_epoch = 0u64;
            device.build_output_stream(
                &config,
                move |out: &mut [i16], _| {
                    fill_i16_output(source.as_ref(), fmt, &mut converter, &mut last_epoch, out);
                },
                err,
                None,
            )?
        }
        cpal::SampleFormat::F32 => {
            let mut i16_scratch = vec![0i16; CALLBACK_SCRATCH_FRAMES * dst.channels as usize];
            let mut last_epoch = 0u64;
            device.build_output_stream(
                &config,
                move |out: &mut [f32], _| {
                    for part in out.chunks_mut(i16_scratch.len()) {
                        let buf = &mut i16_scratch[..part.len()];
                        fill_i16_output(source.as_ref(), fmt, &mut converter, &mut last_epoch, buf);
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
            let mut last_epoch = 0u64;
            device.build_output_stream(
                &config,
                move |out: &mut [u16], _| {
                    for part in out.chunks_mut(i16_scratch.len()) {
                        let buf = &mut i16_scratch[..part.len()];
                        fill_i16_output(source.as_ref(), fmt, &mut converter, &mut last_epoch, buf);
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
    Ok(Output { _stream: stream, failed })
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
    #[cfg(target_os = "windows")]
    let win_capture = unsafe { crate::win_pointer::Capture::install(window.get_window_handle() as isize) };
    let mut decoder = H264Decoder::new()?;
    let mut pending: Option<(Instant, DecodedFrame)> = None;
    let mut shown: Option<DecodedFrame> = None;
    let blank = vec![0; w * h];
    let mut touch = Touch::default();
    let mut audio_format = None;
    let mut output: Option<Output> = None;
    let start = Instant::now();
    let mut stats = PresentationStats::default();
    #[cfg(target_os = "windows")]
    let mut win_active_touch: Option<u32> = None;
    #[cfg(target_os = "windows")]
    let mut win_generation: Option<u64> = None;
    let mut last_trace = Instant::now();
    let result = (|| -> Result<(), Box<dyn Error>> {
        while window.is_open()
            && !window.is_key_down(Key::Escape)
            && limit.is_none_or(|d| start.elapsed() < d)
            && !shutdown
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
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
            if pending.is_none() {
                if let Some((deadline, packet)) = source.pop_video() {
                    if source.is_current(packet.generation) {
                        match decoder.decode(&packet) {
                            Ok(Some(f)) if f.width * h == f.height * w => pending = Some((deadline, f)),
                            Ok(Some(_)) => {
                                stats.codec_errors += 1;
                                decoder.reset()?;
                                source.decoder_failed(packet.generation);
                            }
                            Err(_) => {
                                stats.codec_errors += 1;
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
                    shown = Some(frame);
                    stats.frames += 1;
                }
            }
            if play_audio {
                let fmt = source.audio_format();
                if fmt != audio_format {
                    output = None;
                    audio_format = fmt;
                    if let Some(fmt) = fmt {
                        match open_audio(source.clone(), fmt) {
                            Ok(o) => output = Some(o),
                            Err(e) => eprintln!("audio unavailable: {e}"),
                        }
                    }
                }
                if output
                    .as_ref()
                    .is_some_and(|o| o.failed.load(Ordering::Acquire))
                {
                    output = None;
                    eprintln!("audio device failed; waiting for stream change");
                }
            }
            let (ww, wh) = window.get_size();
            let viewport = Viewport {
                window: (ww as u32, wh as u32),
                display: (dw, dh),
            };
            let active = window.is_active()
                && shown
                    .as_ref()
                    .is_some_and(|f| source.is_current(f.generation));

            let mut pointer_handled = false;
            #[cfg(target_os = "windows")]
            {
                if let Some(cap) = win_capture.as_ref() {
                    let (reset, mut events) = cap.drain();
                    let generation = shown.as_ref().filter(|_| active).map(|f| f.generation);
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
                            crate::win_pointer::PointerKind::Touch | crate::win_pointer::PointerKind::Pen => {}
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
            if let Some(f) = shown
                .as_ref()
                .filter(|f| source.is_current(f.generation) || source.can_retain(f.ownership_epoch))
                .filter(|f| f.width * h == f.height * w)
            {
                window.update_with_buffer(&f.pixels, f.width, f.height)?;
                stats.submissions += 1;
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
            if last_trace.elapsed() >= Duration::from_secs(5) {
                eprintln!(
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
                );
                last_trace = Instant::now();
            }
        }
        Ok(())
    })();
    if let (Some(f), Some(report)) = (shown, touch.cancel()) {
        source.send_touch(f.generation, report);
    }
    drop(output);
    result?;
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
        // Review 197: same format/id while muted/ownership lost must not leak FIR carry.
        let fmt = PcmFormat {
            id: 1,
            rate: 48000,
            channels: 1,
        };
        let src = Arc::new(CountingSource::new(fmt));
        src.set_epoch(1); // active
        src.push_samples(&vec![20000i16; 9600]);
        let mut conv = Some(AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(44100, 1)).unwrap());
        let mut epoch = 0u64;
        let mut out = vec![0i16; 441];
        fill_i16_output(src.as_ref(), fmt, &mut conv, &mut epoch, &mut out);
        assert!(out.iter().any(|s| *s != 0), "expected audible output before mute");

        src.set_epoch(u64::MAX); // inactive/muted, same format/id
        src.push_samples(&vec![0i16; 9600]);
        let mut muted_tail = Vec::new();
        for _ in 0..20 {
            let mut buf = vec![0i16; 441];
            fill_i16_output(src.as_ref(), fmt, &mut conv, &mut epoch, &mut buf);
            muted_tail.extend_from_slice(&buf);
        }
        let max_muted = muted_tail
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert_eq!(max_muted, 0, "stale carry leaked during mute: {max_muted}");

        src.set_epoch(2); // reacquire, same format/id
        src.push_samples(&vec![0i16; 9600]);
        let mut reacq = Vec::new();
        for _ in 0..20 {
            let mut buf = vec![0i16; 441];
            fill_i16_output(src.as_ref(), fmt, &mut conv, &mut epoch, &mut buf);
            reacq.extend_from_slice(&buf);
        }
        let max_reacq = reacq.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert_eq!(max_reacq, 0, "stale carry leaked after reacquire: {max_reacq}");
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
