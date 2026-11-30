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

#[derive(Clone, Copy, Debug)]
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
    let dst_channels = converter
        .as_ref()
        .map(|c| c.dst().channels as usize)
        .unwrap_or(fmt.channels as usize);
    if dst_channels == 0 || out.len() % dst_channels != 0 {
        out.fill(0);
        return;
    }
    let Some(conv) = converter.as_mut() else {
        source.read_pcm(fmt.id, out);
        return;
    };
    let dst_frames = out.len() / dst_channels;
    let mut produced = 0usize;
    while produced < dst_frames {
        let remaining = dst_frames - produced;
        let want_src = conv.max_src_frames_for(remaining).max(1);
        let src_channels = conv.src().channels as usize;
        let max_scratch_frames = conv.input_scratch_capacity_frames();
        let src_frames = want_src.min(max_scratch_frames).max(1);
        let in_buf = conv.input_scratch_mut(src_frames);
        let actual_src_frames = in_buf.len() / src_channels.max(1);
        if actual_src_frames == 0 {
            for s in &mut out[produced * dst_channels..] {
                *s = 0;
            }
            break;
        }
        in_buf.fill(0);
        source.read_pcm(fmt.id, in_buf);
        let out_off = produced * dst_channels;
        let (consumed, got) = conv.convert_from_scratch(actual_src_frames, &mut out[out_off..]);
        if got == 0 {
            for s in &mut out[out_off..] {
                *s = 0;
            }
            break;
        }
        produced += got;
        if consumed == 0 && conv.input_scratch_capacity_frames() == 0 {
            for s in &mut out[produced * dst_channels..] {
                *s = 0;
            }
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
    Ok(Output { _stream: stream, failed })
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
    let mut audio_format = None;
    let mut output: Option<Output> = None;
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
    drop(output);
    result?;
    Ok(stats)
}
