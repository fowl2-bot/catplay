//! Redacted observations of the proxied audio *lifecycle*, not audio content.
//! Only an actual SETUP, successful car audio route setup and player events
//! can move these fields. Unknown fields are deliberately never inferred.
//!
//! The serialized `audio-v1` schema is intentionally frozen: firmware parses
//! it with `deny_unknown_fields`. Detailed negotiation evidence is emitted only
//! as bounded, redacted log lines (see `proxy_rpc::audio_negotiation`).
use catplay_carplay::msg::{AudioFormat, AudioType, StreamType};
use serde::Serialize;

pub(crate) fn stream_type_label(stream_type: StreamType) -> &'static str {
    match stream_type {
        StreamType::Invalid => "invalid",
        StreamType::GeneralAudio => "general_audio",
        StreamType::MainAudio => "main_audio",
        StreamType::AltAudio => "alt_audio",
        StreamType::MainHighAudio => "main_high_audio",
        StreamType::BufferedAudio => "buffered_audio",
        StreamType::Screen => "screen",
        StreamType::AltScreen => "alt_screen",
        StreamType::VideoPlayback => "video_playback",
    }
}

pub(crate) fn stream_type_option_label(stream_type: Option<StreamType>) -> &'static str {
    match stream_type {
        Some(stream_type) => stream_type_label(stream_type),
        None => "any",
    }
}

pub(crate) fn audio_type_label(audio_type: AudioType) -> &'static str {
    match audio_type {
        AudioType::Default => "default",
        AudioType::Alert => "alert",
        AudioType::Media => "media",
        AudioType::Telephony => "telephony",
        AudioType::SpeechRecognition => "speech_recognition",
        AudioType::Compatibility => "compatibility",
    }
}

pub(crate) fn audio_type_option_label(audio_type: Option<AudioType>) -> &'static str {
    match audio_type {
        Some(audio_type) => audio_type_label(audio_type),
        None => "any",
    }
}

/// A bitmask as fixed ASCII hex. AudioFormat is 128-bit, so it cannot be
/// represented by a JSON number on the frozen wire contract; logs use hex.
pub(crate) fn mask_label(mask: Option<AudioFormat>) -> Option<String> {
    mask.map(|format| format!("0x{:x}", format.bits()))
}

pub(crate) fn format_label(format: AudioFormat) -> String {
    format!("{}:0x{:x}", format.debug_label(), format.bits())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AudioDiagnosticsV1 {
    pub schema_version: u8,
    pub sampled_at: String,
    pub stream: &'static str,
    pub output_route: &'static str,
    pub input_route: &'static str,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u32>,
    pub buffer_ms: Option<u32>,
    pub underruns: Option<u32>,
    pub overruns: Option<u32>,
    pub ducking: &'static str,
}
impl AudioDiagnosticsV1 {
    pub(crate) fn starting(sampled_at: String) -> Self {
        Self {
            schema_version: 1,
            sampled_at,
            stream: "starting",
            output_route: "unknown",
            input_route: "unknown",
            sample_rate_hz: None,
            channels: None,
            buffer_ms: None,
            underruns: None,
            overruns: None,
            ducking: "unknown",
        }
    }

    /// Setup was accepted by the car and an actual PCM route was opened.
    /// RTP playing has NOT been observed; remain in `starting` until Start.
    pub(crate) fn configured(&mut self, sample_rate: u32, channels: u32) {
        self.output_route = "headunit";
        self.sample_rate_hz = (8000..=192000)
            .contains(&sample_rate)
            .then_some(sample_rate);
        self.channels = (1..=8).contains(&channels).then_some(channels);
    }

    /// A successful bidirectional SETUP with an adopted microphone proxy is
    /// an observed input route. Simplex output-only SETUP leaves it unknown.
    pub(crate) fn configured_input(&mut self, duplex: bool) {
        if duplex && self.output_route == "headunit" {
            self.input_route = "headunit";
        }
    }

    /// The PCM latency requested by the audio proxy for the car SETUP. This is
    /// a configured target, not a measured end-to-end buffer occupancy.
    pub(crate) fn set_buffer_target(&mut self, buffer_ms: u32) {
        self.buffer_ms = (1..=2000).contains(&buffer_ms).then_some(buffer_ms);
    }

    pub(crate) fn started(&mut self) {
        if self.output_route == "headunit" {
            self.stream = "active";
        }
    }

    pub(crate) fn paused(&mut self) {
        self.stream = "stopped";
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_audio_never_invents_missing_metrics_or_routes() {
        let mut audio = AudioDiagnosticsV1::starting("2026-11-24T08:00:00Z".into());
        assert_eq!(audio.stream, "starting");
        audio.started();
        assert_eq!(audio.stream, "starting", "cannot assert playback before car setup");
        audio.configured(48_000, 2);
        assert_eq!(audio.stream, "starting", "successful setup alone is not playing");
        audio.started();
        assert_eq!(audio.stream, "active");
        assert_eq!(audio.output_route, "headunit");
        let json = serde_json::to_value(&audio).unwrap();
        assert_eq!(json["sample_rate_hz"], 48_000);
        assert_eq!(json["channels"], 2);
        for field in ["buffer_ms", "underruns", "overruns"] {
            assert!(json[field].is_null());
        }
        assert_eq!(json["input_route"], "unknown");
        assert_eq!(json["ducking"], "unknown");
        audio.set_buffer_target(32);
        assert_eq!(audio.buffer_ms, Some(32));
        audio.set_buffer_target(0);
        assert_eq!(audio.buffer_ms, None);
        audio.set_buffer_target(2001);
        assert_eq!(audio.buffer_ms, None);
        assert!(json.get("device_id").is_none());
        audio.paused();
        assert_eq!(audio.stream, "stopped");
    }

    #[test]
    fn audio_v1_wire_fields_stay_strictly_backward_compatible() {
        // Firmware deep.rs rejects unknown audio-v1 keys. Negotiation evidence
        // must therefore stay in redacted logs, not in this DTO.
        let audio = AudioDiagnosticsV1::starting("2026-11-24T08:00:00Z".into());
        let json = serde_json::to_value(&audio).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "buffer_ms",
                "channels",
                "ducking",
                "input_route",
                "output_route",
                "overruns",
                "sample_rate_hz",
                "sampled_at",
                "schema_version",
                "stream",
                "underruns",
            ]
        );
    }

    #[test]
    fn duplex_setup_records_input_route_but_simplex_does_not() {
        let mut simplex = AudioDiagnosticsV1::starting("2026-11-24T08:00:00Z".into());
        simplex.configured(48_000, 2);
        simplex.configured_input(false);
        assert_eq!(simplex.input_route, "unknown");

        let mut duplex = AudioDiagnosticsV1::starting("2026-11-24T08:00:00Z".into());
        duplex.configured(16_000, 1);
        duplex.configured_input(true);
        assert_eq!(duplex.output_route, "headunit");
        assert_eq!(duplex.input_route, "headunit");
        assert_eq!(duplex.sample_rate_hz, Some(16_000));
        assert_eq!(duplex.channels, Some(1));
    }

    #[test]
    fn invalid_format_is_unknown_not_fabricated() {
        let mut audio = AudioDiagnosticsV1::starting("2026-11-24T08:00:00Z".into());
        audio.configured(0, 20);
        assert_eq!(audio.sample_rate_hz, None);
        assert_eq!(audio.channels, None);
    }
}
