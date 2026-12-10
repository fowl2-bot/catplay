#![cfg(feature = "cpal-capture")]

use crate::microphone::{
    CaptureError, CaptureGate, CaptureHandoff, MicrophoneConfig, MicrophoneDevice, MicrophoneSource, PcmFormat,
    PcmSampleConverter,
};
use catplay_desktop::audio::{AudioConverter, AudioSpec};
use catplay_carplay::audio::{AudioRecorderControl, AudioStreamBasicDescription, RingProducer};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}};

pub struct CpalMicrophoneSource {
    config: MicrophoneConfig,
    stream: Option<cpal::Stream>,
    gate: Option<CaptureGate>,
    active_converter: Converter,
    stall_epoch: Arc<AtomicU64>,
}

impl CpalMicrophoneSource {
    pub fn new(config: MicrophoneConfig) -> Self {
        Self {
            config,
            stream: None,
            gate: None,
            active_converter: None,
            stall_epoch: Arc::new(AtomicU64::new(0)),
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

        let mut converter = self.config.converter.clone();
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
                let devices = host.input_devices().map_err(|_| {
                    CaptureError::DeviceUnavailable("input device enumeration failed".into())
                })?;
                let mut matching = devices.filter(|device| device.name().is_ok_and(|n| n == *name));
                let device = matching.next().ok_or_else(|| {
                    CaptureError::DeviceUnavailable("selected input device is disconnected".into())
                })?;
                if matching.next().is_some() {
                    return Err(CaptureError::DeviceUnavailable("selected input device name is ambiguous".into()));
                }
                device
            }
        };

        let supported = select_input_config(&device, source_format, converter.is_none())?;
        let stream_config = supported.config();
        let actual_source = PcmFormat {
            sample_rate: stream_config.sample_rate.0,
            channels: stream_config.channels,
        };
        if converter.is_none() && actual_source != negotiated {
            converter = Some(Arc::new(Mutex::new(NativeConverter::new(actual_source, negotiated)?)));
        }
        eprintln!("MIC_DEVICE_CONFIG requested={}Hz/{}ch selected={}Hz/{}ch converter={} sample_format={:?}",
            negotiated.sample_rate, negotiated.channels, actual_source.sample_rate, actual_source.channels,
            converter.is_some(), supported.sample_format());
        // An explicitly provided converter must match the selected source.
        if let Some(conv) = converter.as_ref() {
            let src = conv.lock().map_err(|_| CaptureError::Backend("converter mutex poisoned".into()))?.source_format();
            if src != actual_source {
                return Err(CaptureError::FormatUnsupported("converter source mismatch".into()));
            }
        }
        self.active_converter = converter.clone();

        let err_gate = gate.clone();
        let err_cb = move |_err: cpal::StreamError| err_gate.fail_from_callback();
        let in_channels = actual_source.channels as usize;
        let out_channels = negotiated.channels as usize;
        let out_sample_rate = negotiated.sample_rate;
        self.stall_epoch.fetch_add(1, Ordering::Relaxed);
        let stall_epoch = self.stall_epoch.clone();
        let stream = match supported.sample_format() {
            cpal::SampleFormat::I16 => build_stream(
                &device, &stream_config, ring, control, gate.clone(), in_channels,
                out_channels, out_sample_rate, stall_epoch, converter, err_cb, |s: i16| s,
            )?,
            cpal::SampleFormat::F32 => build_stream(
                &device, &stream_config, ring, control, gate.clone(), in_channels,
                out_channels, out_sample_rate, stall_epoch, converter, err_cb,
                |s: f32| (s * 32768.0).clamp(-32768.0, 32767.0) as i16,
            )?,
            cpal::SampleFormat::U16 => build_stream(
                &device, &stream_config, ring, control, gate.clone(), in_channels,
                out_channels, out_sample_rate, stall_epoch, converter, err_cb, |s: u16| (i32::from(s) - 32768) as i16,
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
        // Caller closes the capture gate before pause, so reset cannot race
        // a committing callback. No pre-pause FIR history may survive.
        self.stall_epoch.fetch_add(1, Ordering::Relaxed);
        if let Some(converter) = &self.active_converter {
            match converter.lock() {
                Ok(mut converter) => converter.reset(),
                Err(_) => if let Some(gate) = &self.gate { gate.fail(); },
            }
        }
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
        // Discard pre-pause timing so a pause interval is not counted as a device stall.
        self.stall_epoch.fetch_add(1, Ordering::Relaxed);
        if let Some(stream) = self.stream.as_ref() {
            if stream.play().is_err() {
                if let Some(gate) = &self.gate { gate.fail(); }
            } else if self.gate.as_ref().is_some_and(|gate| gate.is_closed() || gate.failed()) {
                let _ = stream.pause();
            }
        }
    }

    fn stop(&mut self) {
        self.stall_epoch.fetch_add(1, Ordering::Relaxed);
        self.stream = None;
        self.gate = None;
        self.active_converter = None;
    }
}

type Converter = Option<Arc<Mutex<dyn PcmSampleConverter>>>;

/// Adapter for the existing preallocated FIR converter. Keep the callback
/// contract in samples while the shared converter operates in frames.
struct NativeConverter(AudioConverter);

impl NativeConverter {
    fn new(src: PcmFormat, dst: PcmFormat) -> Result<Self, CaptureError> {
        AudioConverter::new(AudioSpec::new(src.sample_rate, src.channels), AudioSpec::new(dst.sample_rate, dst.channels))
            .map(Self).map_err(|_| CaptureError::FormatUnsupported("unsupported native conversion".into()))
    }
}

impl PcmSampleConverter for NativeConverter {
    fn source_format(&self) -> PcmFormat {
        let src = self.0.src();
        PcmFormat { sample_rate: src.rate, channels: src.channels }
    }
    fn dest_format(&self) -> PcmFormat {
        let dst = self.0.dst();
        PcmFormat { sample_rate: dst.rate, channels: dst.channels }
    }
    fn convert(&mut self, input: &[i16], output: &mut [i16]) -> (usize, usize) {
        let src_ch = self.0.src().channels as usize;
        let dst_ch = self.0.dst().channels as usize;
        let (consumed, produced) = self.0.convert(input, output);
        (consumed * src_ch, produced * dst_ch)
    }
    fn max_output_samples(&self, input_samples: usize) -> usize {
        // Account for bounded FIR history and retained input at chunk boundaries.
        let frames = input_samples / self.0.src().channels as usize + self.0.carry_frames() + 64;
        (frames as u64 * self.0.dst().rate as u64).div_ceil(self.0.src().rate as u64)
            .saturating_mul(self.0.dst().channels as u64).min(usize::MAX as u64) as usize
    }
    fn reset(&mut self) { self.0.reset(); }
}

fn sample_supported(f: cpal::SampleFormat) -> bool {
    matches!(f, cpal::SampleFormat::I16 | cpal::SampleFormat::F32 | cpal::SampleFormat::U16)
}

fn convertible(config: &cpal::SupportedStreamConfig, target: PcmFormat) -> bool {
    sample_supported(config.sample_format()) &&
        AudioConverter::conversion_supported(AudioSpec::new(config.sample_rate().0, config.channels()),
            AudioSpec::new(target.sample_rate, target.channels))
}

fn choose_input_config(
    configs: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
    default: Option<cpal::SupportedStreamConfig>,
    target: PcmFormat,
    auto_convert: bool,
) -> Option<cpal::SupportedStreamConfig> {
    let rate = cpal::SampleRate(target.sample_rate);
    let mut exact = None;
    let mut fallback = None;
    let mut fallback_rank = None;
    for range in configs {
        if !sample_supported(range.sample_format()) { continue; }
        if range.channels() == target.channels && range.min_sample_rate() <= rate && rate <= range.max_sample_rate() {
            let candidate = range.clone().with_sample_rate(rate);
            if exact.as_ref().is_none_or(|old: &cpal::SupportedStreamConfig| sample_format_rank(candidate.sample_format()) < sample_format_rank(old.sample_format())) {
                exact = Some(candidate);
            }
        }
        if auto_convert {
            let chosen = cpal::SampleRate(target.sample_rate.clamp(range.min_sample_rate().0, range.max_sample_rate().0));
            let candidate = range.with_sample_rate(chosen);
            if convertible(&candidate, target) {
                let rank = (candidate.channels() != target.channels, candidate.sample_rate().0.abs_diff(target.sample_rate), sample_format_rank(candidate.sample_format()));
                if fallback_rank.is_none_or(|old| rank < old) {
                    fallback_rank = Some(rank);
                    fallback = Some(candidate);
                }
            }
        }
    }
    exact.or_else(|| if auto_convert {
        default.filter(|c| convertible(c, target)).or(fallback)
    } else { None })
}

fn select_input_config(
    device: &cpal::Device,
    source: PcmFormat,
    auto_convert: bool,
) -> Result<cpal::SupportedStreamConfig, CaptureError> {
    let default = device.default_input_config().ok();
    if let Some(c) = &default {
        eprintln!("MIC_DEVICE_DEFAULT rate={} channels={} sample_format={:?}", c.sample_rate().0, c.channels(), c.sample_format());
    }
    let configs = device.supported_input_configs().map_err(|e| CaptureError::DeviceUnavailable(e.to_string()))?;
    choose_input_config(configs, default, source, auto_convert)
        .ok_or_else(|| CaptureError::FormatUnsupported("no compatible input configuration".into()))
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
    out_sample_rate: u32,
    stall_epoch: Arc<AtomicU64>,
    converter: Converter,
    err_cb: impl FnMut(cpal::StreamError) + Send + 'static,
    convert_sample: impl Fn(T) -> i16 + Send + 'static,
) -> Result<cpal::Stream, CaptureError> {
    let mut scratch = vec![0i16; (8192 / out_channels * out_channels).max(out_channels)];
    let mut input_samples = (4096 / in_channels * in_channels).max(in_channels);
    if let Some(conv) = &converter {
        let conv = conv.lock().map_err(|_| CaptureError::Backend("converter mutex poisoned".into()))?;
        while input_samples > in_channels && conv.max_output_samples(input_samples) > scratch.len() {
            input_samples = (input_samples / in_channels / 2).max(1) * in_channels;
        }
        if conv.max_output_samples(input_samples) > scratch.len() {
            return Err(CaptureError::FormatUnsupported("converter scratch bound exceeded".into()));
        }
    }
    let mut input = vec![0i16; input_samples];
    let boundary_handle = gate.committed_boundary_handle();
    let mut handoff = CaptureHandoff::default();
    let mut last_end: Option<std::time::Instant> = None;
    let mut last_epoch = stall_epoch.load(Ordering::Relaxed);
    let mut last_output_samples: usize = 0;
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            let Some(guard) = gate.try_running() else { return; };
            let epoch = stall_epoch.load(Ordering::Relaxed);
            if epoch != last_epoch {
                last_epoch = epoch;
                last_end = None;
                last_output_samples = 0;
            }
            let now = std::time::Instant::now();
            if let Some(prev_end) = last_end {
                let elapsed = now.saturating_duration_since(prev_end);
                let prev_ns = (last_output_samples as u64)
                    .saturating_mul(1_000_000_000)
                    / (out_sample_rate.max(1) as u64 * out_channels.max(1) as u64);
                let prev_dur = std::time::Duration::from_nanos(prev_ns);
                let tolerance = std::time::Duration::from_millis(50).max(prev_dur / 2);
                if elapsed > prev_dur + tolerance {
                    let missing = elapsed.saturating_sub(prev_dur);
                    let missing_samples = (missing.as_nanos() as u64)
                        .saturating_mul(out_sample_rate.max(1) as u64)
                        .saturating_mul(out_channels.max(1) as u64)
                        / 1_000_000_000u64;
                    let cap = (out_sample_rate.max(1) as u64)
                        .saturating_mul(out_channels.max(1) as u64)
                        .min(usize::MAX as u64) as usize; // cap at 1s
                    let gap = (missing_samples.min(cap as u64) as usize) / out_channels.max(1) * out_channels.max(1);
                    if gap != 0 {
                        let published = handoff.record_gap(&mut ring, gap, out_channels);
                        if published != 0 {
                            control.added_data_to_ring();
                        }
                    }
                }
            }
            let mut peak = 0;
            let mut produced_samples = 0usize;
            let result = (|| -> Result<(), ()> {
                for chunk in data.chunks(input.len()) {
                    let chunk = &chunk[..chunk.len() / in_channels * in_channels];
                    if chunk.is_empty() { continue; }
                    for (dst, &sample) in input.iter_mut().zip(chunk) {
                        *dst = convert_sample(sample);
                        peak = peak.max(dst.unsigned_abs());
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
                        produced_samples = produced_samples.saturating_add(produced);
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
            if result.is_err() {
                gate.fail_from_callback();
            } else {
                guard.publish_peak(peak);
            }
            last_end = Some(std::time::Instant::now());
            last_output_samples = produced_samples;
            drop(guard);
        },
        err_cb,
        None,
    ).map_err(|e| CaptureError::Backend(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_stereo_48k_to_mono_24k_is_bounded_and_continuous() {
        let src = PcmFormat { sample_rate: 48000, channels: 2 };
        let dst = PcmFormat { sample_rate: 24000, channels: 1 };
        let mut c = NativeConverter::new(src, dst).unwrap();
        let mut output = [0i16; 1024];
        let input: Vec<i16> = (0..480).flat_map(|_| [10000, 6000]).collect();
        let mut total = 0;
        for _ in 0..100 {
            let (consumed, produced) = c.convert(&input, &mut output);
            assert_eq!(consumed, input.len());
            assert!(produced <= c.max_output_samples(input.len()));
            total += produced;
        }
        assert!(total.abs_diff(24000) <= 32, "produced {total}");
        assert!(output[..200].iter().all(|&v| (v as i32 - 8000).abs() < 100));
        c.reset();
        let (consumed, produced) = c.convert(&input, &mut output);
        assert_eq!(consumed, input.len());
        assert!(produced > 0 && output[0].abs() < 100);
    }

    #[test]
    fn exact_preferred_and_native_fallback_only_when_automatic() {
        use cpal::{SampleFormat, SampleRate, SupportedBufferSize, SupportedStreamConfigRange};
        let target = PcmFormat { sample_rate: 24000, channels: 1 };
        let native = SupportedStreamConfigRange::new(2, SampleRate(48000), SampleRate(48000), SupportedBufferSize::Unknown, SampleFormat::F32);
        let exact = SupportedStreamConfigRange::new(1, SampleRate(24000), SampleRate(24000), SupportedBufferSize::Unknown, SampleFormat::I16);
        assert!(choose_input_config([native.clone()], None, target, false).is_none());
        let result = choose_input_config([native.clone()], None, target, true).unwrap();
        assert_eq!((result.channels(), result.sample_rate().0), (2, 48000));
        let result = choose_input_config([native, exact], None, target, true).unwrap();
        assert_eq!((result.channels(), result.sample_rate().0), (1, 24000));
    }
}
