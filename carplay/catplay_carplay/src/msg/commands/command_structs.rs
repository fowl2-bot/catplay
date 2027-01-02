use std::{fmt, str::FromStr};

use crate::{
    modes::{ChangeModes, ModesChanged},
    msg::CommandType,
};
use catplay_plist::{Dictionary, PlistByteArray, Value, plist_enum_repr, plist_struct};

plist_struct! {
    pub struct CommandDuckAudio {
        /// Number of milliseconds the ramp down should last.
        pub duration_ms: f64,
        /// Recommended final dB attenuation of the audio at the end of the duck (-144 to 0dB).
        pub volume: f64
    }
}

plist_struct! {
    pub struct CommandUnduckAudio {
        /// Number of milliseconds the ramp up should last.
        pub duration_ms: f64,
        pub volume: f64
    }
}

plist_struct! {
    pub struct CommandDisableBluetooth {
        /// MAC address of Bluetooth device to disable connectivity to (that is, the iOS device).
        #[plist(rename = "deviceID")]
        pub device_id: String,
    }
}

plist_struct! {
    pub struct CommandChangeModes(pub ChangeModes);
}

plist_struct! {
    pub struct CommandModesChanged(pub ModesChanged);
}

plist_struct! {
    pub struct CommandForceKeyFrame {
        /// UUID of the display that needs a keyframe. If omitted, the main display is implied.
        pub uuid: Option<String>
    }
}

plist_struct! {
    pub struct CommandHidSendReport {
        /// USB-formatted HID report.
        pub hid_report: PlistByteArray,
        /// NTP timestamp when the event occurred (synchronized to the device's clock).
        pub timestamp: Option<u64>,
        /// UUID to uniquely identify the HID device.
        pub uuid: String
    }
}

plist_enum_repr! {
    #[repr(u8)]
    pub enum HidInputMode {
        #[default]
        Default = 0,
        Character = 1,
        Scrolling = 2,
        ScrollingWithCharacters = 3,
        DialPad = 4
    }
}

plist_struct! {
    pub struct CommandHidSetInputMode {
        hid_input_mode: HidInputMode,
        /// UUID to uniquely identify the HID device.
        uuid: String
    }
}

plist_enum_repr! {
    #[repr(u8)]
    pub enum SiriAction {
        /// Indicate that the device should begin preparing Siri. At this point, no audio or video resources will be taken.
        #[default]
        Prewarm = 1,
        /// Indicate to the device that the Siri button has been depressed.
        ButtonDown = 2,
        /// Indicate to the device that the Siri button has been released.
        ButtonUp = 3
    }
}

plist_struct! {
    pub struct CommandRequestSiri {
        pub siri_action: SiriAction,
    }
}

plist_struct! {
    pub struct CommandRequestUI {
        pub url: Option<String>,
    }
}

plist_struct! {
    pub struct CommandSetNightMode {
        /// True if it is dark outside, false otherwise.
        pub night_mode: bool,
    }
}

plist_struct! {
    pub struct CommandSetLimitedUI {
        /// True if certain UI elements should be limited.
        #[plist(rename = "limitedUI")]
        pub limited_ui: bool,
    }
}

plist_struct! {
    pub struct CommandChangeMapZoomLevel {
        /// Direction to zoom the map in (observed value 1 when zooming via the instrument cluster).
        pub zoom_direction: i64,
        /// UUID of the display showing the map.
        pub uuid: String
    }
}

// Phone -> receiver. Advisory request to select a pre-declared view area.
// The receiver is the authority and answers with `updateViewArea`.
plist_struct! {
    pub struct CommandRequestViewArea {
        pub uuid: String,
        pub view_area_index: u32,
    }
}

plist_struct! {
    pub struct CommandUpdateVehicleInformation {
        // TODO
    }
}

plist_struct! {
    pub struct CommandIApSendMessage {
        pub data: PlistByteArray
    }
}

plist_struct! {
    pub struct CommandFlushAudio {}
}

plist_struct! {
    pub struct CommandPerformHapticFeedback {
        pub haptic_feedback_type: u8,
        pub uuid: String
    }
}

plist_struct! {
    pub struct CommandShowUI {
        pub uuid: String,
        pub url: Option<String>,
    }
}

plist_struct! {
    pub struct CommandSuggestUI {
        pub urls: Vec<String>,
    }
}

plist_struct! {
    pub struct CommandUpdateViewArea {
        pub uuid: String,
        pub view_area_index: u32,
        pub animation_duration_millis: u32,
        pub adjacent_view_areas: Option<Vec<u32>>,
    }
}

/// Opaque playback-v2 / stream-130 command envelope.
///
/// Apple's playback command schemas are richer than the bridge needs and
/// evolve independently. Store the complete root plist dictionary (including
/// `type`, `params`, nested items and unknown future keys) so serialization
/// preserves it byte-for-value instead of rejecting or dropping fields.
///
/// `stream_id` is transport metadata from the `X-Apple-StreamID` RTSP header;
/// it is not part of the plist payload.
#[derive(Clone, PartialEq)]
pub struct CommandPlayback {
    pub kind: CommandType,
    pub raw: Value,
    pub stream_id: Option<String>,
}

impl fmt::Debug for CommandPlayback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandPlayback")
            .field("kind", &self.kind)
            .field("payload", &"<redacted>")
            .finish()
    }
}

impl CommandPlayback {
    pub fn new(kind: CommandType, raw: Value) -> Self {
        debug_assert!(kind.is_playback());
        Self {
            kind,
            raw,
            stream_id: None,
        }
    }

    pub fn with_stream_id(mut self, stream_id: Option<String>) -> Self {
        self.stream_id = stream_id;
        self
    }

    pub fn params(&self) -> Option<&Dictionary> {
        self.raw
            .as_dictionary()?
            .get("params")?
            .as_dictionary()
    }

    pub fn type_name(&self) -> &str {
        self.kind.as_ref()
    }
}

impl TryFrom<Value> for CommandPlayback {
    type Error = String;

    fn try_from(raw: Value) -> Result<Self, Self::Error> {
        let name = raw
            .as_dictionary()
            .and_then(|dict| dict.get("type"))
            .and_then(Value::as_string)
            .ok_or_else(|| "playback command missing string type".to_string())?;
        let kind = CommandType::from_str(name).map_err(|_| format!("unknown playback command type: {name}"))?;
        if !kind.is_playback() {
            return Err(format!("not a playback command type: {name}"));
        }
        Ok(Self::new(kind, raw))
    }
}
