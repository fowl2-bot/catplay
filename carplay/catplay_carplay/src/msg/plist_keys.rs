//! Known plist keys for the AirPlay messages whose unknown keys we observe.

pub(crate) const COMMAND_ROOT_KEYS: &[&str] = &["type", "params", "hidReport", "timestamp", "uuid"];

pub(crate) const COMMAND_DUCK_AUDIO_KEYS: &[&str] = &["durationMs", "volume"];
pub(crate) const COMMAND_DISABLE_BLUETOOTH_KEYS: &[&str] = &["deviceID"];
pub(crate) const COMMAND_CHANGE_MODES_KEYS: &[&str] = &["appStates", "resources", "reasonStr", "initialPermanentEntity"];
pub(crate) const COMMAND_MODES_CHANGED_KEYS: &[&str] = &["appStates", "resources", "reasonStr"];
pub(crate) const COMMAND_FORCE_KEY_FRAME_KEYS: &[&str] = &["uuid"];
pub(crate) const COMMAND_HID_SET_INPUT_MODE_KEYS: &[&str] = &["hidInputMode", "uuid"];
pub(crate) const COMMAND_REQUEST_SIRI_KEYS: &[&str] = &["siriAction"];
pub(crate) const COMMAND_REQUEST_UI_KEYS: &[&str] = &["url"];
pub(crate) const COMMAND_SET_NIGHT_MODE_KEYS: &[&str] = &["nightMode"];
pub(crate) const COMMAND_SET_LIMITED_UI_KEYS: &[&str] = &["limitedUI"];
pub(crate) const COMMAND_CHANGE_MAP_ZOOM_LEVEL_KEYS: &[&str] = &["zoomDirection", "uuid"];
pub(crate) const COMMAND_SHOW_UI_KEYS: &[&str] = &["uuid", "url"];
pub(crate) const COMMAND_SUGGEST_UI_KEYS: &[&str] = &["urls"];
pub(crate) const COMMAND_UPDATE_VIEW_AREA_KEYS: &[&str] = &["uuid", "viewAreaIndex", "animationDurationMillis", "adjacentViewAreas"];
pub(crate) const COMMAND_REQUEST_VIEW_AREA_KEYS: &[&str] = &["uuid", "viewAreaIndex"];
pub(crate) const COMMAND_IAP_SEND_MESSAGE_KEYS: &[&str] = &["data"];

pub(crate) const INITIAL_SETUP_KEYS: &[&str] = &[
    "deviceID",
    "macAddress",
    "model",
    "name",
    "osBuildVersion",
    "sessionUUID",
    "sourceVersion",
    "streams",
    "statsCollectionEnabled",
    "timingPort",
    "osVersion",
    "osName",
    "sessionCorrelationUUID",
    "updateSessionRequest",
    "keepAliveLowPower",
    "features",
    "et",
    "ekey",
    "eiv",
    "timingProtocol",
    "isScreenMirroringSession",
];

pub(crate) const SETUP_KEYS: &[&str] = &["streams"];
pub(crate) const TEARDOWN_KEYS: &[&str] = &["streams"];
pub(crate) const STREAM_FEEDBACK_KEYS: &[&str] = &["sr", "type", "streamConnectionID", "sampleTime", "timestamp", "timestampRawNs"];
pub(crate) const INFO_KEYS: &[&str] = &["qualifier", "altScreenURLs"];

pub(crate) const INFO_RESPONSE_KEYS: &[&str] = &[
    "audioFormats",
    "audioLatencies",
    "bluetoothIDs",
    "deviceID",
    "displays",
    "extendedFeatures",
    "features",
    "firmwareRevision",
    "hardwareRevision",
    "hidDevices",
    "hidLanguages",
    "keepAliveLowPower",
    "keepAliveSendStatsAsBody",
    "limitedUIElements",
    "limitedUI",
    "manufacturer",
    "model",
    "modes",
    "name",
    "nightMode",
    "oemIcon",
    "oemIcons",
    "oemIconLabel",
    "oemIconVisible",
    "OSInfo",
    "protocolVersion",
    "rightHandDrive",
    "sourceVersion",
    "statusFlags",
    "hevcInfo",
    "videoPlaybackInfo",
];
