#![cfg(feature = "cpal-capture")]

use crate::microphone::{
    CaptureError, MicrophoneConfig, MicrophoneDevice, MicrophoneSource, PcmFormat,
    PcmSampleConverter, write_samples_to_ring, write_silence_to_ring,
};
use catplay_carplay::audio::{AudioRecorderControl, AudioStreamBasicDescription, RingProducer};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

pub struct CpalMicrophoneSource {
    config: MicrophoneConfig,
    stream: Option<cpal::Stream>,
    error: Arc<AtomicBool>,
}

impl CpalMicrophoneSource {
    pub fn new(config: MicrophoneConfig) -> Self {
        Self {
            config,
            stream: None,
            error: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl MicrophoneSource for CpalMicrophoneSource {
    fn start(
        &mut self,
        ring: RingProducer<i16>,
        format: AudioStreamBasicDescription,
        control: AudioRecorderControl,
        running: Arc<AtomicBool>,
        generation: Arc<AtomicU64>,
        active_generation: u64,
    ) -> Result<(), CaptureError> {
        self.stop();
        self.error = Arc::new(AtomicBool::new(false));
        if format.channels_per_frame == 0 || format.sample_rate == 0 {
            return Err(CaptureError::FormatUnsupported(
                "invalid negotiated format".into(),
            ));
        }
        let negotiated = PcmFormat {
            sample_rate: format.sample_rate,
            channels: format.channels_per_frame,
        };

        let converter = self.config.converter.clone();
        if let Some(conv) = converter.as_ref() {
            let mut conv = conv
                .lock()
                .map_err(|_| CaptureError::Backend("converter mutex poisoned".into()))?;
            if conv.dest_format() != negotiated {
                return Err(CaptureError::FormatUnsupported(format!(
                    "converter dest {:?} does not match negotiated {:?}",
                    conv.dest_format(),
                    negotiated
                )));
            }
            conv.reset();
        }

        let source_format = converter
            .as_ref()
            .and_then(|c| c.lock().ok().map(|c| c.source_format()))
            .unwrap_or(negotiated);

        let host = cpal::default_host();
        let device = match &self.config.device {
            MicrophoneDevice::Default => host
                .default_input_device()
                .ok_or_else(|| CaptureError::DeviceUnavailable("no default input device".into()))?,
            MicrophoneDevice::Named(name) => {
                let mut found = None;
                let devices = host
                    .input_devices()
                    .map_err(|e| CaptureError::DeviceUnavailable(e.to_string()))?;
                for dev in devices {
                    if dev.name().ok().as_deref() == Some(name.as_str()) {
                        found = Some(dev);
                        break;
                    }
                }
                found.ok_or_else(|| CaptureError::DeviceUnavailable(name.clone()))?
            }
        };

        let supported = select_input_config(&device, source_format, converter.is_some())?;
        let stream_config = supported.config();
        let actual_source = PcmFormat {
            sample_rate: stream_config.sample_rate.0,
            channels: stream_config.channels,
        };
        // If no converter, actual must match negotiated. If converter present, converter must match actual source.
        if converter.is_none() {
            if actual_source != negotiated {
                return Err(CaptureError::FormatUnsupported(format!(
                    "no converter and source {:?} != negotiated {:?}",
                    actual_source, negotiated
                )));
            }
        } else if let Some(conv) = converter.as_ref() {
            let src = conv
                .lock()
                .map_err(|_| CaptureError::Backend("converter mutex poisoned".into()))?
                .source_format();
            if src != actual_source {
                return Err(CaptureError::FormatUnsupported(format!(
                    "converter source {:?} does not match selected device {:?}",
                    src, actual_source
                )));
            }
        }

        let err_running = running.clone();
        let err_generation = generation.clone();
        let err_active = active_generation;
        let err_flag = self.error.clone();
        err_flag.store(false, Ordering::Release);
        let err_cb = move |_err: cpal::StreamError| {
            // Single atomic generation claim to avoid check-then-act races (176 P1).
            if err_generation
                .compare_exchange(err_active, err_active.wrapping_add(1), Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                err_running.store(false, Ordering::Release);
                err_flag.store(true, Ordering::Release);
            }
        };

        let out_channels = negotiated.channels as usize;
        let in_channels = actual_source.channels as usize;
        let src_rate = actual_source.sample_rate;
        let dst_rate = negotiated.sample_rate;
        let stream = match supported.sample_format() {
            cpal::SampleFormat::I16 => build_i16_stream(
                &device,
                &stream_config,
                ring,
                control,
                running,
                generation,
                active_generation,
                in_channels,
                out_channels,
                src_rate,
                dst_rate,
                converter,
                err_cb,
            )?,
            cpal::SampleFormat::F32 => build_f32_stream(
                &device,
                &stream_config,
                ring,
                control,
                running,
                generation,
                active_generation,
                in_channels,
                out_channels,
                src_rate,
                dst_rate,
                converter,
                err_cb,
            )?,
            cpal::SampleFormat::U16 => build_u16_stream(
                &device,
                &stream_config,
                ring,
                control,
                running,
                generation,
                active_generation,
                in_channels,
                out_channels,
                src_rate,
                dst_rate,
                converter,
                err_cb,
            )?,
            _ => return Err(CaptureError::FormatUnsupported("sample format".into())),
        };
        stream
            .play()
            .map_err(|e| CaptureError::Backend(e.to_string()))?;
        self.stream = Some(stream);
        Ok(())
    }

    fn pause(&mut self) {
        if let Some(stream) = self.stream.as_ref() {
            let _ = stream.pause();
        }
    }

    fn resume(&mut self) {
        if let Some(stream) = self.stream.as_ref() {
            let _ = stream.play();
        }
    }

    fn stop(&mut self) {
        self.stream = None;
    }

    fn poll_error(&mut self) -> bool {
        self.error.load(Ordering::Acquire)
    }
}

type Converter = Option<Arc<Mutex<dyn PcmSampleConverter>>>;

fn select_input_config(
    device: &cpal::Device,
    source: PcmFormat,
    has_converter: bool,
) -> Result<cpal::SupportedStreamConfig, CaptureError> {
    let configs = device
        .supported_input_configs()
        .map_err(|e| CaptureError::DeviceUnavailable(e.to_string()))?;
    let mut matching = configs.filter(|c| {
        matches!(
            c.sample_format(),
            cpal::SampleFormat::I16 | cpal::SampleFormat::F32 | cpal::SampleFormat::U16
        )
    });

    let selected = if has_converter {
        // Converter present: prefer exact source format, else any config with same channels/rate, else any.
        let all: Vec<_> = matching.collect();
        all.iter()
            .filter(|c| c.channels() == source.channels && c.min_sample_rate().0 <= source.sample_rate && source.sample_rate <= c.max_sample_rate().0)
            .min_by_key(|c| sample_format_rank(c.sample_format()))
            .or_else(|| {
                all.iter()
                    .filter(|c| c.channels() == source.channels)
                    .min_by_key(|c| sample_format_rank(c.sample_format()))
            })
            .or_else(|| all.iter().min_by_key(|c| sample_format_rank(c.sample_format())))
            .cloned()
    } else {
        let rate = cpal::SampleRate(source.sample_rate);
        matching
            .filter(|c| c.channels() == source.channels && c.min_sample_rate() <= rate && rate <= c.max_sample_rate())
            .min_by_key(|c| sample_format_rank(c.sample_format()))
    };

    let supported = selected.ok_or_else(|| {
        CaptureError::FormatUnsupported(format!(
            "no supported input config for {}ch {}Hz",
            source.channels, source.sample_rate
        ))
    })?;

    let chosen_rate = if supported.min_sample_rate().0 <= source.sample_rate
        && source.sample_rate <= supported.max_sample_rate().0
    {
        cpal::SampleRate(source.sample_rate)
    } else {
        supported.max_sample_rate()
    };
    Ok(supported.with_sample_rate(chosen_rate))
}

fn sample_format_rank(f: cpal::SampleFormat) -> u8 {
    match f {
        cpal::SampleFormat::I16 => 0,
        cpal::SampleFormat::F32 => 1,
        cpal::SampleFormat::U16 => 2,
        _ => 3,
    }
}

fn should_capture(running: &AtomicBool, generation: &AtomicU64, active: u64) -> bool {
    running.load(Ordering::Acquire) && generation.load(Ordering::Acquire) == active
}

fn convert_or_passthrough(
    input: &[i16],
    output: &mut [i16],
    converter: &Converter,
) -> (usize, usize) {
    if let Some(conv) = converter.as_ref() {
        if let Ok(mut conv) = conv.try_lock() {
            return conv.convert(input, output);
        }
        return (0, 0);
    }
    let n = input.len().min(output.len());
    output[..n].copy_from_slice(&input[..n]);
    (n, n)
}

fn silence_samples_for_input(
    input_samples: usize,
    converter: &Converter,
    in_channels: usize,
    out_channels: usize,
    src_rate: u32,
    dst_rate: u32,
) -> usize {
    if let Some(conv) = converter.as_ref() {
        if let Ok(conv) = conv.try_lock() {
            return conv.output_samples_for_input(input_samples);
        }
        // Contention fallback: use cached immutable timing metadata (176 P2).
        let in_ch = in_channels.max(1);
        let out_ch = out_channels.max(1);
        let in_frames = input_samples / in_ch;
        let out_frames = if src_rate == 0 {
            in_frames
        } else {
            ((in_frames as u64 * dst_rate as u64) + src_rate as u64 - 1) / src_rate as u64
        } as usize;
        return out_frames.saturating_mul(out_ch);
    }
    input_samples
}

fn push_silence(
    ring: &mut RingProducer<i16>,
    control: &AudioRecorderControl,
    samples: usize,
    channels: usize,
) {
    let wrote = write_silence_to_ring(ring, samples, channels);
    if wrote > 0 {
        control.added_data_to_ring();
    }
}

#[allow(clippy::too_many_arguments)]
fn build_i16_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut ring: RingProducer<i16>,
    control: AudioRecorderControl,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    active_generation: u64,
    in_channels: usize,
    out_channels: usize,
    src_rate: u32,
    dst_rate: u32,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let mut scratch = vec![0i16; 8192];
    device
        .build_input_stream(
            config,
            move |data: &[i16], _| {
                if !should_capture(&running, &generation, active_generation) {
                    return;
                }
                let mut in_off = 0usize;
                while in_off < data.len() {
                    let in_chunk = &data[in_off..];
                    let in_chunk = &in_chunk[..(in_chunk.len() / in_channels) * in_channels];
                    if in_chunk.is_empty() {
                        break;
                    }
                    let out_cap = scratch.len();
                    let (consumed, produced) =
                        convert_or_passthrough(in_chunk, &mut scratch[..out_cap], &converter);
                    let consumed = (consumed / in_channels) * in_channels;
                    let produced = (produced / out_channels) * out_channels;
                    if consumed == 0 && produced == 0 {
                        let silence = silence_samples_for_input(in_chunk.len(), &converter, in_channels, out_channels, src_rate, dst_rate);
                        push_silence(&mut ring, &control, silence, out_channels);
                        break;
                    }
                    in_off += consumed;
                    if produced > 0 {
                        if !should_capture(&running, &generation, active_generation) {
                            break;
                        }
                        let wrote = write_samples_to_ring(&mut ring, &scratch[..produced], out_channels);
                        if wrote > 0 && should_capture(&running, &generation, active_generation) {
                            control.added_data_to_ring();
                        }
                    }
                }
            },
            err_cb,
            None,
        )
        .map_err(|e| CaptureError::Backend(e.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn build_f32_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut ring: RingProducer<i16>,
    control: AudioRecorderControl,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    active_generation: u64,
    in_channels: usize,
    out_channels: usize,
    src_rate: u32,
    dst_rate: u32,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let in_channels = in_channels.max(1);
    let in_chunk_samples = (4096 / in_channels) * in_channels;
    let mut input_i16 = vec![0i16; in_chunk_samples.max(in_channels)];
    let mut scratch = vec![0i16; 8192];
    device
        .build_input_stream(
            config,
            move |data: &[f32], _| {
                if !should_capture(&running, &generation, active_generation) {
                    return;
                }
                for chunk in data.chunks(input_i16.len()) {
                    let chunk = &chunk[..(chunk.len() / in_channels) * in_channels];
                    if chunk.is_empty() {
                        continue;
                    }
                    for (dst, &s) in input_i16[..chunk.len()].iter_mut().zip(chunk.iter()) {
                        let s = (s * 32768.0).clamp(-32768.0, 32767.0);
                        *dst = s as i16;
                    }
                    let input = &input_i16[..chunk.len()];
                    let mut in_off = 0usize;
                    while in_off < input.len() {
                        let in_chunk = &input[in_off..];
                        let (consumed, produced) =
                            convert_or_passthrough(in_chunk, &mut scratch[..], &converter);
                        let consumed = (consumed / in_channels) * in_channels;
                        let produced = (produced / out_channels.max(1)) * out_channels.max(1);
                        if consumed == 0 && produced == 0 {
                            let silence = silence_samples_for_input(in_chunk.len(), &converter, in_channels, out_channels.max(1), src_rate, dst_rate);
                            push_silence(&mut ring, &control, silence, out_channels.max(1));
                            break;
                        }
                        in_off += consumed;
                        if produced > 0 {
                            if !should_capture(&running, &generation, active_generation) {
                                break;
                            }
                            let wrote = write_samples_to_ring(&mut ring, &scratch[..produced], out_channels.max(1));
                            if wrote > 0 && should_capture(&running, &generation, active_generation) {
                                control.added_data_to_ring();
                            }
                        }
                    }
                }
            },
            err_cb,
            None,
        )
        .map_err(|e| CaptureError::Backend(e.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn build_u16_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut ring: RingProducer<i16>,
    control: AudioRecorderControl,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    active_generation: u64,
    in_channels: usize,
    out_channels: usize,
    src_rate: u32,
    dst_rate: u32,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let in_channels = in_channels.max(1);
    let in_chunk_samples = (4096 / in_channels) * in_channels;
    let mut input_i16 = vec![0i16; in_chunk_samples.max(in_channels)];
    let mut scratch = vec![0i16; 8192];
    device
        .build_input_stream(
            config,
            move |data: &[u16], _| {
                if !should_capture(&running, &generation, active_generation) {
                    return;
                }
                for chunk in data.chunks(input_i16.len()) {
                    let chunk = &chunk[..(chunk.len() / in_channels) * in_channels];
                    if chunk.is_empty() {
                        continue;
                    }
                    for (dst, &s) in input_i16[..chunk.len()].iter_mut().zip(chunk.iter()) {
                        *dst = (i32::from(s) - 32768) as i16;
                    }
                    let input = &input_i16[..chunk.len()];
                    let mut in_off = 0usize;
                    while in_off < input.len() {
                        let in_chunk = &input[in_off..];
                        let (consumed, produced) =
                            convert_or_passthrough(in_chunk, &mut scratch[..], &converter);
                        let consumed = (consumed / in_channels) * in_channels;
                        let produced = (produced / out_channels.max(1)) * out_channels.max(1);
                        if consumed == 0 && produced == 0 {
                            let silence = silence_samples_for_input(in_chunk.len(), &converter, in_channels, out_channels.max(1), src_rate, dst_rate);
                            push_silence(&mut ring, &control, silence, out_channels.max(1));
                            break;
                        }
                        in_off += consumed;
                        if produced > 0 {
                            if !should_capture(&running, &generation, active_generation) {
                                break;
                            }
                            let wrote = write_samples_to_ring(&mut ring, &scratch[..produced], out_channels.max(1));
                            if wrote > 0 && should_capture(&running, &generation, active_generation) {
                                control.added_data_to_ring();
                            }
                        }
                    }
                }
            },
            err_cb,
            None,
        )
        .map_err(|e| CaptureError::Backend(e.to_string()))
}
