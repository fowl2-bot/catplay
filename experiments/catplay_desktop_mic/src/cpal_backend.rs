#![cfg(feature = "cpal-capture")]

use crate::microphone::{
    CaptureError, MicrophoneConfig, MicrophoneDevice, MicrophoneSource, PcmSampleConverter,
    write_samples_to_ring, write_silence_to_ring,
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
}

impl CpalMicrophoneSource {
    pub fn new(config: MicrophoneConfig) -> Self {
        Self { config, stream: None }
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
        if format.channels_per_frame == 0 || format.sample_rate == 0 {
            return Err(CaptureError::FormatUnsupported(
                "invalid negotiated format".into(),
            ));
        }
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

        let target_rate = cpal::SampleRate(format.sample_rate);
        let target_channels = format.channels_per_frame;
        let configs = device
            .supported_input_configs()
            .map_err(|e| CaptureError::DeviceUnavailable(e.to_string()))?;
        let supported = configs
            .filter(|c| c.channels() == target_channels && c.min_sample_rate() <= target_rate && target_rate <= c.max_sample_rate())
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
            .ok_or_else(|| {
                CaptureError::FormatUnsupported(format!(
                    "no input config for {}ch {}Hz",
                    target_channels, format.sample_rate
                ))
            })?
            .with_sample_rate(target_rate);
        let stream_config = supported.config();

        let converter = self.config.converter.clone();
        let err_running = running.clone();
        let err_generation = generation.clone();
        let err_active = active_generation;
        let err_cb = move |_err: cpal::StreamError| {
            // Fence: only invalidate if this stream is still the active generation.
            if err_generation.load(Ordering::Acquire) == err_active {
                err_running.store(false, Ordering::Release);
                err_generation.fetch_add(1, Ordering::AcqRel);
            }
        };

        let channels = target_channels as usize;
        let stream = match supported.sample_format() {
            cpal::SampleFormat::I16 => build_i16_stream(
                &device,
                &stream_config,
                ring,
                control,
                running,
                generation,
                active_generation,
                channels,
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
                channels,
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
                channels,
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
}

type Converter = Option<Arc<Mutex<dyn PcmSampleConverter>>>;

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
        // Contention: no allocation/blocking. Drop this chunk and let silence/underrun
        // handling preserve bounded behavior.
        return (0, 0);
    }
    let n = input.len().min(output.len());
    output[..n].copy_from_slice(&input[..n]);
    (n, n)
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
    channels: usize,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let mut scratch = vec![0i16; 4096];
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
                    let out_cap = scratch.len();
                    let (consumed, produced) = convert_or_passthrough(in_chunk, &mut scratch[..out_cap], &converter);
                    if consumed == 0 && produced == 0 {
                        // Converter contention or no progress: fill silence for this callback.
                        let silence = in_chunk.len();
                        let wrote = write_silence_to_ring(&mut ring, silence, channels);
                        if wrote > 0 {
                            control.added_data_to_ring();
                        }
                        break;
                    }
                    in_off += consumed;
                    if produced > 0 {
                        let wrote = write_samples_to_ring(&mut ring, &scratch[..produced], channels);
                        if wrote > 0 {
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
    channels: usize,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let mut input_i16 = vec![0i16; 4096];
    let mut scratch = vec![0i16; 4096];
    device
        .build_input_stream(
            config,
            move |data: &[f32], _| {
                if !should_capture(&running, &generation, active_generation) {
                    return;
                }
                for chunk in data.chunks(input_i16.len()) {
                    for (dst, &s) in input_i16[..chunk.len()].iter_mut().zip(chunk.iter()) {
                        let s = (s * 32768.0).clamp(-32768.0, 32767.0);
                        *dst = s as i16;
                    }
                    let input = &input_i16[..chunk.len()];
                    let mut in_off = 0usize;
                    while in_off < input.len() {
                        let in_chunk = &input[in_off..];
                        let (consumed, produced) = convert_or_passthrough(in_chunk, &mut scratch[..], &converter);
                        if consumed == 0 && produced == 0 {
                            let silence = in_chunk.len();
                            let wrote = write_silence_to_ring(&mut ring, silence, channels);
                            if wrote > 0 {
                                control.added_data_to_ring();
                            }
                            break;
                        }
                        in_off += consumed;
                        if produced > 0 {
                            let wrote = write_samples_to_ring(&mut ring, &scratch[..produced], channels);
                            if wrote > 0 {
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
    channels: usize,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let mut input_i16 = vec![0i16; 4096];
    let mut scratch = vec![0i16; 4096];
    device
        .build_input_stream(
            config,
            move |data: &[u16], _| {
                if !should_capture(&running, &generation, active_generation) {
                    return;
                }
                for chunk in data.chunks(input_i16.len()) {
                    for (dst, &s) in input_i16[..chunk.len()].iter_mut().zip(chunk.iter()) {
                        *dst = (i32::from(s) - 32768) as i16;
                    }
                    let input = &input_i16[..chunk.len()];
                    let mut in_off = 0usize;
                    while in_off < input.len() {
                        let in_chunk = &input[in_off..];
                        let (consumed, produced) = convert_or_passthrough(in_chunk, &mut scratch[..], &converter);
                        if consumed == 0 && produced == 0 {
                            let silence = in_chunk.len();
                            let wrote = write_silence_to_ring(&mut ring, silence, channels);
                            if wrote > 0 {
                                control.added_data_to_ring();
                            }
                            break;
                        }
                        in_off += consumed;
                        if produced > 0 {
                            let wrote = write_samples_to_ring(&mut ring, &scratch[..produced], channels);
                            if wrote > 0 {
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
