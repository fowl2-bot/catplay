//! Offline evaluation of CarPlay audio backends (Orch #720).
//!
//! This module is pure computation: no device, radio, firmware, live audio, or
//! network I/O. It quantifies the bandwidth and codec-frame cost of the audio
//! formats that CatPlay can describe, and records which of them are actually
//! permitted by the CarPlay setup path CatPlay implements.

use crate::audio::AudioStreamBasicDescription;
use crate::msg::{AudioFormat, StreamType};
use catplay_audio::AudioCodec;

pub fn pcm_payload_bitrate_bps(sample_rate_hz: u32, channels: u32) -> u64 {
    u64::from(sample_rate_hz) * u64::from(channels) * 16
}

pub fn codec_frame_ms(format: AudioFormat, sample_rate_hz: u32) -> f64 {
    let samples_per_frame: u32 = match format {
        AudioFormat::AAC_LC_44100_STEREO | AudioFormat::AAC_LC_48000_STEREO => 1024,
        AudioFormat::AAC_ELD_44100_STEREO
        | AudioFormat::AAC_ELD_48000_STEREO
        | AudioFormat::AAC_ELD_44100_MONO
        | AudioFormat::AAC_ELD_48000_MONO
        | AudioFormat::AAC_ELD_16000_MONO
        | AudioFormat::AAC_ELD_24000_MONO => 480,
        AudioFormat::ALAC_44100_16_STEREO
        | AudioFormat::ALAC_44100_24_STEREO
        | AudioFormat::ALAC_48000_16_STEREO
        | AudioFormat::ALAC_48000_24_STEREO => 352,
        AudioFormat::OPUS_16000_MONO
        | AudioFormat::OPUS_24000_MONO
        | AudioFormat::OPUS_48000_MONO => {
            return 20.0;
        }
        _ => 1,
    };
    if sample_rate_hz == 0 {
        return 0.0;
    }
    (f64::from(samples_per_frame) * 1000.0) / f64::from(sample_rate_hz)
}

pub fn illustrative_compressed_bitrate_bps(format: AudioFormat) -> Option<u64> {
    match format {
        AudioFormat::AAC_LC_44100_STEREO | AudioFormat::AAC_LC_48000_STEREO => Some(128_000),
        AudioFormat::AAC_ELD_44100_STEREO
        | AudioFormat::AAC_ELD_48000_STEREO
        | AudioFormat::AAC_ELD_44100_MONO
        | AudioFormat::AAC_ELD_48000_MONO
        | AudioFormat::AAC_ELD_16000_MONO
        | AudioFormat::AAC_ELD_24000_MONO => Some(96_000),
        AudioFormat::ALAC_44100_16_STEREO
        | AudioFormat::ALAC_44100_24_STEREO
        | AudioFormat::ALAC_48000_16_STEREO
        | AudioFormat::ALAC_48000_24_STEREO => None,
        AudioFormat::OPUS_16000_MONO
        | AudioFormat::OPUS_24000_MONO
        | AudioFormat::OPUS_48000_MONO => Some(64_000),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackendEvaluation {
    pub format: AudioFormat,
    pub stream_type: StreamType,
    pub codec: AudioCodec,
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub bits_per_channel: u32,
    pub pcm_payload_bitrate_bps: u64,
    pub illustrative_compressed_bitrate_bps: Option<u64>,
    pub payload_reduction_vs_pcm: Option<f64>,
    pub codec_frame_ms: f64,
    pub protocol_permitted: bool,
    pub default_selection: bool,
    pub fallback: AudioFormat,
    pub hardware_decode_available: bool,
    pub notes: &'static str,
}

impl BackendEvaluation {
    pub fn reduction_percent(&self) -> Option<f64> {
        self.payload_reduction_vs_pcm.map(|r| r * 100.0)
    }
}

pub fn evaluate(format: AudioFormat) -> Option<BackendEvaluation> {
    let asbd = format.as_asbd()?;
    let sample_rate = asbd.sample_rate;
    let channels = asbd.channels_per_frame;
    let bits = if asbd.bits_per_channel == 0 {
        16
    } else {
        asbd.bits_per_channel
    };
    let pcm_bitrate = pcm_payload_bitrate_bps(sample_rate, channels);

    let stream_type = match format {
        AudioFormat::AAC_LC_44100_STEREO | AudioFormat::AAC_LC_48000_STEREO => {
            StreamType::MainHighAudio
        }
        _ => StreamType::MainAudio,
    };

    let permitted = protocol_permitted(format, stream_type);

    let compressed = illustrative_compressed_bitrate_bps(format);
    let reduction = compressed.map(|c| 1.0 - (c as f64 / pcm_bitrate as f64));

    let default_selection = format == AudioFormat::PCM_44100_STEREO;

    let notes = match format {
        AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO => {
            "Baseline PCM route; remains the default. No negotiation required."
        }
        AudioFormat::AAC_LC_44100_STEREO | AudioFormat::AAC_LC_48000_STEREO => {
            "Protocol-supported compressed route via MainHighAudio (AAC-LC). Opt-in only; bitrate and frame delay are illustrative, not measured."
        }
        AudioFormat::AAC_ELD_44100_STEREO
        | AudioFormat::AAC_ELD_48000_STEREO
        | AudioFormat::AAC_ELD_44100_MONO
        | AudioFormat::AAC_ELD_48000_MONO
        | AudioFormat::AAC_ELD_16000_MONO
        | AudioFormat::AAC_ELD_24000_MONO => {
            "AAC-ELD is not evidenced as permitted by CatPlay's implemented setup; included for delay comparison only. No mask may be advertised."
        }
        AudioFormat::ALAC_44100_16_STEREO
        | AudioFormat::ALAC_44100_24_STEREO
        | AudioFormat::ALAC_48000_16_STEREO
        | AudioFormat::ALAC_48000_24_STEREO => {
            "ALAC is not evidenced as permitted by CatPlay's implemented setup; included for size comparison only. No mask may be advertised."
        }
        AudioFormat::OPUS_16000_MONO
        | AudioFormat::OPUS_24000_MONO
        | AudioFormat::OPUS_48000_MONO => {
            "Opus is mono-only in the AudioFormat masks and is not evidenced as permitted; included for delay comparison only. No mask may be advertised."
        }
        _ => "No protocol evidence; not permitted.",
    };

    Some(BackendEvaluation {
        format,
        stream_type,
        codec: asbd.format,
        sample_rate_hz: sample_rate,
        channels,
        bits_per_channel: bits,
        pcm_payload_bitrate_bps: pcm_bitrate,
        illustrative_compressed_bitrate_bps: compressed,
        payload_reduction_vs_pcm: reduction,
        codec_frame_ms: codec_frame_ms(format, sample_rate),
        protocol_permitted: permitted,
        default_selection,
        fallback: AudioFormat::PCM_44100_STEREO,
        hardware_decode_available: false,
        notes,
    })
}

pub fn protocol_permitted(format: AudioFormat, stream_type: StreamType) -> bool {
    match stream_type {
        StreamType::MainAudio => matches!(
            format,
            AudioFormat::PCM_8000_MONO
                | AudioFormat::PCM_8000_STEREO
                | AudioFormat::PCM_16000_MONO
                | AudioFormat::PCM_16000_STEREO
                | AudioFormat::PCM_24000_MONO
                | AudioFormat::PCM_24000_STEREO
                | AudioFormat::PCM_32000_MONO
                | AudioFormat::PCM_32000_STEREO
                | AudioFormat::PCM_44100_MONO
                | AudioFormat::PCM_44100_STEREO
                | AudioFormat::PCM_44100_24_MONO
                | AudioFormat::PCM_44100_24_STEREO
                | AudioFormat::PCM_48000_MONO
                | AudioFormat::PCM_48000_STEREO
                | AudioFormat::PCM_48000_24_MONO
                | AudioFormat::PCM_48000_24_STEREO
        ),
        StreamType::MainHighAudio => {
            matches!(format, AudioFormat::AAC_LC_44100_STEREO | AudioFormat::AAC_LC_48000_STEREO)
        }
        _ => false,
    }
}

pub fn default_backend() -> AudioFormat {
    AudioFormat::PCM_44100_STEREO
}

pub fn opt_in_candidates() -> Vec<AudioFormat> {
    vec![AudioFormat::AAC_LC_44100_STEREO, AudioFormat::AAC_LC_48000_STEREO]
}

pub fn evaluate_all() -> Vec<BackendEvaluation> {
    let formats = [
        AudioFormat::PCM_44100_STEREO,
        AudioFormat::PCM_48000_STEREO,
        AudioFormat::AAC_LC_44100_STEREO,
        AudioFormat::AAC_LC_48000_STEREO,
        AudioFormat::AAC_ELD_44100_STEREO,
        AudioFormat::AAC_ELD_48000_STEREO,
        AudioFormat::ALAC_44100_16_STEREO,
        AudioFormat::ALAC_48000_16_STEREO,
        AudioFormat::OPUS_48000_MONO,
    ];
    formats.iter().filter_map(|f| evaluate(*f)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_baseline_bitrate_is_1_411_200_bps() {
        let e = evaluate(AudioFormat::PCM_44100_STEREO).unwrap();
        assert_eq!(e.pcm_payload_bitrate_bps, 1_411_200);
        assert!(e.default_selection);
        assert_eq!(e.fallback, AudioFormat::PCM_44100_STEREO);
        assert!(!e.hardware_decode_available);
    }

    #[test]
    fn aac_lc_frame_duration_is_about_23_22_ms() {
        let e = evaluate(AudioFormat::AAC_LC_44100_STEREO).unwrap();
        assert!((e.codec_frame_ms - 23.21995).abs() < 0.001);
        assert_eq!(e.stream_type, StreamType::MainHighAudio);
        assert!(e.protocol_permitted);
    }

    #[test]
    fn aac_lc_reduction_is_about_90_9_percent_at_128_kbps() {
        let e = evaluate(AudioFormat::AAC_LC_44100_STEREO).unwrap();
        let reduction = e.payload_reduction_vs_pcm.unwrap();
        assert!((reduction - 0.9093).abs() < 0.001);
    }

    #[test]
    fn unsupported_formats_are_not_protocol_permitted() {
        for f in [
            AudioFormat::AAC_ELD_44100_STEREO,
            AudioFormat::ALAC_44100_16_STEREO,
            AudioFormat::OPUS_48000_MONO,
        ] {
            let e = evaluate(f).unwrap();
            assert!(!e.protocol_permitted, "{f:?} must not be advertised");
        }
    }

    #[test]
    fn pcm_is_permitted_for_main_audio_and_aac_lc_for_main_high_audio() {
        assert!(protocol_permitted(AudioFormat::PCM_44100_STEREO, StreamType::MainAudio));
        assert!(protocol_permitted(AudioFormat::AAC_LC_44100_STEREO, StreamType::MainHighAudio));
        assert!(!protocol_permitted(AudioFormat::AAC_LC_44100_STEREO, StreamType::MainAudio));
        assert!(!protocol_permitted(AudioFormat::PCM_44100_STEREO, StreamType::MainHighAudio));
    }

    #[test]
    fn default_backend_does_not_regress() {
        assert_eq!(default_backend(), AudioFormat::PCM_44100_STEREO);
        assert_eq!(opt_in_candidates(), vec![AudioFormat::AAC_LC_44100_STEREO, AudioFormat::AAC_LC_48000_STEREO]);
    }

    #[test]
    fn evaluation_is_total_for_described_formats() {
        assert_eq!(evaluate_all().len(), 9);
    }
}