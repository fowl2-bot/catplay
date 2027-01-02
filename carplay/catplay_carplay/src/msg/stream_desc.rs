use std::{fmt, time::Duration};

use crate::{
    common::AirPlayCompressionType,
    msg::{AudioFormat, AudioType, StreamType},
};
use catplay_plist::{
    Value,
    codec::{Builder, Decode, Encode, EncodeError, Error, Input, Mode},
    plist_enum_untagged, plist_struct, u64_as_i64,
};

plist_struct! {
    pub struct StreamDescriptionAudio {
        #[plist(
            rename = "streamConnectionID",
            with = "u64_as_i64"
        )]
        pub stream_connection_id: u64,
        #[plist(rename = "type", deserialize_with = "crate::msg::streams::decode_stream_type")]
        pub stream_type: StreamType,

        #[plist(with = "crate::msg::streams::audio_format_legacy")]
        pub audio_format: AudioFormat,
        pub audio_latency_ms: u64,
        pub audio_loopback: Option<bool>,
        #[plist(default)]
        pub audio_type: AudioType,
        pub control_port: Option<u16>,
        pub data_port: Option<u16>,

        #[plist(default)]
        pub input: bool,
        pub spf: Option<u64>,
        pub vocoder_info: Option<VocoderInfo>,

        // Modern CarPlay
        #[plist(rename = "supportsRTPPacketRedundancy")]
        #[plist(default)]
        pub supports_rtp_packet_redundancy: bool,
        #[plist(default)]
        pub supports_high_accuracy_timestamps: bool
    }
}

plist_struct! {
    pub struct StreamDescriptionAudioLegacy {
        #[plist(deserialize_with = "crate::common::features::decode_airplay_compression_type")]
        pub ct: AirPlayCompressionType, // ALAC (2)
        pub spf: u64,                   // 352
        pub latency_min: u64,           // 11025
        pub latency_max: u64,           // 88200
        pub sr: u32,

        #[plist(default)]
        pub audio_mode: String, // "default"

        pub control_port: u16,
        pub is_media: bool, // true

        #[plist(rename = "type", deserialize_with = "crate::msg::streams::decode_stream_type")]
        pub stream_type: StreamType, // LegacyAudio (96)

        #[plist(rename = "streamConnectionID", with = "u64_as_i64", default)]
        pub stream_connection_id: u64, // default 0

        #[plist(default)]
        pub supports_dynamic_stream_id: bool,

        #[plist(default)]
        pub redundant_audio: u32, // default 0

        #[plist(default)]
        pub using_screen: bool, // default false

        #[plist(with = "crate::msg::streams::audio_format_legacy")]
        pub audio_format: AudioFormat,
    }
}

impl StreamDescriptionAudioLegacy {
    pub fn as_modern(&self) -> StreamDescriptionAudio {
        StreamDescriptionAudio {
            stream_connection_id: self.stream_connection_id,
            stream_type: self.stream_type,
            audio_format: self.audio_format,
            // Enforce a minimum of 250ms latency when streaming from AirPlay or AirPlay mirroring; 32ms minimum is not stable.
            audio_latency_ms: (self.latency_min.saturating_mul(1000) / u64::from(self.sr.max(1))).max(250),
            audio_loopback: None,
            audio_type: AudioType::Default,
            control_port: Some(self.control_port),
            data_port: None,
            input: false,
            spf: Some(self.spf),
            vocoder_info: None,
            supports_rtp_packet_redundancy: false,
            supports_high_accuracy_timestamps: false,
        }
    }
}

plist_struct! {
    pub struct StreamDescriptionScreen {
        #[plist(
            rename = "streamConnectionID",
            with = "u64_as_i64"
        )]
        pub stream_connection_id: u64,
        #[plist(rename = "type", deserialize_with = "crate::msg::streams::decode_stream_type")]
        pub stream_type: StreamType,
        pub latency_ms: Option<u64>,
        pub uuid: Option<String>
    }
}

/// Opaque playback-v2 / remote-control stream descriptor (`type: 130`).
///
/// Apple's playback schema evolves independently of the base AirPlay stream
/// descriptor and carries keys (`clientTypeUUID`, `clientUUID`, `channelID`,
/// `wantsDedicatedSocket`, `sendMessageAsIs`, future additions) that are not
/// all needed by the bridge. Preserve the complete plist dictionary so the
/// SETUP is relayed to the car without dropping or rejecting any key.
#[derive(Clone, PartialEq)]
pub struct StreamDescriptionPlayback {
    raw: Value,
}

impl fmt::Debug for StreamDescriptionPlayback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamDescriptionPlayback")
            .field("stream_type", &self.stream_type())
            .field("payload", &"<redacted>")
            .finish()
    }
}

impl StreamDescriptionPlayback {
    pub fn from_value(raw: Value) -> Option<Self> {
        let dict = raw.as_dictionary()?;
        let is_playback = dict
            .get("type")
            .and_then(Value::as_unsigned_integer)
            .is_some_and(|value| value == u64::from(StreamType::VideoPlayback as u8));
        is_playback.then_some(Self { raw })
    }

    pub fn stream_type(&self) -> StreamType {
        StreamType::VideoPlayback
    }

    pub fn raw(&self) -> &Value {
        &self.raw
    }

    pub fn into_raw(self) -> Value {
        self.raw
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.raw.as_dictionary()?.get(key)
    }

    pub fn string(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_string)
    }

    pub fn client_type_uuid(&self) -> Option<&str> {
        self.string("clientTypeUUID")
    }

    pub fn client_uuid(&self) -> Option<&str> {
        self.string("clientUUID")
    }
}

impl Encode for StreamDescriptionPlayback {
    fn encode<B: Builder>(&self, b: &mut B, mode: Mode) -> Result<Option<B::Item>, EncodeError> {
        self.raw.encode(b, mode)
    }
}

impl<'a> Decode<'a> for StreamDescriptionPlayback {
    fn decode(input: Input<'a>) -> Result<Self, Error> {
        let raw = Value::decode(input)?;
        Self::from_value(raw).ok_or_else(|| Error::Message("expected playback stream type 130".into()))
    }
}

plist_enum_untagged! {
    pub enum StreamDescription {
        Playback(StreamDescriptionPlayback),
        AudioLegacy(StreamDescriptionAudioLegacy),
        Audio(StreamDescriptionAudio),
        Screen(StreamDescriptionScreen),
        #[default]
        Invalid,
    }
}

plist_struct! {
    pub struct VocoderInfo {
        pub sample_rate: f64
    }
}

plist_struct! {
    pub struct StreamDescriptionResponse {
        /// Absent on playback-v2/remote-control streams (type 130).
        #[plist(default)]
        pub data_port: u16,
        #[plist(rename = "type", deserialize_with = "crate::msg::streams::decode_stream_type")]
        pub stream_type: StreamType,
        #[plist(
            rename = "streamConnectionID",
            with = "u64_as_i64",
            default
        )]
        pub stream_connection_id: u64,
        /// Playback-v2/remote-control stream identifier returned in SETUP response.
        #[plist(rename = "streamID")]
        pub stream_id: Option<u64>,
        pub control_port: Option<u16>,

        pub sample_time: Option<u64>,
        pub timestamp: Option<u64>,
        pub timestamp_raw_ns: Option<u64>,

        // Modern CarPlay
        #[plist(rename = "supportsRTPPacketRedundancy")]
        #[plist(default)]
        pub supports_rtp_packet_redundancy: bool,
        #[plist(default)]
        pub supports_high_accuracy_timestamps: bool,
    }
}

plist_struct! {
    pub struct StreamFeedback {
        pub sr: Option<f32>,
        #[plist(rename = "type", deserialize_with = "crate::msg::streams::decode_stream_type")]
        pub stream_type: StreamType,
        #[plist(
            rename = "streamConnectionID",
            with = "u64_as_i64"
        )]
        pub stream_connection_id: u64,

        pub sample_time: Option<u64>,
        pub timestamp: Option<u64>,
        pub timestamp_raw_ns: Option<u64>,
    }
}

impl StreamDescriptionScreen {
    pub fn new(stream_connection_id: u64, stream_type: StreamType, latency: Duration, uuid: &str) -> Self {
        Self {
            stream_connection_id,
            stream_type,
            latency_ms: Some(latency.as_millis() as _),
            uuid: Some(uuid.into()),
        }
    }
}

impl StreamDescriptionAudio {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream_connection_id: u64,
        latency: Duration,
        stream_type: StreamType,
        audio_format: AudioFormat,
        audio_type: AudioType,

        data_port: Option<u16>,
        control_port: Option<u16>,
        input: bool,

        supports_rtp_packet_redundancy: bool,
        supports_high_accuracy_timestamps: bool,
    ) -> Self {
        Self {
            stream_connection_id,
            audio_latency_ms: latency.as_millis() as _,
            stream_type,
            audio_format,
            audio_type,
            data_port,
            control_port,
            input,
            supports_high_accuracy_timestamps,
            supports_rtp_packet_redundancy,

            // vocoder_info
            ..Default::default()
        }
    }
}

impl StreamDescriptionResponse {
    pub fn new_audio(
        stream_type: StreamType,
        stream_connection_id: u64,
        data_port: u16,
        control_port: u16,
        supports_rtp_packet_redundancy: bool,
        supports_high_accuracy_timestamps: bool,
    ) -> Self {
        Self {
            data_port,
            control_port: Some(control_port),
            stream_type,
            stream_connection_id,
            supports_rtp_packet_redundancy,
            supports_high_accuracy_timestamps,
            ..Default::default()
        }
    }

    pub fn new_screen(stream_type: StreamType, data_port: u16) -> Self {
        Self {
            data_port,
            stream_type,
            ..Default::default()
        }
    }

    pub fn new_playback(stream_id: u64) -> Self {
        Self {
            data_port: 0,
            stream_type: StreamType::VideoPlayback,
            stream_id: Some(stream_id),
            ..Default::default()
        }
    }
}

impl From<StreamDescriptionAudio> for StreamDescription {
    fn from(value: StreamDescriptionAudio) -> Self {
        Self::Audio(value)
    }
}

impl From<StreamDescriptionScreen> for StreamDescription {
    fn from(value: StreamDescriptionScreen) -> Self {
        Self::Screen(value)
    }
}

impl From<StreamDescriptionPlayback> for StreamDescription {
    fn from(value: StreamDescriptionPlayback) -> Self {
        Self::Playback(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::Setup;

    #[test]
    fn setup_audio_format_preserves_low_64_bits_and_drops_high_bits_on_wire() {
        let desc = StreamDescriptionAudio {
            stream_connection_id: 7,
            stream_type: StreamType::MainAudio,
            audio_format: AudioFormat::PCM_48000_STEREO | AudioFormat::QC3_48000_5_1 | AudioFormat::APAC_48000_STEREO,
            audio_latency_ms: 250,
            ..Default::default()
        };

        let value = catplay_plist::to_value(&desc).unwrap();
        let catplay_plist::Value::Dictionary(fields) = value else {
            panic!("expected dictionary");
        };
        let expected_low = (AudioFormat::PCM_48000_STEREO | AudioFormat::QC3_48000_5_1).bits() as u64;
        assert_eq!(fields.get("audioFormat"), Some(&catplay_plist::Value::from(expected_low)));

        let mut binary = Vec::new();
        catplay_plist::to_writer_binary(&mut binary, &desc).unwrap();
        let decoded: StreamDescriptionAudio = catplay_plist::from_bytes(&binary).unwrap();
        assert_eq!(decoded.audio_format, AudioFormat::PCM_48000_STEREO | AudioFormat::QC3_48000_5_1);
    }

    #[test]
    fn response_without_stream_connection_id_deserializes_as_audio() {
        let response: StreamDescriptionResponse =
            catplay_plist::from_xml_bytes(b"<dict><key>dataPort</key><integer>65526</integer><key>type</key><integer>100</integer></dict>")
                .unwrap();

        assert_eq!(response.data_port, 65526);
        assert_eq!(response.stream_type, StreamType::MainAudio);
        assert_eq!(response.stream_connection_id, 0);
        assert_eq!(response.stream_id, None);
    }

    #[test]
    fn playback_v2_setup_preserves_unknown_keys_and_round_trips() {
        use catplay_plist::{Dictionary, Value, from_bytes, to_writer_binary};

        let input = Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from(130u64)),
            ("clientTypeUUID", Value::from("A6B27562-B43A-4F2D-B75F-82391E250194")),
            ("clientUUID", Value::from("session-client")),
            ("channelID", Value::from(7u64)),
            ("wantsDedicatedSocket", Value::from(true)),
            ("sendMessageAsIs", Value::from(false)),
            ("futureNested", Value::Dictionary(Dictionary::from_iter([("v", Value::from("kept"))]))),
        ]));
        let parsed = StreamDescriptionPlayback::from_value(input.clone()).expect("type 130 descriptor");
        assert_eq!(parsed.stream_type(), StreamType::VideoPlayback);
        assert_eq!(parsed.client_type_uuid(), Some("A6B27562-B43A-4F2D-B75F-82391E250194"));
        assert_eq!(parsed.client_uuid(), Some("session-client"));
        assert_eq!(parsed.get("futureNested").and_then(|v| v.as_dictionary()).and_then(|d| d.get("v")).and_then(Value::as_string), Some("kept"));
        let debug = format!("{parsed:?}");
        assert!(debug.contains("VideoPlayback"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("session-client"));
        assert!(!debug.contains("kept"));

        let setup = Setup::new(&[parsed.into()]);
        let mut wire = Vec::new();
        to_writer_binary(&mut wire, &setup).unwrap();
        let decoded: Setup = from_bytes(&wire).unwrap();
        let [StreamDescription::Playback(playback)] = decoded.streams.as_slice() else {
            panic!("expected one playback descriptor, got {:?}", decoded.streams);
        };
        assert_eq!(playback.raw(), &input);

        let mut reserialized = Vec::new();
        to_writer_binary(&mut reserialized, &decoded).unwrap();
        assert_eq!(from_bytes::<Value>(&reserialized).unwrap(), from_bytes::<Value>(&wire).unwrap());
    }

    #[test]
    fn playback_v2_setup_response_carries_stream_id_without_data_port() {
        use catplay_plist::{Dictionary, Value, from_bytes, to_writer_binary};

        let response_value = Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from(130u64)),
            ("streamID", Value::from(21474836481u64)),
            ("futureKey", Value::from("opaque")),
        ]));
        let mut wire = Vec::new();
        to_writer_binary(&mut wire, &response_value).unwrap();
        let response: StreamDescriptionResponse = from_bytes(&wire).unwrap();
        assert_eq!(response.stream_type, StreamType::VideoPlayback);
        assert_eq!(response.data_port, 0);
        assert_eq!(response.stream_id, Some(21474836481));

        let encoded = StreamDescriptionResponse::new_playback(21474836481);
        let mut out = Vec::new();
        to_writer_binary(&mut out, &encoded).unwrap();
        let decoded: StreamDescriptionResponse = from_bytes(&out).unwrap();
        assert_eq!(decoded, encoded);
    }

    #[test]
    fn type_130_is_not_misclassified_as_a_screen_stream() {
        use catplay_plist::{Dictionary, Value, from_value};

        // Even if a playback descriptor carries a streamConnectionID-like key,
        // the type discriminator selects the opaque playback variant first.
        let input = Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from(130u64)),
            ("streamConnectionID", Value::from(9u64)),
            ("clientUUID", Value::from("c")),
        ]));
        let stream: StreamDescription = from_value(&input).unwrap();
        assert!(matches!(stream, StreamDescription::Playback(_)));
    }
}
