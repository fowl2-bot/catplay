//! Redacted observations of the proxied audio *lifecycle*, not audio content.
//! Only an actual SETUP, successful car audio route setup and player events
//! can move these fields. Unknown fields are deliberately never inferred.
use serde::Serialize;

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
        assert!(json.get("device_id").is_none());
        audio.paused();
        assert_eq!(audio.stream, "stopped");
    }

    #[test]
    fn invalid_format_is_unknown_not_fabricated() {
        let mut audio = AudioDiagnosticsV1::starting("2026-11-24T08:00:00Z".into());
        audio.configured(0, 20);
        assert_eq!(audio.sample_rate_hz, None);
        assert_eq!(audio.channels, None);
    }
}
