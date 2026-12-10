//! Offline evaluation of CarPlay audio backends (Orch #720).
//!
//! This module is pure computation: no device, radio, firmware, live audio, or
//! network I/O. It quantifies the bandwidth and codec-frame cost of the audio
//! formats that CatPlay can describe, and records which (format, stream type)
//! pairs are evidenced by CatPlay's implemented setup/advertisement path.
//!
//! The evidence table here is not the runtime SETUP acceptance gate
//! (`RtpReceiver::init_codec` accepts formats the compiled decoder supports)
//! and not the compressed passthrough gate (`evaluate_passthrough` owns that
//! decision). Decode-to-PCM remains the explicit runtime/default path.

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
    /// Offline setup/advertisement evidence only; not runtime SETUP acceptance
    /// and not the passthrough gate.
    pub evidenced_setup_path_permitted: bool,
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

    let permitted = evidenced_setup_path_permitted(format, stream_type);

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
        evidenced_setup_path_permitted: permitted,
        default_selection,
        fallback: AudioFormat::PCM_44100_STEREO,
        hardware_decode_available: false,
        notes,
    })
}

/// Offline evidence table for formats CatPlay's implemented setup/advertisement
/// path has evidence to permit.
///
/// This is NOT the runtime SETUP acceptance gate (`RtpReceiver::init_codec`
/// accepts formats supported by the compiled decoder) and NOT the compressed
/// passthrough gate (`evaluate_passthrough` decides that separately). It records
/// which (format, stream_type) pairs are evidenced for advertisement/protocol
/// evaluation so unlisted formats stay out of masks and passthrough candidates.
pub fn evidenced_setup_path_permitted(format: AudioFormat, stream_type: StreamType) -> bool {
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

/// Offline feasibility gate for issue #781 (compressed audio passthrough).
///
/// This is a pure decision model only: it is NOT wired into the runtime audio
/// path and does not enable passthrough. PCM decode/bridge remains the default.
/// A future opt-in fast path may only be considered when every precondition is
/// proven by source evidence, synthetic equivalence tests, benchmarks, and
/// separately authorized hardware validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughDecision {
    /// Use the existing PCM decode -> PCM bridge -> encode/transmit path.
    PcmFallback(PcmFallbackReason),
    /// All modeled preconditions pass for a narrow candidate. This is NOT
    /// runtime authorization; it only means the offline gate model found no
    /// known blocker. Actual enablement remains blocked on review/bench/hardware
    /// evidence and explicit opt-in wiring.
    CandidateOnly(PassthroughCandidate),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmFallbackReason {
    /// Global opt-in is off (default).
    OptInDisabled,
    /// Not the narrow output-only MainHighAudio/Media -> MainAudio/Media route.
    UnsupportedRoute,
    /// Codec/rate/channels/format do not exactly match.
    FormatMismatch,
    /// Packet framing/priming/packetization is unknown or not validated.
    UnknownPacketization,
    /// RTP timestamp/sequence mapping is unknown or not validated.
    UnknownTimingMapping,
    /// RX decrypt / TX re-encrypt rewrite semantics not proven safe.
    UnknownCryptoRewrap,
    /// Duplex/mic/Siri/telephony/duck/mix/DSP/conversion required.
    DuplexOrProcessingRequired,
    /// Ownership/backpressure/lifecycle not proven safe.
    UnsafeOwnershipOrLifecycle,
    /// Car acceptance of the compressed TX format was not observed for this route.
    UnknownCarAcceptance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassthroughCandidate {
    pub format: AudioFormat,
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub samples_per_frame: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassthroughObservation {
    pub opt_in: bool,
    pub rx_stream_type: StreamType,
    pub tx_stream_type: StreamType,
    pub rx_format: AudioFormat,
    pub tx_format: AudioFormat,
    pub duplex: bool,
    pub needs_conversion: bool,
    /// True only when the car explicitly accepted this compressed TX format for
    /// the exact route, observed from the car's SETUP response (not inferred from
    /// PCM sample-rate consumability). Required before any `CandidateOnly` result.
    pub car_accepts_compressed_tx: bool,
    /// True only when packet boundaries/duration/config were validated for this
    /// exact negotiated route (not assumed from ASBD metadata alone).
    pub packetization_validated: bool,
    /// True only when RTP seq/timestamp/gap/wrap mapping was validated.
    pub timing_mapping_validated: bool,
    /// True only when RX decrypt -> header rewrite -> TX re-encrypt was validated
    /// for the target session/nonce/AAD semantics.
    pub crypto_rewrap_validated: bool,
    /// True only when single-owner bounded queue + pause/flush/teardown/revocation
    /// semantics were validated.
    pub lifecycle_validated: bool,
}

impl PassthroughObservation {
    pub const fn pcm_default(rx_stream_type: StreamType, tx_stream_type: StreamType, rx_format: AudioFormat, tx_format: AudioFormat) -> Self {
        Self {
            opt_in: false,
            rx_stream_type,
            tx_stream_type,
            rx_format,
            tx_format,
            duplex: false,
            needs_conversion: false,
            car_accepts_compressed_tx: false,
            packetization_validated: false,
            timing_mapping_validated: false,
            crypto_rewrap_validated: false,
            lifecycle_validated: false,
        }
    }
}

pub fn evaluate_passthrough(obs: PassthroughObservation) -> PassthroughDecision {
    if !obs.opt_in {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::OptInDisabled);
    }
    if obs.duplex || obs.needs_conversion {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::DuplexOrProcessingRequired);
    }
    if obs.rx_stream_type != StreamType::MainHighAudio || obs.tx_stream_type != StreamType::MainAudio {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::UnsupportedRoute);
    }
    let candidate = match (obs.rx_format, obs.tx_format) {
        (AudioFormat::AAC_LC_44100_STEREO, AudioFormat::AAC_LC_44100_STEREO) => PassthroughCandidate {
            format: AudioFormat::AAC_LC_44100_STEREO,
            sample_rate_hz: 44_100,
            channels: 2,
            samples_per_frame: 1024,
        },
        (AudioFormat::AAC_LC_48000_STEREO, AudioFormat::AAC_LC_48000_STEREO) => PassthroughCandidate {
            format: AudioFormat::AAC_LC_48000_STEREO,
            sample_rate_hz: 48_000,
            channels: 2,
            samples_per_frame: 1024,
        },
        _ => return PassthroughDecision::PcmFallback(PcmFallbackReason::FormatMismatch),
    };
    if !obs.packetization_validated {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::UnknownPacketization);
    }
    if !obs.timing_mapping_validated {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::UnknownTimingMapping);
    }
    if !obs.crypto_rewrap_validated {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::UnknownCryptoRewrap);
    }
    if !obs.lifecycle_validated {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::UnsafeOwnershipOrLifecycle);
    }
    if !obs.car_accepts_compressed_tx {
        return PassthroughDecision::PcmFallback(PcmFallbackReason::UnknownCarAcceptance);
    }
    PassthroughDecision::CandidateOnly(candidate)
}

/// Synthetic RTP timestamp step for one AAC-LC frame (1024 PCM samples).
pub const fn aac_lc_rtp_timestamp_step() -> u32 {
    1024
}

/// Model sequence/timestamp advance for one forwarded frame.
pub fn next_rtp(seq: u16, timestamp: u32, samples_per_frame: u32) -> (u16, u32) {
    (seq.wrapping_add(1), timestamp.wrapping_add(samples_per_frame))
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
        assert!(e.evidenced_setup_path_permitted);
    }

    #[test]
    fn aac_lc_48k_frame_duration_is_about_21_33_ms() {
        // 1024 samples / 48000 Hz = 21.333 ms. The 20 ms figure is Opus, not AAC-LC.
        let e = evaluate(AudioFormat::AAC_LC_48000_STEREO).unwrap();
        assert!((e.codec_frame_ms - 21.3333).abs() < 0.001);
        assert_eq!(e.stream_type, StreamType::MainHighAudio);
        assert!(e.evidenced_setup_path_permitted);
    }

    #[test]
    fn aac_lc_reduction_is_about_90_9_percent_at_128_kbps() {
        let e = evaluate(AudioFormat::AAC_LC_44100_STEREO).unwrap();
        let reduction = e.payload_reduction_vs_pcm.unwrap();
        assert!((reduction - 0.9093).abs() < 0.001);
    }

    #[test]
    fn unsupported_formats_are_not_evidenced_for_setup_path() {
        for f in [
            AudioFormat::AAC_ELD_44100_STEREO,
            AudioFormat::ALAC_44100_16_STEREO,
            AudioFormat::OPUS_48000_MONO,
        ] {
            let e = evaluate(f).unwrap();
            assert!(!e.evidenced_setup_path_permitted, "{f:?} must not be advertised");
        }
    }

    #[test]
    fn setup_path_evidence_is_scoped_not_runtime_decode_acceptance() {
        // Evidenced setup/advertisement policy (offline table).
        assert!(evidenced_setup_path_permitted(AudioFormat::PCM_44100_STEREO, StreamType::MainAudio));
        assert!(evidenced_setup_path_permitted(AudioFormat::AAC_LC_44100_STEREO, StreamType::MainHighAudio));
        assert!(!evidenced_setup_path_permitted(AudioFormat::AAC_LC_44100_STEREO, StreamType::MainAudio));
        assert!(!evidenced_setup_path_permitted(AudioFormat::PCM_44100_STEREO, StreamType::MainHighAudio));

        // Unlisted compressed formats are not evidenced for setup/advertisement...
        for f in [
            AudioFormat::AAC_ELD_44100_STEREO,
            AudioFormat::ALAC_44100_16_STEREO,
            AudioFormat::OPUS_48000_MONO,
        ] {
            assert!(
                !evidenced_setup_path_permitted(f, StreamType::MainHighAudio),
                "{f:?} must not be evidenced as setup-path permitted"
            );
        }
        // ...but this table is not the runtime decoder gate. Runtime SETUP accepts
        // formats the compiled decoder supports (RtpReceiver::init_codec /
        // AudioDecoderDispatch::new); that decode-to-PCM path remains explicit and
        // separate from this evidence table.
    }

    #[test]
    fn unlisted_compressed_format_cannot_activate_passthrough_even_when_validated() {
        // This guards the #957 ambiguity: the setup-path evidence table is not a
        // passthrough gate, and passthrough still fails closed for unlisted formats.
        for (fmt, rate) in [
            (AudioFormat::AAC_ELD_44100_STEREO, 44_100u32),
            (AudioFormat::ALAC_44100_16_STEREO, 44_100u32),
            (AudioFormat::OPUS_48000_MONO, 48_000u32),
        ] {
            assert!(
                !evidenced_setup_path_permitted(fmt, StreamType::MainHighAudio),
                "{fmt:?} must not be setup-path evidenced"
            );
            let obs = PassthroughObservation {
                opt_in: true,
                rx_stream_type: StreamType::MainHighAudio,
                tx_stream_type: StreamType::MainAudio,
                rx_format: fmt,
                tx_format: fmt,
                duplex: false,
                needs_conversion: false,
                car_accepts_compressed_tx: true,
                packetization_validated: true,
                timing_mapping_validated: true,
                crypto_rewrap_validated: true,
                lifecycle_validated: true,
            };
            assert_eq!(
                evaluate_passthrough(obs),
                PassthroughDecision::PcmFallback(PcmFallbackReason::FormatMismatch),
                "{fmt:?} must not activate passthrough"
            );
        }

        // PCM remains the explicit default/fallback.
        let advertised = PassthroughObservation::pcm_default(
            StreamType::MainHighAudio,
            StreamType::MainAudio,
            AudioFormat::AAC_ELD_44100_STEREO,
            AudioFormat::PCM_44100_STEREO,
        );
        assert_eq!(
            evaluate_passthrough(advertised),
            PassthroughDecision::PcmFallback(PcmFallbackReason::OptInDisabled)
        );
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

    fn valid_aac_candidate(rate: u32) -> PassthroughObservation {
        let fmt = match rate {
            44_100 => AudioFormat::AAC_LC_44100_STEREO,
            48_000 => AudioFormat::AAC_LC_48000_STEREO,
            _ => panic!("unsupported"),
        };
        PassthroughObservation {
            opt_in: true,
            rx_stream_type: StreamType::MainHighAudio,
            tx_stream_type: StreamType::MainAudio,
            rx_format: fmt,
            tx_format: fmt,
            duplex: false,
            needs_conversion: false,
            car_accepts_compressed_tx: true,
            packetization_validated: true,
            timing_mapping_validated: true,
            crypto_rewrap_validated: true,
            lifecycle_validated: true,
        }
    }

    #[test]
    fn passthrough_default_is_pcm_fallback() {
        let obs = PassthroughObservation::pcm_default(
            StreamType::MainHighAudio,
            StreamType::MainAudio,
            AudioFormat::AAC_LC_44100_STEREO,
            AudioFormat::AAC_LC_44100_STEREO,
        );
        assert_eq!(
            evaluate_passthrough(obs),
            PassthroughDecision::PcmFallback(PcmFallbackReason::OptInDisabled)
        );
    }

    #[test]
    fn passthrough_candidate_only_for_exact_aac_lc_match_when_fully_validated() {
        for (rate, fmt) in [
            (44_100u32, AudioFormat::AAC_LC_44100_STEREO),
            (48_000u32, AudioFormat::AAC_LC_48000_STEREO),
        ] {
            assert_eq!(
                evaluate_passthrough(valid_aac_candidate(rate)),
                PassthroughDecision::CandidateOnly(PassthroughCandidate {
                    format: fmt,
                    sample_rate_hz: rate,
                    channels: 2,
                    samples_per_frame: 1024,
                })
            );
        }
    }

    #[test]
    fn passthrough_rejects_mismatches_and_unknowns() {
        let base = valid_aac_candidate(48_000);
        let cases = [
            (PassthroughObservation { opt_in: false, ..base }, PcmFallbackReason::OptInDisabled),
            (PassthroughObservation { duplex: true, ..base }, PcmFallbackReason::DuplexOrProcessingRequired),
            (PassthroughObservation { needs_conversion: true, ..base }, PcmFallbackReason::DuplexOrProcessingRequired),
            (PassthroughObservation { rx_stream_type: StreamType::MainAudio, ..base }, PcmFallbackReason::UnsupportedRoute),
            (PassthroughObservation { tx_stream_type: StreamType::MainHighAudio, ..base }, PcmFallbackReason::UnsupportedRoute),
            (PassthroughObservation { tx_format: AudioFormat::AAC_LC_44100_STEREO, ..base }, PcmFallbackReason::FormatMismatch),
            (PassthroughObservation { rx_format: AudioFormat::PCM_48000_STEREO, tx_format: AudioFormat::PCM_48000_STEREO, ..base }, PcmFallbackReason::FormatMismatch),
            (PassthroughObservation { rx_format: AudioFormat::OPUS_48000_MONO, tx_format: AudioFormat::OPUS_48000_MONO, ..base }, PcmFallbackReason::FormatMismatch),
            (PassthroughObservation { packetization_validated: false, ..base }, PcmFallbackReason::UnknownPacketization),
            (PassthroughObservation { timing_mapping_validated: false, ..base }, PcmFallbackReason::UnknownTimingMapping),
            (PassthroughObservation { crypto_rewrap_validated: false, ..base }, PcmFallbackReason::UnknownCryptoRewrap),
            (PassthroughObservation { lifecycle_validated: false, ..base }, PcmFallbackReason::UnsafeOwnershipOrLifecycle),
            (PassthroughObservation { car_accepts_compressed_tx: false, ..base }, PcmFallbackReason::UnknownCarAcceptance),
        ];
        for (obs, reason) in cases {
            assert_eq!(evaluate_passthrough(obs), PassthroughDecision::PcmFallback(reason));
        }
    }

    #[test]
    fn advertised_aac_lc_does_not_enable_passthrough_without_opt_in_and_validation() {
        // Mirrors RX /info advertising AAC-LC while runtime bridge remains PCM.
        let advertised = PassthroughObservation::pcm_default(
            StreamType::MainHighAudio,
            StreamType::MainAudio,
            AudioFormat::AAC_LC_48000_STEREO,
            AudioFormat::PCM_48000_STEREO,
        );
        assert_eq!(
            evaluate_passthrough(advertised),
            PassthroughDecision::PcmFallback(PcmFallbackReason::OptInDisabled)
        );
        assert_eq!(
            evaluate_passthrough(PassthroughObservation { opt_in: true, ..advertised }),
            PassthroughDecision::PcmFallback(PcmFallbackReason::FormatMismatch)
        );
    }

    #[test]
    fn aac_lc_rtp_timestamp_steps_match_1024_sample_frames() {
        assert_eq!(aac_lc_rtp_timestamp_step(), 1024);
        let (seq1, ts1) = next_rtp(100, 44_100, aac_lc_rtp_timestamp_step());
        let (seq2, ts2) = next_rtp(seq1, ts1, aac_lc_rtp_timestamp_step());
        assert_eq!((seq1, ts1), (101, 45_124));
        assert_eq!((seq2, ts2), (102, 46_148));
        // Timestamp arithmetic for one missing frame: the timestamp advances by 2*1024.
        // This checks arithmetic only; gap/loss/reorder handling is not modeled here.
        let (seq3, ts3) = next_rtp(seq2, ts2, aac_lc_rtp_timestamp_step());
        let gap_ts = ts2.wrapping_add(2048);
        assert_eq!(seq3, 103);
        assert_eq!(ts3, 47_172);
        assert_ne!(ts3, gap_ts);
        assert_eq!(gap_ts - ts2, 2 * 1024);
    }

    #[test]
    fn rtp_sequence_and_timestamp_wrap_are_defined() {
        let (seq, ts) = next_rtp(u16::MAX, u32::MAX - 10, 1024);
        assert_eq!(seq, 0);
        assert_eq!(ts, 1013);
    }
}
