use std::str::FromStr;

use bytes::BytesMut;
use catplay_plist::codec::{Builder, Decode, Encode, EncodeError, Error, Input, Mode, Parsed, encode::entry};

use crate::{
    modes::ChangeModes,
    msg::{
        CommandChangeMapZoomLevel, CommandDisableBluetooth, CommandDuckAudio, CommandForceKeyFrame, CommandHidSendReport,
        CommandHidSetInputMode, CommandIApSendMessage, CommandModesChanged, CommandPlayback, CommandRequestSiri, CommandRequestUI,
        CommandRequestViewArea, CommandSetLimitedUI, CommandSetNightMode, CommandShowUI, CommandSuggestUI, CommandType,
        CommandUnduckAudio, CommandUpdateViewArea,
    },
};
use catplay_plist::{CachingSerializer, PlistError, PlistResult, Value, to_writer_binary};

use super::command_registry::CommandError;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    DuckAudio(CommandDuckAudio),
    UnduckAudio(CommandUnduckAudio),
    DisableBluetooth(CommandDisableBluetooth),
    ChangeModes(ChangeModes),
    ModesChanged(CommandModesChanged),
    ForceKeyFrame(CommandForceKeyFrame),
    HidSendReport(CommandHidSendReport),
    HidSetInputMode(CommandHidSetInputMode),
    RequestSiri(CommandRequestSiri),
    RequestUI(CommandRequestUI),
    SetNightMode(CommandSetNightMode),
    SetLimitedUI(CommandSetLimitedUI),
    ShowUI(CommandShowUI),
    SuggestUI(CommandSuggestUI),
    UpdateViewArea(CommandUpdateViewArea),
    ChangeMapZoomLevel(CommandChangeMapZoomLevel),
    RequestViewArea(CommandRequestViewArea),

    IApSendMessage(CommandIApSendMessage),

    /// Pass-through playback-v2 / stream-130 command or event preserving all
    /// keys (including unknown ones) as a raw plist dictionary.
    Playback(CommandPlayback),
}

impl Command {
    pub fn get_type(&self) -> CommandType {
        match self {
            Command::DuckAudio(_) => CommandType::DuckAudio,
            Command::UnduckAudio(_) => CommandType::UnduckAudio,
            Command::DisableBluetooth(_) => CommandType::DisableBluetooth,
            Command::ChangeModes(_) => CommandType::ChangeModes,
            Command::ModesChanged(_) => CommandType::ModesChanged,
            Command::ForceKeyFrame(_) => CommandType::ForceKeyFrame,
            Command::HidSendReport(_) => CommandType::HidSendReport,
            Command::HidSetInputMode(_) => CommandType::HidSetInputMode,
            Command::RequestSiri(_) => CommandType::RequestSiri,
            Command::RequestUI(_) => CommandType::RequestUI,
            Command::SetNightMode(_) => CommandType::SetNightMode,
            Command::SetLimitedUI(_) => CommandType::SetLimitedUI,
            Command::ShowUI(_) => CommandType::ShowUI,
            Command::SuggestUI(_) => CommandType::SuggestUI,
            Command::UpdateViewArea(_) => CommandType::UpdateViewArea,
            Command::ChangeMapZoomLevel(_) => CommandType::ChangeMapZoomLevel,
            Command::RequestViewArea(_) => CommandType::RequestViewArea,
            Command::IApSendMessage(_) => CommandType::IApSendMessage,
            Command::Playback(playback) => playback.kind,
        }
    }

    /// RTSP `X-Apple-StreamID` header associated with a playback command.
    pub fn stream_id(&self) -> Option<&str> {
        match self {
            Command::Playback(playback) => playback.stream_id.as_deref(),
            _ => None,
        }
    }

    /// Attach transport header metadata without changing the plist payload.
    pub fn with_stream_id(mut self, stream_id: Option<String>) -> Self {
        if let Command::Playback(playback) = &mut self {
            playback.stream_id = stream_id;
        }
        self
    }

    pub fn serialize_caching(&self, serializer: &mut CachingSerializer) -> PlistResult<BytesMut> {
        serializer.serialize(&self)
    }

    pub fn serialize(&self) -> PlistResult<Vec<u8>> {
        let mut payload = Vec::new();
        to_writer_binary(&mut payload, self)?;
        Ok(payload)
    }

    pub fn deserialize(payload: &[u8]) -> Result<Self, CommandError> {
        if payload.is_empty() {
            return Err(CommandError::InvalidPayload(PlistError::Empty));
        }
        let doc = Parsed::parse(payload).map_err(invalid)?;
        let root = doc.root();
        let name = root
            .required("type")
            .and_then(Input::decode::<String>)
            .map_err(invalid)?;
        let kind = CommandType::from_str(&name);
        // Opaque playback commands carry open-schema root keys.
        if !kind.as_ref().is_ok_and(|kind| kind.is_playback()) {
            crate::unknown_protocol::observe_unknown_plist_keys_input(root, crate::msg::plist_keys::COMMAND_ROOT_KEYS);
        }
        let Ok(kind) = kind else {
            if crate::unknown_protocol::plist_input_contains_sensitive_key(root) {
                crate::unknown_protocol::record_key_redacted_with_bytes("airplay", "command", &name, payload);
            } else {
                crate::unknown_protocol::record_key_with_bytes("airplay", "command", &name, payload);
            }
            return Err(CommandError::UnknownCommand(name));
        };
        Self::decode_body(root, kind).map_err(|e| CommandError::FailedDeserialize(name, PlistError::Decode(e.to_string())))
    }

    pub fn deserialize_caching(payload: &[u8], _serializer: &mut CachingSerializer) -> Result<Self, CommandError> {
        // Only encoding needs reusable scratch. Decoding borrows the document.
        if !payload.is_empty() && !payload.starts_with(b"bplist00") {
            return Err(CommandError::InvalidPayload(PlistError::Decode("expected binary plist".into())));
        }
        Self::deserialize(payload)
    }

    fn decode_body(root: Input<'_>, cmd_type: CommandType) -> Result<Self, Error> {
        // The envelope validates a unique type. Body fields historically
        // passed through Dictionary, where later entries replace earlier ones.
        let root = root.last_key_wins();
        if cmd_type.is_playback() {
            let raw = Value::decode(root)?;
            let playback = CommandPlayback::try_from(raw).map_err(Error::Message)?;
            return Ok(Command::Playback(playback));
        }
        let params = if cmd_type == CommandType::HidSendReport {
            root
        } else {
            root.get("params")?.unwrap_or_else(Input::empty_dict)
        };
        if cmd_type != CommandType::HidSendReport {
            crate::unknown_protocol::observe_unknown_plist_keys_input(params, command_param_keys(cmd_type));
        }
        match cmd_type {
            CommandType::DuckAudio => params.decode().map(Command::DuckAudio),
            CommandType::UnduckAudio => params.decode().map(Command::UnduckAudio),
            CommandType::DisableBluetooth => params.decode().map(Command::DisableBluetooth),
            CommandType::ChangeModes => params.decode().map(Command::ChangeModes),
            CommandType::ModesChanged => params.decode().map(Command::ModesChanged),
            CommandType::ForceKeyFrame => params.decode().map(Command::ForceKeyFrame),
            CommandType::HidSetInputMode => params.decode().map(Command::HidSetInputMode),
            CommandType::RequestSiri => params.decode().map(Command::RequestSiri),
            CommandType::RequestUI => params.decode().map(Command::RequestUI),
            CommandType::SetNightMode => params.decode().map(Command::SetNightMode),
            CommandType::SetLimitedUI => params.decode().map(Command::SetLimitedUI),
            CommandType::ShowUI => params.decode().map(Command::ShowUI),
            CommandType::SuggestUI => params.decode().map(Command::SuggestUI),
            CommandType::UpdateViewArea => params.decode().map(Command::UpdateViewArea),
            CommandType::ChangeMapZoomLevel => params.decode().map(Command::ChangeMapZoomLevel),
            CommandType::RequestViewArea => params.decode().map(Command::RequestViewArea),
            CommandType::IApSendMessage => params.decode().map(Command::IApSendMessage),
            CommandType::HidSendReport => params.decode().map(Command::HidSendReport),
            CommandType::InsertPlayQueueItem
            | CommandType::RemovePlayQueueItem
            | CommandType::SetRate
            | CommandType::Seek
            | CommandType::Stop
            | CommandType::PlaybackInfo
            | CommandType::SetProperty
            | CommandType::Property
            | CommandType::UnhandledURL
            | CommandType::StreamingKey
            | CommandType::AuthorizeItem
            | CommandType::PlaybackState
            | CommandType::PlaybackError
            | CommandType::SetVideoPlaybackAllowed
            | CommandType::ChangeVideoPlaybackToAudioOnly
            | CommandType::VideoPlayerBackButtonEvent => unreachable!("playback commands are decoded as opaque values"),
        }
    }
}

fn command_param_keys(cmd_type: CommandType) -> &'static [&'static str] {
    use crate::msg::plist_keys::*;
    match cmd_type {
        CommandType::DuckAudio | CommandType::UnduckAudio => COMMAND_DUCK_AUDIO_KEYS,
        CommandType::DisableBluetooth => COMMAND_DISABLE_BLUETOOTH_KEYS,
        CommandType::ChangeModes => COMMAND_CHANGE_MODES_KEYS,
        CommandType::ModesChanged => COMMAND_MODES_CHANGED_KEYS,
        CommandType::ForceKeyFrame => COMMAND_FORCE_KEY_FRAME_KEYS,
        CommandType::HidSetInputMode => COMMAND_HID_SET_INPUT_MODE_KEYS,
        CommandType::RequestSiri => COMMAND_REQUEST_SIRI_KEYS,
        CommandType::RequestUI => COMMAND_REQUEST_UI_KEYS,
        CommandType::SetNightMode => COMMAND_SET_NIGHT_MODE_KEYS,
        CommandType::SetLimitedUI => COMMAND_SET_LIMITED_UI_KEYS,
        CommandType::ChangeMapZoomLevel => COMMAND_CHANGE_MAP_ZOOM_LEVEL_KEYS,
        CommandType::ShowUI => COMMAND_SHOW_UI_KEYS,
        CommandType::SuggestUI => COMMAND_SUGGEST_UI_KEYS,
        CommandType::UpdateViewArea => COMMAND_UPDATE_VIEW_AREA_KEYS,
        CommandType::RequestViewArea => COMMAND_REQUEST_VIEW_AREA_KEYS,
        CommandType::IApSendMessage => COMMAND_IAP_SEND_MESSAGE_KEYS,
        CommandType::HidSendReport => COMMAND_ROOT_KEYS,
        // Opaque playback payloads have an open schema and no known-key list.
        CommandType::InsertPlayQueueItem
        | CommandType::RemovePlayQueueItem
        | CommandType::SetRate
        | CommandType::Seek
        | CommandType::Stop
        | CommandType::PlaybackInfo
        | CommandType::SetProperty
        | CommandType::Property
        | CommandType::UnhandledURL
        | CommandType::StreamingKey
        | CommandType::AuthorizeItem
        | CommandType::PlaybackState
        | CommandType::PlaybackError
        | CommandType::SetVideoPlaybackAllowed
        | CommandType::ChangeVideoPlaybackToAudioOnly
        | CommandType::VideoPlayerBackButtonEvent => &[],
    }
}

fn invalid(e: Error) -> CommandError {
    CommandError::InvalidPayload(PlistError::Decode(e.to_string()))
}

impl Encode for Command {
    fn encode<B: Builder>(&self, b: &mut B, mode: Mode) -> Result<Option<B::Item>, EncodeError> {
        if let Command::Playback(playback) = self {
            return playback.raw.encode(b, mode);
        }
        let mut map = b.begin_dict()?;
        entry(b, &mut map, "type", self.get_type().as_str())?;

        match self {
            Command::HidSendReport(data) => {
                // `hidSendReport` is flattened (no `params` envelope).
                entry(b, &mut map, "hidReport", &data.hid_report)?;
                if let Some(timestamp) = data.timestamp {
                    entry(b, &mut map, "timestamp", &timestamp)?;
                }
                entry(b, &mut map, "uuid", &data.uuid)?;
            }
            Command::DuckAudio(data) => entry(b, &mut map, "params", data)?,
            Command::UnduckAudio(data) => entry(b, &mut map, "params", data)?,
            Command::DisableBluetooth(data) => entry(b, &mut map, "params", data)?,
            Command::ChangeModes(data) => entry(b, &mut map, "params", data)?,
            Command::ModesChanged(data) => entry(b, &mut map, "params", data)?,
            Command::ForceKeyFrame(data) => entry(b, &mut map, "params", data)?,
            Command::HidSetInputMode(data) => entry(b, &mut map, "params", data)?,
            Command::RequestSiri(data) => entry(b, &mut map, "params", data)?,
            Command::RequestUI(data) => entry(b, &mut map, "params", data)?,
            Command::SetNightMode(data) => entry(b, &mut map, "params", data)?,
            Command::SetLimitedUI(data) => entry(b, &mut map, "params", data)?,
            Command::ShowUI(data) => entry(b, &mut map, "params", data)?,
            Command::SuggestUI(data) => entry(b, &mut map, "params", data)?,
            Command::UpdateViewArea(data) => entry(b, &mut map, "params", data)?,
            Command::ChangeMapZoomLevel(data) => entry(b, &mut map, "params", data)?,
            Command::RequestViewArea(data) => entry(b, &mut map, "params", data)?,
            Command::IApSendMessage(data) => entry(b, &mut map, "params", data)?,
            Command::Playback(_) => unreachable!("handled above"),
        }

        b.end(map).map(Some)
    }
}

impl<'a> Decode<'a> for Command {
    fn decode(root: Input<'a>) -> Result<Self, Error> {
        let name = root.required("type")?.decode::<String>()?;
        let kind = CommandType::from_str(&name).map_err(|_| {
            crate::unknown_protocol::record_key("airplay", "command", &name);
            Error::Message(format!("unknown AirPlay command type: {name}"))
        })?;
        Self::decode_body(root, kind)
    }
}

#[cfg(test)]
mod tests {
    use catplay_plist::{Dictionary, Value, from_bytes, to_writer_binary};

    use crate::msg::{
        Command, CommandChangeMapZoomLevel, CommandForceKeyFrame, CommandRequestUI, CommandRequestViewArea, CommandShowUI,
        CommandSuggestUI, CommandUpdateViewArea,
    };

    #[test]
    fn update_view_area_wire_payload_is_an_index_not_a_rectangle() {
        let cmd = Command::UpdateViewArea(super::super::CommandUpdateViewArea {
            uuid: "display".into(),
            view_area_index: 1,
            animation_duration_millis: 250,
            adjacent_view_areas: Some(vec![0]),
        });
        let mut params = Dictionary::new();
        params.insert("uuid".into(), "display".into());
        params.insert("viewAreaIndex".into(), 1u64.into());
        params.insert("animationDurationMillis".into(), 250u64.into());
        params.insert("adjacentViewAreas".into(), Value::Array(vec![0u64.into()]));
        let mut expected = Dictionary::new();
        expected.insert("type".into(), "updateViewArea".into());
        expected.insert("params".into(), params.into());
        let payload = cmd.serialize().unwrap();
        assert_eq!(from_bytes::<Value>(&payload).unwrap(), expected.into());
        assert_eq!(Command::deserialize(&payload).unwrap(), cmd);
        assert!(matches!(cmd.get_type().direction(), super::super::CommandDirection::FromAccessory));
    }

    #[test]
    fn request_view_area_wire_payload_carries_uuid_and_index() {
        let mut params = Dictionary::new();
        params.insert("uuid".into(), "display".into());
        params.insert("viewAreaIndex".into(), 1u64.into());
        let mut payload = Dictionary::new();
        payload.insert("type".into(), "requestViewArea".into());
        payload.insert("params".into(), params.into());
        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &Value::Dictionary(payload)).unwrap();

        let cmd = Command::deserialize(&binary).unwrap();
        assert_eq!(
            cmd,
            Command::RequestViewArea(CommandRequestViewArea {
                uuid: "display".into(),
                view_area_index: 1,
            })
        );
        assert!(matches!(cmd.get_type().direction(), super::super::CommandDirection::FromDevice));
    }

    #[test]
    fn test_serialize_payload_direct_hid() {
        let report = Command::HidSendReport(super::super::CommandHidSendReport {
            hid_report: vec![1, 2, 3, 4].into(),
            timestamp: Some(123),
            uuid: "test".into(),
        });
        let mut expected = Dictionary::new();
        expected.insert("type".into(), "hidSendReport".into());
        expected.insert("hidReport".into(), Value::Data(vec![1, 2, 3, 4]));
        expected.insert("timestamp".into(), Value::Integer(123.into()));
        expected.insert("uuid".into(), "test".into());

        let payload = report.serialize().unwrap();
        let as_value = from_bytes::<Value>(&payload).unwrap();
        assert_eq!(as_value, expected.into());

        let deser = Command::deserialize(&payload).unwrap();
        assert_eq!(deser, report);
    }

    #[test]
    fn test_serialize_payload_direct_duck() {
        let report = Command::DuckAudio(super::super::CommandDuckAudio {
            duration_ms: 100.0,
            volume: 101.0,
        });

        let mut expected = Dictionary::new();
        expected.insert("type".into(), "duckAudio".into());
        let mut expected_params = Dictionary::new();
        expected_params.insert("durationMs".into(), 100.0.into());
        expected_params.insert("volume".into(), 101.0.into());
        expected.insert("params".into(), expected_params.into());

        let payload = report.serialize().unwrap();
        let as_value = from_bytes::<Value>(&payload).unwrap();
        assert_eq!(as_value, expected.into());

        let deser = Command::deserialize(&payload).unwrap();
        assert_eq!(deser, report);
    }

    #[test]
    fn test_deserialize_request_ui_params_variants() {
        let cases = [
            {
                let mut params = Dictionary::new();
                params.insert("url".into(), "https://example.com".into());

                let mut command = Dictionary::new();
                command.insert("type".into(), "requestUI".into());
                command.insert("params".into(), params.into());
                command
            },
            {
                let mut command = Dictionary::new();
                command.insert("type".into(), "requestUI".into());
                command.insert("params".into(), Dictionary::new().into());
                command
            },
            {
                let mut command = Dictionary::new();
                command.insert("type".into(), "requestUI".into());
                command
            },
        ];
        let expected_urls = [Some("https://example.com"), None, None];

        for (command, expected_url) in cases.into_iter().zip(expected_urls) {
            let mut payload = Vec::new();
            to_writer_binary(&mut payload, &command).unwrap();

            let deserialized = Command::deserialize(&payload).unwrap();
            assert_eq!(
                deserialized,
                Command::RequestUI(CommandRequestUI {
                    url: expected_url.map(str::to_owned),
                })
            );
        }
    }

    #[test]
    fn test_deserialize_change_map_zoom_level() {
        // Sent by a VW MMX head unit when zooming the map on the instrument cluster.
        let mut params = Dictionary::new();
        params.insert("zoomDirection".into(), 1u64.into());
        params.insert("uuid".into(), "b7e6c5a0-2222-4000-8000-000000000002".into());

        let mut command = Dictionary::new();
        command.insert("type".into(), "changeMapZoomLevel".into());
        command.insert("params".into(), params.into());

        let mut payload = Vec::new();
        to_writer_binary(&mut payload, &command).unwrap();

        let expected = Command::ChangeMapZoomLevel(CommandChangeMapZoomLevel {
            zoom_direction: 1,
            uuid: "b7e6c5a0-2222-4000-8000-000000000002".into(),
        });
        let deserialized = Command::deserialize(&payload).unwrap();
        assert_eq!(deserialized, expected);

        // The command is proxied to the iPhone, so it must survive serialization.
        let reserialized = Command::deserialize(&deserialized.serialize().unwrap()).unwrap();
        assert_eq!(reserialized, expected);
    }

    #[test]
    fn test_deserialize_force_key_frame_with_uuid() {
        // Sent by a VW MMX head unit to request a keyframe for the instrument cluster (alt screen).
        let mut params = Dictionary::new();
        params.insert("uuid".into(), "b7e6c5a0-2222-4000-8000-000000000002".into());

        let mut command = Dictionary::new();
        command.insert("type".into(), "forceKeyFrame".into());
        command.insert("params".into(), params.into());

        let mut payload = Vec::new();
        to_writer_binary(&mut payload, &command).unwrap();

        let expected = Command::ForceKeyFrame(CommandForceKeyFrame {
            uuid: Some("b7e6c5a0-2222-4000-8000-000000000002".into()),
        });
        let deserialized = Command::deserialize(&payload).unwrap();
        assert_eq!(deserialized, expected);

        // The command is proxied to the iPhone, so the display UUID must survive serialization.
        let reserialized = from_bytes::<Value>(&deserialized.serialize().unwrap()).unwrap();
        assert_eq!(reserialized, command.into());
    }

    #[test]
    fn test_serialize_force_key_frame_without_uuid() {
        let mut command = Dictionary::new();
        command.insert("type".into(), "forceKeyFrame".into());
        command.insert("params".into(), Dictionary::new().into());

        let payload = Command::ForceKeyFrame(CommandForceKeyFrame { uuid: None })
            .serialize()
            .unwrap();
        assert_eq!(from_bytes::<Value>(&payload).unwrap(), command.into());
    }
    fn assert_command_wire(name: &str, params: Dictionary, expected: Command) {
        let fields = Dictionary::from_iter([("type", Value::from(name)), ("params", Value::Dictionary(params))]);
        let mut wire = Vec::new();
        to_writer_binary(&mut wire, &fields).unwrap();
        assert_eq!(Command::deserialize(&wire).unwrap(), expected);
        assert_eq!(
            from_bytes::<Value>(&expected.serialize().unwrap()).unwrap(),
            Value::Dictionary(fields)
        );
    }

    #[test]
    fn show_ui_wire_format() {
        for url in [None, Some("maps:/car/instrumentcluster")] {
            let mut params = Dictionary::from_iter([("uuid", Value::from("display"))]);
            if let Some(url) = url {
                params.insert("url".into(), url.into());
            }
            assert_command_wire(
                "showUI",
                params,
                Command::ShowUI(CommandShowUI {
                    uuid: "display".into(),
                    url: url.map(String::from),
                }),
            );
        }
    }

    #[test]
    fn suggest_ui_wire_format() {
        for urls in [vec![], vec!["maps:/car/instrumentcluster", "maps:/car/instrumentcluster/map"]] {
            let params = Dictionary::from_iter([("urls", Value::Array(urls.iter().map(|url| Value::from(*url)).collect()))]);
            assert_command_wire(
                "suggestUI",
                params,
                Command::SuggestUI(CommandSuggestUI {
                    urls: urls.into_iter().map(String::from).collect(),
                }),
            );
        }
    }

    #[test]
    fn update_view_area_wire_format() {
        for (index, duration, adjacent) in [(0u32, 0u32, Some(vec![])), (2, 250, Some(vec![1u32, 3])), (1, 0, None)] {
            let mut params = Dictionary::from_iter([
                ("uuid", Value::from("display")),
                ("viewAreaIndex", Value::from(index)),
                ("animationDurationMillis", Value::from(duration)),
            ]);
            if let Some(areas) = &adjacent {
                params.insert(
                    "adjacentViewAreas".into(),
                    Value::Array(areas.iter().copied().map(Value::from).collect()),
                );
            }
            assert_command_wire(
                "updateViewArea",
                params,
                Command::UpdateViewArea(CommandUpdateViewArea {
                    uuid: "display".into(),
                    view_area_index: index,
                    animation_duration_millis: duration,
                    adjacent_view_areas: adjacent,
                }),
            );
        }
    }
}

#[cfg(test)]
mod playback_command_tests {
    use super::*;
    use catplay_plist::{Dictionary, Value, from_bytes, to_writer_binary};

    fn wire(fields: Dictionary) -> Vec<u8> {
        let mut bytes = Vec::new();
        to_writer_binary(&mut bytes, &Value::Dictionary(fields)).unwrap();
        bytes
    }

    #[test]
    fn playback_commands_round_trip_and_preserve_unknown_keys() {
        let cases = [
            (
                "insertPlayQueueItem",
                Dictionary::from_iter([
                    ("item", Value::Dictionary(Dictionary::from_iter([
                        ("uuid", Value::from("item-uuid")),
                        ("Content-Location", Value::from("https://example.invalid/movie.m3u8")),
                        ("IsTLSEnabled", Value::from(true)),
                        ("futureKey", Value::from("kept")),
                    ]))),
                    ("itemAfter", Value::from("after-uuid")),
                    ("futureParam", Value::from(42u64)),
                ]),
                CommandType::InsertPlayQueueItem,
            ),
            (
                "removePlayQueueItem",
                Dictionary::from_iter([
                    ("uuid", Value::from("item-uuid")),
                    ("futureParam", Value::from(true)),
                ]),
                CommandType::RemovePlayQueueItem,
            ),
            (
                "setRate",
                Dictionary::from_iter([
                    ("rate", Value::from(1.0)),
                    ("futureParam", Value::from("kept")),
                ]),
                CommandType::SetRate,
            ),
            (
                "playbackState",
                Dictionary::from_iter([
                    ("name", Value::from("playing")),
                    ("item", Value::Dictionary(Dictionary::from_iter([("uuid", Value::from("item-uuid"))]))),
                    ("futureEventField", Value::from("kept")),
                ]),
                CommandType::PlaybackState,
            ),
        ];

        for (name, params, expected_kind) in cases {
            let fields = Dictionary::from_iter([("type", Value::from(name)), ("params", Value::Dictionary(params.clone()))]);
            let bytes = wire(fields.clone());
            let parsed = Command::deserialize(&bytes).unwrap();
            assert_eq!(parsed.get_type(), expected_kind);
            let Command::Playback(playback) = &parsed else {
                panic!("expected opaque playback command for {name}");
            };
            assert_eq!(playback.type_name(), name);
            assert_eq!(playback.params(), Some(&params));
            assert_eq!(playback.raw, Value::Dictionary(fields.clone()));

            // Unknown keys survive a full encode/decode cycle.
            let round_trip = from_bytes::<Value>(&parsed.serialize().unwrap()).unwrap();
            assert_eq!(round_trip, Value::Dictionary(fields));
            assert_eq!(Command::deserialize(&parsed.serialize().unwrap()).unwrap(), parsed);
        }
    }

    #[test]
    fn playback_command_preserves_non_dictionary_params_as_opaque_value() {
        let fields = Dictionary::from_iter([
            ("type", Value::from("playbackInfo")),
            ("params", Value::from("future-scalar-payload")),
        ]);
        let parsed = Command::deserialize(&wire(fields.clone())).unwrap();
        assert_eq!(parsed.get_type(), CommandType::PlaybackInfo);
        assert!(matches!(&parsed, Command::Playback(p) if p.raw == Value::Dictionary(fields.clone())));
        assert_eq!(from_bytes::<Value>(&parsed.serialize().unwrap()).unwrap(), Value::Dictionary(fields));
    }

    #[test]
    fn playback_command_debug_redacts_sensitive_values() {
        let secret_url = "https://media.invalid/private/movie.m3u8?token=SECRET_URL_TOKEN";
        let secret_drm = "SECRET_DRM_CONTENT_KEY_0123456789";
        let secret_auth = "Bearer SECRET_AUTH_TOKEN_abcdef";
        let raw = Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from("insertPlayQueueItem")),
            (
                "params",
                Value::Dictionary(Dictionary::from_iter([
                    (
                        "item",
                        Value::Dictionary(Dictionary::from_iter([
                            ("Content-Location", Value::from(secret_url)),
                            ("streamingKey", Value::from(secret_drm)),
                            ("Authorization", Value::from(secret_auth)),
                            ("fpSessionID", Value::from(secret_drm)),
                            ("authToken", Value::from(secret_auth)),
                        ])),
                    ),
                ])),
            ),
        ]));
        let playback = CommandPlayback::new(CommandType::InsertPlayQueueItem, raw);
        let command = Command::Playback(playback.clone());
        for rendered in [format!("{playback:?}"), format!("{command:?}")] {
            for secret in [secret_url, secret_drm, secret_auth] {
                assert!(!rendered.contains(secret), "secret leaked in Debug output: {rendered}");
            }
            assert!(rendered.contains("InsertPlayQueueItem") || rendered.contains("insertPlayQueueItem"));
            assert!(rendered.contains("<redacted>"), "expected redacted marker: {rendered}");
        }
    }

    #[test]
    fn playback_command_stream_id_is_metadata_and_not_serialized() {
        let fields = Dictionary::from_iter([
            ("type", Value::from("setRate")),
            ("params", Value::Dictionary(Dictionary::from_iter([("rate", Value::from(0.0))]))),
        ]);
        let parsed = Command::deserialize(&wire(fields.clone()))
            .unwrap()
            .with_stream_id(Some("21474836481".into()));
        assert_eq!(parsed.stream_id(), Some("21474836481"));
        assert_eq!(from_bytes::<Value>(&parsed.serialize().unwrap()).unwrap(), Value::Dictionary(fields));
    }
}
