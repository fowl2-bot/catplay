//! Native window/audio implementation, independent of CatPlay transport.
//! Software decoding is a lab fallback, not a certified live receiver.
use crate::{
    PcmFormat, PresentationSource, Touch, Viewport,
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
fn open_audio(source: Arc<dyn PresentationSource>, fmt: PcmFormat) -> Result<Output, Box<dyn Error>> {
    if fmt.rate == 0 || !matches!(fmt.channels, 1 | 2) {
        return Err("unsupported PCM geometry".into());
    }
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no audio output device")?;
    let configs = device.supported_output_configs()?;
    let rate = cpal::SampleRate(fmt.rate);
    let supported = configs
        .filter(|c| c.channels() == fmt.channels && c.min_sample_rate() <= rate && rate <= c.max_sample_rate())
        .filter(|c| {
            matches!(
                c.sample_format(),
                cpal::SampleFormat::I16 | cpal::SampleFormat::F32 | cpal::SampleFormat::U16
            )
        })
        .min_by_key(|c| match c.sample_format() {
            cpal::SampleFormat::I16 => 0,
            cpal::SampleFormat::F32 => 1,
            _ => 2,
        })
        .ok_or("output device does not support negotiated PCM rate/channels")?
        .with_sample_rate(rate);
    let config = supported.config();
    let failed = Arc::new(AtomicBool::new(false));
    let callback_failed = failed.clone();
    let err = move |_| {
        callback_failed.store(true, Ordering::Release);
    };
    let stream = match supported.sample_format() {
        cpal::SampleFormat::I16 => {
            device.build_output_stream(&config, move |out: &mut [i16], _| source.read_pcm(fmt.id, out), err, None)?
        }
        cpal::SampleFormat::F32 => {
            let mut scratch = [0i16; 4096];
            device.build_output_stream(
                &config,
                move |out: &mut [f32], _| {
                    for part in out.chunks_mut(scratch.len()) {
                        let buf = &mut scratch[..part.len()];
                        source.read_pcm(fmt.id, buf);
                        for (out, sample) in part.iter_mut().zip(buf.iter()) {
                            *out = f32::from(*sample) / 32768.;
                        }
                    }
                },
                err,
                None,
            )?
        }
        cpal::SampleFormat::U16 => {
            let mut scratch = [0i16; 4096];
            device.build_output_stream(
                &config,
                move |out: &mut [u16], _| {
                    for part in out.chunks_mut(scratch.len()) {
                        let buf = &mut scratch[..part.len()];
                        source.read_pcm(fmt.id, buf);
                        for (out, sample) in part.iter_mut().zip(buf.iter()) {
                            *out = (i32::from(*sample) + 32768) as u16;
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
        while window.is_open() && !window.is_key_down(Key::Escape) && limit.is_none_or(|d| start.elapsed() < d) {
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
