use std::sync::{Mutex, OnceLock};

use bytes::BytesMut;
use catplay_carplay::msg::{AudioFormatStruct, Command, CommandError, StreamType, TeardownPayload};
use catplay_carplay::rtsp_frame::RtspMethod;
use catplay_carplay::rtsp_transport::{RtspFrame, RtspFrameCodec};
use catplay_carplay::screen::{ScreenFrameHeader, ScreenOpCode};
use catplay_carplay::unknown_protocol;
use catplay_plist::{Dictionary, Value, to_writer_binary};

struct CaptureLogger;

fn logs() -> &'static Mutex<Vec<String>> {
    static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let _ = log::set_boxed_logger(Box::new(CaptureLogger));
        let _ = log::set_max_level(log::LevelFilter::Warn);
        Mutex::new(Vec::new())
    })
}

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            if let Ok(mut logs) = logs().lock() {
                logs.push(record.args().to_string());
            }
        }
    }

    fn flush(&self) {}
}

#[test]
fn deduplication_logs_a_new_key_once() {
    let logs = logs();
    let observations = unknown_protocol::UnknownProtocolObservations::new();
    let raw = "UniqueUnknownLogKeyXYZ\r";
    assert!(observations.observe_key("airplay", "command", raw));
    assert!(!observations.observe_key("airplay", "command", raw));
    let snapshot = observations.snapshot();
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].count, 2);
    let sanitized = &snapshot.entries[0].key;
    assert_eq!(sanitized, "UniqueUnknownLogKeyXYZ_");
    let captured = logs.lock().unwrap();
    assert_eq!(
        captured
            .iter()
            .filter(|line| line.contains(sanitized.as_str()))
            .count(),
        1,
        "a newly seen key must be logged exactly once"
    );
}

#[test]
fn unknown_protocol_inputs_recover_and_are_observed() {
    // Unknown AirPlay command: a bounded error is returned, not a panic.
    let command_name = format!("unknownFutureCommand_{}", "SENSITIVE_TAIL_".repeat(5));
    let mut dict = Dictionary::new();
    dict.insert("type".into(), Value::from(command_name.clone()));
    dict.insert("futureKey".into(), Value::from(1u64));
    let mut bytes = Vec::new();
    to_writer_binary(&mut bytes, &Value::Dictionary(dict)).unwrap();
    assert!(matches!(Command::deserialize(&bytes), Err(CommandError::UnknownCommand(_))));

    // Unknown RTSP method and header: frame still decodes as Unknown method.
    let mut wire = BytesMut::from("BREW /x RTSP/1.0\r\nCSeq: 1\r\nX-Unknown-Probe: 1\r\n\r\n");
    let frame = RtspFrameCodec::default()
        .decode(&mut wire)
        .unwrap()
        .expect("frame");
    let RtspFrame::Request(request) = frame else {
        panic!("expected request frame");
    };
    assert_eq!(request.method, RtspMethod::Unknown);

    // Unknown HTTP status code: frame decodes with Unknown(597).
    let mut wire = BytesMut::from("RTSP/1.0 597 Custom\r\nCSeq: 1\r\n\r\n");
    let frame = RtspFrameCodec::default()
        .decode(&mut wire)
        .unwrap()
        .expect("frame");
    let RtspFrame::Response(response) = frame else {
        panic!("expected response frame");
    };
    assert_eq!(response.status, catplay_carplay::rtsp_frame::HttpStatus::Unknown(597));

    // Unknown screen opcode: header still parses, opcode becomes Invalid.
    let mut header = [0u8; 128];
    header[4] = 0xfe;
    let parsed = ScreenFrameHeader::from_bytes(&header).expect("header");
    assert_eq!(parsed.opcode, ScreenOpCode::Invalid);

    // Unknown stream type in teardown: fails closed without panicking and is observed.
    let teardown = catplay_plist::from_xml_bytes::<TeardownPayload>(
        b"<dict><key>streams</key><array><dict><key>type</key><integer>250</integer></dict></array></dict>",
    );
    assert!(teardown.is_err());

    // Unknown audio stream type fails closed, while unknown format bits in a
    // valid entry are truncated as before and observed.
    let unknown_audio_type = catplay_plist::from_xml_bytes::<AudioFormatStruct>(
        b"<dict><key>type</key><integer>250</integer><key>audioInputFormats</key><integer>1</integer></dict>",
    );
    assert!(unknown_audio_type.is_err());
    let audio: AudioFormatStruct = catplay_plist::from_xml_bytes(
        b"<dict><key>type</key><integer>100</integer><key>audioInputFormats</key><integer>1</integer></dict>",
    )
    .unwrap();
    assert_eq!(audio.stream_type, StreamType::MainAudio);
    assert_eq!(audio.audio_input_formats, Some(catplay_carplay::msg::AudioFormat::empty()));

    // Unknown future primary input device recovers to Unknown instead of
    // failing the whole /info display dictionary.
    let display: catplay_carplay::msg::Display = catplay_plist::from_xml_bytes(
        b"<dict><key>widthPixels</key><integer>800</integer><key>heightPixels</key><integer>480</integer>          <key>widthPhysical</key><integer>240</integer><key>heightPhysical</key><integer>144</integer>          <key>uuid</key><string>display</string><key>primaryInputDevice</key><integer>99</integer></dict>",
    )
    .unwrap();
    assert_eq!(
        display.primary_input_device,
        Some(catplay_carplay::msg::PrimaryInputDevice::Unknown)
    );

    let snapshot = unknown_protocol::shared_snapshot();
    let json = snapshot.to_json().unwrap();
    assert!(!json.contains(&command_name), "full untrusted command names must not be stored");
    let expected = [
        ("airplay", "command", None),
        ("rtsp", "method", Some("BREW")),
        ("rtsp", "header", Some("X-Unknown-Probe")),
        ("rtsp", "status", Some("0x255")),
        ("airplay", "screen_opcode", Some("0xfe")),
        ("airplay", "stream_type", Some("0xfa")),
        ("airplay", "audio_format_bit", Some("0x0")),
        ("airplay", "primary_input_device", Some("0x63")),
        ("airplay", "plist_key", Some("futureKey")),
    ];
    for (channel, kind, key) in expected {
        assert!(
            snapshot.entries.iter().any(|entry| {
                entry.channel == channel && entry.kind == kind && key.is_none_or(|expected_key| entry.key == expected_key)
            }),
            "missing observation {channel}/{kind}/{key:?} in {snapshot:?}"
        );
    }
    assert!(snapshot.entries.iter().any(|entry| {
        entry.channel == "airplay"
            && entry.kind == "command"
            && entry.key.starts_with("unknownFutureCommand_")
            && entry.key.len() <= unknown_protocol::MAX_KEY_LEN
    }));
}
