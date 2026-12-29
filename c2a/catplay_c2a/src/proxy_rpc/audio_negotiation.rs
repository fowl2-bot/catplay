//! Bounded, redacted audio negotiation evidence for live call diagnosis.
//!
//! The `audio-v1` file is parsed by firmware with `deny_unknown_fields`, so
//! this module deliberately emits evidence only as log lines. It records the
//! requested and filtered masks per stream/audio type, never media bytes,
//! ports, connection IDs, phone/device identifiers or pairing data.
use catplay_carplay::msg::{AudioFormat, AudioFormatStruct, AudioLatency, AudioType, StreamType};
use log::{info, warn};

use crate::audio_diagnostics::{
    audio_type_option_label, mask_label, stream_type_label, stream_type_option_label,
};

use super::audio_info::filter_audio_sample_rates;

pub(crate) const MAX_NEGOTIATION_ENTRIES: usize = 12;
pub(crate) const MAX_CAR_ENTRIES: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioNegotiationEntry {
    pub stream_type: &'static str,
    pub audio_type: &'static str,
    pub requested_input_mask: Option<String>,
    pub filtered_input_mask: Option<String>,
    pub requested_output_mask: Option<String>,
    pub filtered_output_mask: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioCarFormatEntry {
    pub stream_type: &'static str,
    pub audio_type: &'static str,
    pub input_mask: Option<String>,
    pub output_mask: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioCarLatencyEntry {
    pub stream_type: &'static str,
    pub audio_type: &'static str,
    pub input_present: bool,
    pub output_present: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioNegotiationEvidence {
    pub total_entries: usize,
    pub total_car_format_entries: usize,
    pub truncated: bool,
    pub output_advertised: bool,
    pub input_advertised: bool,
    pub car_output_advertised: bool,
    pub car_input_advertised: bool,
    pub car_latency_entries: usize,
    pub car_latency_output_entries: usize,
    pub car_latency_input_entries: usize,
    pub warnings: Vec<&'static str>,
    pub entries: Vec<AudioNegotiationEntry>,
    pub car_formats: Vec<AudioCarFormatEntry>,
    pub car_latencies: Vec<AudioCarLatencyEntry>,
}

#[derive(Clone, Copy)]
struct RequestedMasks {
    stream_type: StreamType,
    audio_type: Option<AudioType>,
    input: Option<AudioFormat>,
    output: Option<AudioFormat>,
}

fn nonempty(mask: Option<AudioFormat>) -> bool {
    mask.is_some_and(|mask| !mask.is_empty())
}

impl AudioNegotiationEvidence {
    fn lines(&self) -> Vec<String> {
        fn present(mask: &Option<String>) -> &str {
            mask.as_deref().unwrap_or("absent")
        }
        let mut lines = Vec::with_capacity(
            1 + self.entries.len() + self.car_formats.len() + self.car_latencies.len() + self.warnings.len(),
        );
        lines.push(format!(
            "audio negotiation: iphone_entries={} iphone_logged_entries={} car_format_entries={} car_logged_formats={} car_latency_entries={} car_latency_input_entries={} car_latency_output_entries={} iphone_output_advertised={} iphone_input_advertised={} car_output_advertised={} car_input_advertised={} truncated={}",
            self.total_entries,
            self.entries.len(),
            self.total_car_format_entries,
            self.car_formats.len(),
            self.car_latency_entries,
            self.car_latency_input_entries,
            self.car_latency_output_entries,
            self.output_advertised,
            self.input_advertised,
            self.car_output_advertised,
            self.car_input_advertised,
            self.truncated,
        ));
        for warning in &self.warnings {
            lines.push(format!("audio negotiation warning: reason={warning}"));
        }
        for (index, entry) in self.car_formats.iter().enumerate() {
            lines.push(format!(
                "audio negotiation car format: index={index} stream_type={} audio_type={} input={} output={}",
                entry.stream_type,
                entry.audio_type,
                present(&entry.input_mask),
                present(&entry.output_mask),
            ));
        }
        for (index, entry) in self.car_latencies.iter().enumerate() {
            lines.push(format!(
                "audio negotiation car latency: index={index} stream_type={} audio_type={} input_present={} output_present={}",
                entry.stream_type, entry.audio_type, entry.input_present, entry.output_present,
            ));
        }
        for (index, entry) in self.entries.iter().enumerate() {
            lines.push(format!(
                "audio negotiation entry: index={index} stream_type={} audio_type={} requested_input={} filtered_input={} requested_output={} filtered_output={}",
                entry.stream_type,
                entry.audio_type,
                present(&entry.requested_input_mask),
                present(&entry.filtered_input_mask),
                present(&entry.requested_output_mask),
                present(&entry.filtered_output_mask),
            ));
        }
        lines
    }

    pub(crate) fn log(&self) {
        for line in self.lines() {
            info!("{line}");
        }
        if !self.output_advertised {
            warn!(
                "audio negotiation: iphone_output_advertised=false car_output_advertised={} car_format_entries={}",
                self.car_output_advertised,
                self.car_formats.len()
            );
        }
        if !self.input_advertised {
            warn!(
                "audio negotiation: iphone_input_advertised=false car_input_advertised={} car_format_entries={}",
                self.car_input_advertised,
                self.car_formats.len()
            );
        }
    }
}

/// Apply the car's PCM capability filter to the iPhone `/info` audio table and
/// return bounded evidence of what was requested and what survived, including
/// the car's advertised formats/latencies so a missing output destination can
/// be attributed to the car capability table versus the filter.
pub(super) fn filter_audio_sample_rates_observed(
    iphone: &mut [AudioFormatStruct],
    car: &[AudioFormatStruct],
    car_latencies: &[AudioLatency],
) -> AudioNegotiationEvidence {
    let total_entries = iphone.len();
    let requested: Vec<_> = iphone
        .iter()
        .take(MAX_NEGOTIATION_ENTRIES)
        .map(|entry| RequestedMasks {
            stream_type: entry.stream_type,
            audio_type: entry.audio_type,
            input: entry.audio_input_formats,
            output: entry.audio_output_formats,
        })
        .collect();

    filter_audio_sample_rates(iphone, car);

    let entries: Vec<_> = requested
        .into_iter()
        .zip(iphone.iter().take(MAX_NEGOTIATION_ENTRIES))
        .map(|(requested, filtered)| AudioNegotiationEntry {
            stream_type: stream_type_label(requested.stream_type),
            audio_type: audio_type_option_label(requested.audio_type),
            requested_input_mask: mask_label(requested.input),
            filtered_input_mask: mask_label(filtered.audio_input_formats),
            requested_output_mask: mask_label(requested.output),
            filtered_output_mask: mask_label(filtered.audio_output_formats),
        })
        .collect();

    let car_formats: Vec<_> = car
        .iter()
        .take(MAX_CAR_ENTRIES)
        .map(|entry| AudioCarFormatEntry {
            stream_type: stream_type_label(entry.stream_type),
            audio_type: audio_type_option_label(entry.audio_type),
            input_mask: mask_label(entry.audio_input_formats),
            output_mask: mask_label(entry.audio_output_formats),
        })
        .collect();
    let car_latencies: Vec<_> = car_latencies
        .iter()
        .take(MAX_CAR_ENTRIES)
        .map(|entry| AudioCarLatencyEntry {
            stream_type: stream_type_option_label(entry.stream_type),
            audio_type: audio_type_option_label(entry.audio_type),
            input_present: entry.input_latency_micros.is_some(),
            output_present: entry.output_latency_micros.is_some(),
        })
        .collect();

    let output_advertised = iphone
        .iter()
        .any(|entry| nonempty(entry.audio_output_formats));
    let input_advertised = iphone
        .iter()
        .any(|entry| nonempty(entry.audio_input_formats));
    let car_output_advertised = car.iter().any(|entry| nonempty(entry.audio_output_formats));
    let car_input_advertised = car.iter().any(|entry| nonempty(entry.audio_input_formats));
    let mut warnings = Vec::new();
    if !output_advertised {
        warnings.push(if !car_output_advertised {
            "car_advertised_no_output_formats"
        } else {
            "filtered_output_capabilities_empty"
        });
    }
    if !input_advertised {
        warnings.push(if !car_input_advertised {
            "car_advertised_no_input_formats"
        } else {
            "filtered_input_capabilities_empty"
        });
    }

    let evidence = AudioNegotiationEvidence {
        total_entries,
        total_car_format_entries: car.len(),
        truncated: total_entries > MAX_NEGOTIATION_ENTRIES
            || car.len() > MAX_CAR_ENTRIES
            || car_latencies.len() > MAX_CAR_ENTRIES
            || iphone.len() != total_entries,
        output_advertised,
        input_advertised,
        car_output_advertised,
        car_input_advertised,
        car_latency_entries: car_latencies.len(),
        car_latency_output_entries: car_latencies
            .iter()
            .filter(|entry| entry.output_present)
            .count(),
        car_latency_input_entries: car_latencies
            .iter()
            .filter(|entry| entry.input_present)
            .count(),
        warnings,
        entries,
        car_formats,
        car_latencies,
    };
    evidence.log();
    evidence
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_diagnostics::{audio_type_label, format_label};
    use catplay_carplay::{carplay_rx::sink::AirPlayReceiver, msg::InfoMessageResponse};

    fn defaults() -> Vec<AudioFormatStruct> {
        let mut info = InfoMessageResponse::default();
        AirPlayReceiver::setup_audio_defaults(&mut info);
        info.audio_formats
    }

    fn car_format(
        stream_type: StreamType,
        audio_type: Option<AudioType>,
        input: Option<AudioFormat>,
        output: Option<AudioFormat>,
    ) -> AudioFormatStruct {
        AudioFormatStruct {
            stream_type,
            audio_type,
            audio_input_formats: input,
            audio_output_formats: output,
        }
    }

    fn entry(
        info: &[AudioFormatStruct],
        stream_type: StreamType,
        audio_type: AudioType,
    ) -> &AudioFormatStruct {
        info.iter()
            .find(|entry| entry.stream_type == stream_type && entry.audio_type == Some(audio_type))
            .expect("audio format entry")
    }

    fn output(info: &[AudioFormatStruct], stream_type: StreamType, audio_type: AudioType) -> AudioFormat {
        entry(info, stream_type, audio_type)
            .audio_output_formats
            .unwrap_or(AudioFormat::empty())
    }

    fn input(info: &[AudioFormatStruct], stream_type: StreamType, audio_type: AudioType) -> Option<AudioFormat> {
        entry(info, stream_type, audio_type).audio_input_formats
    }

    fn evidence_entry<'a>(
        evidence: &'a AudioNegotiationEvidence,
        stream_type: &str,
        audio_type: &str,
    ) -> &'a AudioNegotiationEntry {
        evidence
            .entries
            .iter()
            .find(|entry| entry.stream_type == stream_type && entry.audio_type == audio_type)
            .expect("evidence entry")
    }

    #[test]
    fn profile_48k_only_stereo_falls_back_to_playable_telephony_and_speech() {
        let car = [
            car_format(
                StreamType::MainAudio,
                None,
                None,
                Some(AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO),
            ),
            car_format(
                StreamType::AltAudio,
                None,
                None,
                Some(AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO),
            ),
        ];
        let mut iphone = defaults();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &car, &[]);

        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Media),
            AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO
        );
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Telephony),
            AudioFormat::PCM_48000_STEREO,
            "telephony must fall back to a car-supported playable layout"
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Telephony),
            Some(AudioFormat::PCM_48000_STEREO)
        );
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            AudioFormat::PCM_48000_STEREO
        );
        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Default),
            AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO
        );
        let telephony = evidence_entry(&evidence, "main_audio", "telephony");
        assert_eq!(
            telephony.requested_output_mask,
            mask_label(Some(AudioFormat::PCM_16000_MONO | AudioFormat::PCM_24000_MONO | AudioFormat::PCM_32000_MONO))
        );
        assert_eq!(
            telephony.filtered_output_mask,
            mask_label(Some(AudioFormat::PCM_48000_STEREO))
        );
        assert_eq!(
            telephony.filtered_input_mask,
            mask_label(Some(AudioFormat::PCM_48000_STEREO)),
            "duplex input mirrors the fallback layout when the car omitted input masks"
        );
        assert_eq!(
            evidence_entry(&evidence, "main_audio", "speech_recognition")
                .filtered_output_mask,
            mask_label(Some(AudioFormat::PCM_48000_STEREO))
        );
        assert!(evidence.output_advertised);
    }

    #[test]
    fn profile_16k_only_mono_keeps_telephony_speech_and_alt_audio() {
        let car = [
            car_format(
                StreamType::MainAudio,
                None,
                Some(AudioFormat::PCM_16000_MONO),
                Some(AudioFormat::PCM_16000_MONO),
            ),
            car_format(
                StreamType::AltAudio,
                None,
                Some(AudioFormat::PCM_16000_MONO),
                Some(AudioFormat::PCM_16000_MONO),
            ),
        ];
        let mut iphone = defaults();
        filter_audio_sample_rates_observed(&mut iphone, &car, &[]);

        for audio_type in [AudioType::Compatibility, AudioType::Telephony, AudioType::SpeechRecognition] {
            assert_eq!(
                output(&iphone, StreamType::MainAudio, audio_type),
                AudioFormat::PCM_16000_MONO,
                "16k-only car should keep 16k {audio_type:?}"
            );
        }
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Telephony),
            Some(AudioFormat::PCM_16000_MONO)
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            Some(AudioFormat::PCM_16000_MONO)
        );
        for audio_type in [AudioType::Compatibility, AudioType::Default] {
            assert_eq!(
                output(&iphone, StreamType::AltAudio, audio_type),
                AudioFormat::PCM_16000_MONO
            );
        }
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Media),
            AudioFormat::PCM_16000_MONO
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Media),
            None
        );
        assert_eq!(
            output(&iphone, StreamType::MainHighAudio, AudioType::Media),
            AudioFormat::empty(),
            "MainHighAudio keeps its compressed-only advertisement policy"
        );
    }

    #[test]
    fn telephony_present_uses_exact_entry_and_absent_falls_back_to_legacy_car_entry() {
        let present_car = [
            car_format(
                StreamType::MainAudio,
                Some(AudioType::Telephony),
                Some(AudioFormat::PCM_16000_MONO),
                Some(AudioFormat::PCM_16000_MONO),
            ),
            car_format(
                StreamType::MainAudio,
                None,
                Some(AudioFormat::PCM_48000_STEREO),
                Some(AudioFormat::PCM_48000_STEREO),
            ),
        ];
        let mut iphone = defaults();
        filter_audio_sample_rates_observed(&mut iphone, &present_car, &[]);
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Telephony),
            AudioFormat::PCM_16000_MONO
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Telephony),
            Some(AudioFormat::PCM_16000_MONO)
        );

        let absent_car = [car_format(
            StreamType::MainAudio,
            None,
            Some(AudioFormat::PCM_48000_STEREO),
            Some(AudioFormat::PCM_48000_STEREO),
        )];
        let mut iphone = defaults();
        filter_audio_sample_rates_observed(&mut iphone, &absent_car, &[]);
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Telephony),
            AudioFormat::PCM_48000_STEREO
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Telephony),
            Some(AudioFormat::PCM_48000_STEREO)
        );
    }

    #[test]
    fn output_only_car_profile_mirrors_supported_output_for_coherent_duplex() {
        // Car can play 48k stereo but advertises no capture formats at all.
        let car = [car_format(
            StreamType::MainAudio,
            None,
            None,
            Some(AudioFormat::PCM_48000_STEREO),
        )];
        let mut iphone = defaults();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &car, &[]);
        let telephony_output = output(&iphone, StreamType::MainAudio, AudioType::Telephony);
        let telephony_input = input(&iphone, StreamType::MainAudio, AudioType::Telephony).unwrap_or(AudioFormat::empty());
        assert_eq!(telephony_output, AudioFormat::PCM_48000_STEREO);
        assert_eq!(telephony_input, telephony_output);
        assert!(telephony_input.intersects(telephony_output));
        let telephony = evidence_entry(&evidence, "main_audio", "telephony");
        assert_eq!(telephony.filtered_output_mask, mask_label(Some(AudioFormat::PCM_48000_STEREO)));
        assert_eq!(telephony.filtered_input_mask, mask_label(Some(AudioFormat::PCM_48000_STEREO)));
        assert_eq!(evidence.truncated, false);
        assert_eq!(evidence.total_entries, defaults().len());
    }

    #[test]
    fn siri_speech_and_alt_audio_follow_exact_supported_rates() {
        let car = [
            car_format(
                StreamType::MainAudio,
                None,
                Some(AudioFormat::PCM_8000_MONO),
                Some(AudioFormat::PCM_8000_MONO),
            ),
            car_format(
                StreamType::AltAudio,
                None,
                Some(AudioFormat::PCM_24000_MONO),
                Some(AudioFormat::PCM_24000_MONO),
            ),
        ];
        let mut iphone = defaults();
        filter_audio_sample_rates_observed(&mut iphone, &car, &[]);
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            AudioFormat::PCM_8000_MONO
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            Some(AudioFormat::PCM_8000_MONO)
        );
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Telephony),
            AudioFormat::PCM_8000_MONO,
            "telephony falls back to the car-supported 8k mono layout"
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Telephony),
            Some(AudioFormat::PCM_8000_MONO)
        );
        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Default),
            AudioFormat::PCM_24000_MONO
        );
        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Compatibility),
            AudioFormat::PCM_24000_MONO
        );
    }

    #[test]
    fn empty_car_audio_formats_remove_all_output_capabilities_and_warn() {
        let mut iphone = defaults();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &[], &[]);
        assert!(!evidence.output_advertised);
        assert!(!evidence.car_output_advertised);
        assert_eq!(evidence.warnings, vec!["car_advertised_no_output_formats"]);
        for entry in &iphone {
            assert!(
                entry.audio_output_formats.unwrap_or(AudioFormat::empty()).is_empty(),
                "no output capability may survive an empty car capability table: {:?}/{:?}",
                entry.stream_type,
                entry.audio_type
            );
        }
        let lines = evidence.lines();
        assert!(lines[0].contains("iphone_output_advertised=false"));
        assert!(lines.iter().any(|line| line.contains("reason=car_advertised_no_output_formats")));
    }

    #[test]
    fn buffered_audio_only_car_profile_cannot_advertise_main_audio_output() {
        let car = [car_format(
            StreamType::BufferedAudio,
            Some(AudioType::Media),
            None,
            Some(AudioFormat::AAC_LC_44100_STEREO),
        )];
        let mut iphone = defaults();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &car, &[]);
        assert!(evidence.car_output_advertised);
        assert!(!evidence.output_advertised);
        assert_eq!(evidence.warnings, vec!["filtered_output_capabilities_empty"]);
        assert_eq!(evidence.car_formats[0].stream_type, "buffered_audio");
        assert_eq!(evidence.car_formats[0].output_mask, mask_label(Some(AudioFormat::AAC_LC_44100_STEREO)));
        assert!(evidence.lines().iter().any(|line| line.contains("car_advertised_no")) == false);
        assert!(
            evidence
                .lines()
                .iter()
                .any(|line| line.contains("reason=filtered_output_capabilities_empty"))
        );
    }

    #[test]
    fn car_default_audio_type_only_matches_matching_iphone_default_entry() {
        let car = [car_format(
            StreamType::MainAudio,
            Some(AudioType::Default),
            Some(AudioFormat::PCM_16000_MONO | AudioFormat::PCM_48000_STEREO),
            Some(AudioFormat::PCM_16000_MONO | AudioFormat::PCM_48000_STEREO),
        )];
        let mut iphone = defaults();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &car, &[]);
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Default),
            AudioFormat::PCM_16000_MONO
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Default),
            Some(AudioFormat::PCM_16000_MONO)
        );
        assert_eq!(output(&iphone, StreamType::MainAudio, AudioType::Media), AudioFormat::empty());
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Compatibility),
            AudioFormat::empty()
        );
        assert!(evidence.output_advertised, "Default still advertises one output format");
        assert_eq!(evidence.car_formats[0].audio_type, "default");
    }

    #[test]
    fn channel_mismatch_falls_back_to_car_supported_mono_layout() {
        // 48 kHz mono cannot consume stereo PCM without remixing; fallback
        // must advertise only the exact mono layout the car supports.
        let car = [
            car_format(
                StreamType::MainAudio,
                None,
                None,
                Some(AudioFormat::PCM_48000_MONO),
            ),
            car_format(
                StreamType::AltAudio,
                None,
                None,
                Some(AudioFormat::PCM_48000_MONO),
            ),
        ];
        let mut iphone = defaults();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &car, &[]);
        assert!(evidence.output_advertised);
        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Default),
            AudioFormat::PCM_48000_MONO
        );
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Compatibility),
            AudioFormat::PCM_48000_MONO
        );
        for entry in &iphone {
            if entry.stream_type == StreamType::MainHighAudio { continue; }
            let out = entry.audio_output_formats.unwrap_or(AudioFormat::empty());
            assert!(!out.is_empty(), "expected fallback output for {:?}/{:?}", entry.stream_type, entry.audio_type);
            assert_eq!(out - AudioFormat::PCM_48000_MONO, AudioFormat::empty());
        }
        assert!(evidence.car_output_advertised);
    }

    #[test]
    fn output_only_car_profile_logs_output_route_and_latency_absence() {
        use catplay_carplay::msg::AudioLatency;
        let car = [
            car_format(
                StreamType::MainAudio,
                None,
                None,
                Some(AudioFormat::PCM_48000_STEREO),
            ),
            car_format(
                StreamType::AltAudio,
                None,
                None,
                Some(AudioFormat::PCM_48000_STEREO),
            ),
        ];
        let latencies = [AudioLatency {
            stream_type: Some(StreamType::MainAudio),
            audio_type: None,
            sr: None,
            ss: None,
            ch: None,
            input_latency_micros: None,
            output_latency_micros: Some(250_000u64.into()),
        }];
        let mut iphone = defaults();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &car, &latencies);
        assert!(evidence.output_advertised);
        assert!(evidence.car_output_advertised);
        assert!(!evidence.car_input_advertised);
        assert_eq!(evidence.car_latency_entries, 1);
        assert_eq!(evidence.car_latency_output_entries, 1);
        assert_eq!(evidence.car_latency_input_entries, 0);
        assert!(evidence.car_latencies[0].output_present);
        assert!(!evidence.car_latencies[0].input_present);
        let lines = evidence.lines();
        assert!(lines.iter().any(|line| line.contains(
            "audio negotiation car latency: index=0 stream_type=main_audio audio_type=any input_present=false output_present=true"
        )));
    }

    #[test]
    fn evidence_is_bounded_and_redacted() {
        let car = [car_format(
            StreamType::MainAudio,
            None,
            Some(AudioFormat::PCM_48000_STEREO),
            Some(AudioFormat::PCM_48000_STEREO),
        )];
        let template = car_format(
            StreamType::MainAudio,
            Some(AudioType::Media),
            Some(AudioFormat::PCM_16000_MONO),
            Some(AudioFormat::PCM_48000_STEREO),
        );
        let mut iphone: Vec<_> = (0..MAX_NEGOTIATION_ENTRIES + 8).map(|_| template.clone()).collect();
        let evidence = filter_audio_sample_rates_observed(&mut iphone, &car, &[]);
        assert_eq!(evidence.total_entries, MAX_NEGOTIATION_ENTRIES + 8);
        assert_eq!(evidence.entries.len(), MAX_NEGOTIATION_ENTRIES);
        assert!(evidence.truncated);
        let lines = evidence.lines();
        assert_eq!(lines.len(), MAX_NEGOTIATION_ENTRIES + 1 + evidence.car_formats.len() + evidence.warnings.len());
        for line in lines {
            assert!(line.len() <= 420, "bounded log line");
            for forbidden in ["phone_id", "device_id", "mac", "password", "secret", "pairing", "audio_bytes", "payload"] {
                assert!(!line.to_ascii_lowercase().contains(forbidden), "forbidden token {forbidden}: {line}");
            }
        }
        assert_eq!(format_label(AudioFormat::PCM_16000_MONO), "PCM/16000/16/1:0x10");
        assert_eq!(audio_type_label(AudioType::Telephony), "telephony");
    }
}
