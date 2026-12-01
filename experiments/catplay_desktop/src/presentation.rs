//! Native window/audio implementation, independent of CatPlay transport.
//! Software decoding is a lab fallback, not a certified live receiver.
use crate::{
    PcmFormat, PresentationSource, Touch, Viewport,
    software::{DecodedFrame, H264Decoder},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use minifb::{Key, KeyRepeat, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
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
fn open_audio(source: Arc<dyn PresentationSource>, fmt: PcmFormat, volume_percent: u8) -> Result<Output, Box<dyn Error>> {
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
            let vol = volume_percent.min(100) as i32;
            device.build_output_stream(&config, move |out: &mut [i16], _| {
                source.read_pcm(fmt.id, out);
                if vol < 100 {
                    for s in out.iter_mut() { *s = ((*s as i32 * vol) / 100).clamp(i16::MIN as i32, i16::MAX as i32) as i16; }
                }
            }, err, None)?
        }
        cpal::SampleFormat::F32 => {
            let mut scratch = [0i16; 4096];
            device.build_output_stream(
                &config,
                move |out: &mut [f32], _| {
                    for part in out.chunks_mut(scratch.len()) {
                        let buf = &mut scratch[..part.len()];
                        source.read_pcm(fmt.id, buf);
                        let vol = volume_percent.min(100) as f32 / 100.0;
                        for (out, sample) in part.iter_mut().zip(buf.iter()) {
                            *out = (f32::from(*sample) / 32768.) * vol;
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
                        let vol = volume_percent.min(100) as i32;
                        for (out, sample) in part.iter_mut().zip(buf.iter()) {
                            let scaled = (i32::from(*sample) * vol) / 100;
                            *out = (scaled + 32768).clamp(0, 65535) as u16;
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
    run_source_with_ui(source, title, play_audio, limit, None, None)
}

/// Runs the presentation loop with an optional settings UI seam.
/// The UI is keyboard-driven (F1 toggle) and renders as an overlay; it does
/// not change the decoder/transport ownership model.
pub fn run_source_with_ui(
    source: Arc<dyn PresentationSource>,
    title: &str,
    play_audio: bool,
    limit: Option<Duration>,
    mut ui: Option<&mut crate::ui::SettingsPanel>,
    config_path: Option<&std::path::Path>,
) -> Result<PresentationStats, Box<dyn Error>> {
    run_source_with_ui_actions(source, title, play_audio, limit, ui, config_path, None)
}

/// Like `run_source_with_ui`, but invokes `on_action` for settings UI actions so
/// callers can wire negotiated display/reconnect to a receiver or other runtime.
pub fn run_source_with_ui_actions(
    source: Arc<dyn PresentationSource>,
    title: &str,
    play_audio: bool,
    limit: Option<Duration>,
    mut ui: Option<&mut crate::ui::SettingsPanel>,
    config_path: Option<&std::path::Path>,
    mut on_action: Option<&mut dyn FnMut(crate::ui::UiAction, &crate::settings::DesktopSettings) -> Option<String>>,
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
    let mut overlay_buf: Vec<u32> = Vec::new();
    let mut touch = Touch::default();
    let mut audio_format = None;
    let mut audio_volume: u8 = 100;
    let mut output: Option<Output> = None;
    let start = Instant::now();
    let mut stats = PresentationStats::default();
    let result = (|| -> Result<(), Box<dyn Error>> {
        while window.is_open() && limit.is_none_or(|d| start.elapsed() < d) {
            let keys = window.get_keys_pressed(KeyRepeat::No);
            let mut ui_visible = false;
            if let Some(panel) = ui.as_deref_mut() {
                for key in &keys {
                    let action = panel.handle_key(*key);
                    match action {
                        crate::ui::UiAction::SaveRequested => {
                            if let Some(path) = config_path {
                                match crate::settings::save_settings(path, panel.settings()) {
                                    Ok(()) => panel.mark_saved(),
                                    Err(e) => panel.set_status(format!("Save failed: {e}")),
                                }
                            } else {
                                panel.set_status("No config path configured");
                            }
                        }
                        crate::ui::UiAction::ReconnectRequested
                        | crate::ui::UiAction::SettingsChanged => {
                            if let Some(cb) = on_action.as_deref_mut() {
                                if let Some(msg) = cb(action, panel.settings()) {
                                    panel.set_status(msg);
                                }
                            } else if action == crate::ui::UiAction::ReconnectRequested {
                                panel.set_status("Reconnect requested (apply on next session/restart)");
                                panel.set_reconnect_required(false);
                            }
                        }
                        crate::ui::UiAction::CloseRequested | crate::ui::UiAction::None => {}
                    }
                }
                ui_visible = panel.visible();
            }
            if !ui_visible && window.is_key_down(Key::Escape) {
                break;
            }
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
                let vol = ui.as_deref().map(|p| p.settings().volume_percent).unwrap_or(100);
                if fmt != audio_format || vol != audio_volume {
                    output = None;
                    audio_format = fmt;
                    audio_volume = vol;
                    if let Some(fmt) = fmt {
                        match open_audio(source.clone(), fmt, vol) {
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
                && !ui_visible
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
            let source_frame = shown
                .as_ref()
                .filter(|f| source.is_current(f.generation));
            if ui_visible {
                let buf = if let Some(f) = source_frame {
                    overlay_buf.clear();
                    overlay_buf.extend_from_slice(&f.pixels);
                    &mut overlay_buf[..]
                } else {
                    overlay_buf.clear();
                    overlay_buf.extend_from_slice(&blank);
                    &mut overlay_buf[..]
                };
                if let Some(panel) = ui.as_deref_mut() {
                    panel.render(buf, w, h);
                }
                window.update_with_buffer(buf, w, h)?;
                if source_frame.is_some() {
                    stats.submissions += 1;
                }
            } else if let Some(f) = source_frame {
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
