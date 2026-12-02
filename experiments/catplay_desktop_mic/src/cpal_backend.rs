#![cfg(feature = "cpal-capture")]

use crate::microphone::{
    CaptureError, CaptureGate, CaptureHandoff, MicrophoneConfig, MicrophoneDevice, MicrophoneSource, PcmFormat,
    PcmSampleConverter,
};
use catplay_carplay::audio::{AudioRecorderControl, AudioStreamBasicDescription, RingProducer};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{Arc, Mutex, atomic::Ordering};

pub struct CpalMicrophoneSource {
    config: MicrophoneConfig,
    stream: Option<cpal::Stream>,
    gate: Option<CaptureGate>,
}

impl CpalMicrophoneSource {
    pub fn new(config: MicrophoneConfig) -> Self {
        Self {
            config,
            stream: None,
            gate: None,
        }
    }
}

impl MicrophoneSource for CpalMicrophoneSource {
    fn start(
        &mut self,
        ring: RingProducer<i16>,
        format: AudioStreamBasicDescription,
        control: AudioRecorderControl,
        gate: CaptureGate,
    ) -> Result<(), CaptureError> {
        self.stop();
        if format.channels_per_frame == 0 || format.sample_rate == 0 {
            return Err(CaptureError::FormatUnsupported(
                "invalid negotiated format".into(),
            ));
        }
        let negotiated = PcmFormat {
            sample_rate: format.sample_rate,
            channels: format.channels_per_frame.try_into().map_err(|_| CaptureError::FormatUnsupported("channel count exceeds CPAL range".into()))?,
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
        eprintln!("MIC_DEVICE_CONFIG requested={}Hz/{}ch selected={}Hz/{}ch converter={}",
            negotiated.sample_rate, negotiated.channels, actual_source.sample_rate, actual_source.channels, converter.is_some());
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

        let err_gate = gate.clone();
        let err_cb = move |_err: cpal::StreamError| err_gate.fail_from_callback();
        let in_channels = actual_source.channels as usize;
        let out_channels = negotiated.channels as usize;
        let stream = match supported.sample_format() {
            cpal::SampleFormat::I16 => build_stream(
                &device, &stream_config, ring, control, gate.clone(), in_channels,
                out_channels, converter, err_cb, |s: i16| s,
            )?,
            cpal::SampleFormat::F32 => build_stream(
                &device, &stream_config, ring, control, gate.clone(), in_channels,
                out_channels, converter, err_cb,
                |s: f32| (s * 32768.0).clamp(-32768.0, 32767.0) as i16,
            )?,
            cpal::SampleFormat::U16 => build_stream(
                &device, &stream_config, ring, control, gate.clone(), in_channels,
                out_channels, converter, err_cb, |s: u16| (i32::from(s) - 32768) as i16,
            )?,
            _ => return Err(CaptureError::FormatUnsupported("sample format".into())),
        };
        if gate.is_closed() || gate.failed() {
            return Err(CaptureError::Disconnected);
        }
        stream
            .play()
            .map_err(|e| CaptureError::Backend(e.to_string()))?;
        if gate.is_closed() || gate.failed() {
            drop(stream);
            return Err(CaptureError::Disconnected);
        }
        self.gate = Some(gate);
        self.stream = Some(stream);
        Ok(())
    }

    fn pause(&mut self) {
        if let Some(stream) = self.stream.as_ref() {
            if stream.pause().is_err() {
                if let Some(gate) = &self.gate { gate.fail(); }
            }
        }
    }

    fn resume(&mut self) {
        if self.gate.as_ref().is_some_and(|gate| gate.is_closed() || gate.failed()) {
            return;
        }
        if let Some(stream) = self.stream.as_ref() {
            if stream.play().is_err() {
                if let Some(gate) = &self.gate { gate.fail(); }
            } else if self.gate.as_ref().is_some_and(|gate| gate.is_closed() || gate.failed()) {
                let _ = stream.pause();
            }
        }
    }

    fn stop(&mut self) {
        self.stream = None;
        self.gate = None;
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
    let matching = configs.filter(|c| {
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

/// Process one callback under the per-stream gate. No allocation or blocking
/// converter lock in the audio callback. A converter failure/stall is terminal:
/// silently guessing missing output duration would corrupt phase and timestamps.
#[allow(clippy::too_many_arguments)]
fn build_stream<T: cpal::SizedSample>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut ring: RingProducer<i16>,
    control: AudioRecorderControl,
    gate: CaptureGate,
    in_channels: usize,
    out_channels: usize,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
    convert_sample: impl Fn(T) -> i16 + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let mut input = vec![0i16; (4096 / in_channels * in_channels).max(in_channels)];
    let mut scratch = vec![0i16; (8192 / out_channels * out_channels).max(out_channels)];
    let boundary_handle = gate.committed_boundary_handle();
    let mut handoff = CaptureHandoff::default();
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            let Some(guard) = gate.try_running() else { return; };
            let result = (|| -> Result<(), ()> {
                for chunk in data.chunks(input.len()) {
                    let chunk = &chunk[..chunk.len() / in_channels * in_channels];
                    if chunk.is_empty() { continue; }
                    for (dst, &sample) in input.iter_mut().zip(chunk) {
                        *dst = convert_sample(sample);
                    }
                    let mut remaining = &input[..chunk.len()];
                    while !remaining.is_empty() {
                        let (consumed, produced) = if let Some(converter) = &converter {
                            let mut converter = converter.try_lock().map_err(|_| ())?;
                            converter.convert(remaining, &mut scratch)
                        } else {
                            let n = remaining.len().min(scratch.len()) / in_channels * in_channels;
                            scratch[..n].copy_from_slice(&remaining[..n]);
                            (n, n)
                        };
                        if consumed > remaining.len() || produced > scratch.len()
                            || consumed % in_channels != 0 || produced % out_channels != 0
                            || consumed == 0
                        {
                            return Err(());
                        }
                        remaining = &remaining[consumed..];
                        let before = ring.stat().written;
                        handoff.push(&mut ring, &scratch[..produced], out_channels);
                        if ring.stat().written != before {
                            control.added_data_to_ring();
                        }
                    }
                }
                Ok(())
            })();
            let stat = ring.stat();
            boundary_handle.store(
                stat.written,
                Ordering::Release,
            );
            if result.is_err() { gate.fail_from_callback(); }
            drop(guard);
        },
        err_cb,
        None,
    ).map_err(|e| CaptureError::Backend(e.to_string()))
}
