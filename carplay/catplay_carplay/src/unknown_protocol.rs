//! Bounded, deduplicated observations of unknown protocol elements.
//!
//! Protocol decoders often have to stay forward compatible with newer iAP2 or
//! AirPlay peers. When an unrecognized message id, command name, feature bit or
//! enum value is encountered we record only a fixed channel, a fixed kind and a
//! short sanitized key (or a numeric id). Raw payload bytes, free-form strings,
//! identifiers and other unbounded/dynamic data are never stored by default.
//!
//! An explicit opt-in (`CATPLAY_CAPTURE_UNKNOWNS=1`) enables a separate bounded
//! raw capture store for diagnostics. Known sensitive protocol items are
//! redacted (length only); unknown items are captured fail-open up to
//! [`MAX_CAPTURE_BYTES`] per entry and [`MAX_CAPTURE_ENTRIES`] entries.
//!
//! The metadata table is capped at [`MAX_ENTRIES`] distinct keys; keys are
//! capped at [`MAX_KEY_LEN`] ASCII bytes. Counts saturate. Each distinct key is
//! logged at most once, and table overflow is logged at most once.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, OnceLock, PoisonError},
};

use serde::Serialize;

/// Schema version for the read-only snapshot exported to diagnostics/Web UI.
pub const SCHEMA_VERSION: u8 = 1;
/// Maximum number of distinct unknown protocol elements retained.
pub const MAX_ENTRIES: usize = 64;
/// Maximum length of a sanitized key, in ASCII bytes.
pub const MAX_KEY_LEN: usize = 48;

/// Schema version for optional opt-in raw capture snapshots.
pub const CAPTURE_SCHEMA_VERSION: u8 = 1;
/// Environment switch for opt-in raw unknown-protocol capture.
pub const CAPTURE_ENV: &str = "CATPLAY_CAPTURE_UNKNOWNS";
/// Maximum retained raw bytes per distinct captured unknown item.
pub const MAX_CAPTURE_BYTES: usize = 1024;
/// Maximum distinct captured unknown items retained while capture is enabled.
pub const MAX_CAPTURE_ENTRIES: usize = 64;

/// Known sensitive iAP2/CSM packet ids. Values are redacted (length only) even
/// when raw capture is enabled; unknown ids remain fail-open.
const SENSITIVE_CSM_IDS: &[u16] = &[
    0x00B0, // StartOOBBTPairing
    0x00B1, // OOBBTPairingAccessoryInformation
    0x00B2, // OOBBTPairingLinkKeyInformation
    0x00B3, // OOBBTPairingCompletionInformation
    0x00B4, // StopOOBBTPairing
    0x0B00, // StartBluetoothPairing
    0x0B01, // BluetoothPairingAccessoryInformation
    0x0B02, // BluetoothPairingStatus
    0x0B03, // StopBluetoothPairing
    0x1D01, // IdentificationInformation
    0x1D06, // IdentificationInformationUpdate
    0x4155, // CallStateUpdate
    0x4158, // CommunicationsUpdate
    0x415A, // InitiateCall
    0x415B, // AcceptCall
    0x415C, // EndCall
    0x4301, // CarPlayStartSession
    0x4E0C, // DeviceUUIDUpdate
    0x5001, // NowPlayingUpdate
    0x5201, // RouteGuidanceUpdate
    0x5202, // RouteGuidanceManeuverInformation
    0x5701, // WiFiInformation
    0x5703, // AccessoryWiFiConfigurationInformation
    0xAA00, // RequestAuthenticationCertificate
    0xAA01, // AuthenticationCertificate
    0xAA02, // RequestAuthenticationChallengeResponse
    0xAA03, // AuthenticationResponse
    0xAA04, // AuthenticationFailed
    0xAA05, // AuthenticationSucceeded
    0xAA06, // AccessoryAuthenticationSerialNumber
    0xB103, // AccessoryBluetoothLowEnergyPairingInformation
    0xB104, // DeviceBluetoothLowEnergyPairingData
    0xB105, // AccessoryBluetoothLowEnergyPairingData
    0xB106, // DeviceBluetoothLowEnergyPairingInformation
    0xFFFA, // StartLocationInformation
    0xFFFB, // LocationInformation
    0xFFFC, // StopLocationInformation
];

/// Sensitive key name tokens (matched case-insensitively on token boundaries).
const SENSITIVE_KEY_NAMES: &[&str] = &[
    "passphrase",
    "passcode",
    "password",
    "key",
    "keys",
    "ekey",
    "secret",
    "token",
    "auth",
    "authorization",
    "pin",
    "ssid",
    "serial",
    "vin",
    "phone",
    "uuid",
    "mac",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnknownProtocolEntry {
    /// Fixed layer/channel name, e.g. `airplay`, `rtsp`, `iap2`.
    pub channel: &'static str,
    /// Fixed element kind, e.g. `command`, `method`, `feature_bit`.
    pub kind: &'static str,
    /// Numeric id (`0x...`) or a short sanitized ASCII key.
    pub key: String,
    pub count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnknownProtocolSnapshot {
    pub schema_version: u8,
    pub entries: Vec<UnknownProtocolEntry>,
    /// Number of distinct keys observed after the table reached [`MAX_ENTRIES`].
    pub dropped_distinct: u64,
    /// Total observations, including repeats and dropped distinct keys.
    pub total_observations: u64,
}

impl UnknownProtocolSnapshot {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.dropped_distinct == 0
    }

    /// Stable JSON representation for diagnostics/Web UI export.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnknownProtocolCaptureEntry {
    pub channel: &'static str,
    pub kind: &'static str,
    pub key: String,
    pub count: u64,
    /// True when the item matched the known-sensitive denylist and no bytes were retained.
    pub redacted: bool,
    /// Original captured byte length (also populated for redacted entries).
    pub byte_len: usize,
    /// Bounded lowercase hex bytes; `None` for redacted entries or when no bytes were available.
    pub hex: Option<String>,
    /// True when this entry's raw bytes were truncated to [`MAX_CAPTURE_BYTES`].
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnknownProtocolCaptureSnapshot {
    pub schema_version: u8,
    pub enabled: bool,
    pub entries: Vec<UnknownProtocolCaptureEntry>,
    /// Sum of bytes not retained because of per-entry/per-table bounds.
    pub dropped_bytes: u64,
    /// Distinct capture entries dropped after [`MAX_CAPTURE_ENTRIES`] was reached.
    pub dropped_entries: u64,
    /// True if any capture entry was truncated or dropped.
    pub truncated: bool,
}

impl UnknownProtocolCaptureSnapshot {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.dropped_entries == 0
    }

    /// Stable JSON representation for diagnostics/Web UI export.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ObservationKeyValue {
    Numeric(u64),
    Text(String),
}

impl ObservationKeyValue {
    fn render(&self) -> String {
        match self {
            Self::Numeric(id) => format!("0x{id:x}"),
            Self::Text(text) => text.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ObservationKey {
    channel: &'static str,
    kind: &'static str,
    key: ObservationKeyValue,
}

#[derive(Clone)]
struct CaptureInput<'a> {
    bytes: &'a [u8],
    total_len: usize,
}

#[derive(Default)]
struct CaptureRecord {
    count: u64,
    redacted: bool,
    byte_len: usize,
    bytes: Vec<u8>,
    truncated: bool,
}

impl CaptureRecord {
    fn zeroize(&mut self) {
        self.bytes.fill(0);
        let _ = std::hint::black_box(&self.bytes);
        self.bytes.clear();
    }
}

#[derive(Default)]
struct State {
    entries: BTreeMap<ObservationKey, u64>,
    dropped_distinct: u64,
    total_observations: u64,
    overflow_logged: bool,
    capture_enabled: bool,
    captures: BTreeMap<ObservationKey, CaptureRecord>,
    dropped_capture_entries: u64,
    dropped_bytes: u64,
    capture_truncated: bool,
}

impl State {
    fn clear_capture(&mut self) {
        for record in self.captures.values_mut() {
            record.zeroize();
        }
        self.captures.clear();
        self.dropped_capture_entries = 0;
        self.dropped_bytes = 0;
        self.capture_truncated = false;
    }
}

/// A reusable collector. Production code uses the process-wide [`shared`]
/// instance; tests may instantiate an isolated collector.
#[derive(Default)]
pub struct UnknownProtocolObservations {
    state: Mutex<State>,
}

impl UnknownProtocolObservations {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a collector with raw unknown capture explicitly enabled/disabled.
    pub fn with_capture(capture_enabled: bool) -> Self {
        Self {
            state: Mutex::new(State {
                capture_enabled,
                ..Default::default()
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn capture_enabled(&self) -> bool {
        self.lock().capture_enabled
    }

    /// Toggle raw capture. Disabling drops and zeroizes any retained capture bytes.
    pub fn set_capture_enabled(&self, enabled: bool) {
        let mut state = self.lock();
        if state.capture_enabled != enabled {
            state.clear_capture();
            state.capture_enabled = enabled;
        }
    }

    fn observe_with(&self, key: ObservationKey, sensitive: bool, capture: Option<CaptureInput<'_>>) -> bool {
        let mut state = self.lock();
        state.total_observations = state.total_observations.saturating_add(1);

        if state.entries.contains_key(&key) {
            let count = if let Some(count) = state.entries.get_mut(&key) {
                *count = count.saturating_add(1);
                *count
            } else {
                1
            };
            if state.capture_enabled {
                record_capture(&mut state, &key, sensitive, capture, count);
            }
            return false;
        }

        if state.entries.len() >= MAX_ENTRIES {
            state.dropped_distinct = state.dropped_distinct.saturating_add(1);
            if state.capture_enabled {
                state.dropped_capture_entries = state.dropped_capture_entries.saturating_add(1);
                state.capture_truncated = true;
                if !sensitive
                    && let Some(capture) = capture
                {
                    let dropped = sat_u64(capture.total_len.max(capture.bytes.len()));
                    state.dropped_bytes = state.dropped_bytes.saturating_add(dropped);
                }
            }
            let report_overflow = !state.overflow_logged;
            if report_overflow {
                state.overflow_logged = true;
            }
            drop(state);
            if report_overflow {
                log::warn!(
                    "Unknown protocol observation table full ({} distinct keys); further distinct keys are counted but not stored",
                    MAX_ENTRIES
                );
            }
            return false;
        }

        let (channel, kind, log_key) = (key.channel, key.kind, key.key.render());
        if state.capture_enabled {
            record_capture(&mut state, &key, sensitive, capture, 1);
        }
        state.entries.insert(key, 1);
        drop(state);
        // Only called for a newly stored key, so one log line per distinct key.
        log::warn!("Unknown protocol element observed: channel={} kind={} key={}", channel, kind, log_key);
        true
    }

    /// Record a numeric protocol id (message id, status code, bit index, ...).
    pub fn observe_id(&self, channel: &'static str, kind: &'static str, id: u64) -> bool {
        self.observe_with(
            ObservationKey {
                channel,
                kind,
                key: ObservationKeyValue::Numeric(id),
            },
            is_sensitive_id(id),
            None,
        )
    }

    /// Record a numeric protocol id together with its bounded raw payload bytes.
    pub fn observe_id_with_bytes(&self, channel: &'static str, kind: &'static str, id: u64, bytes: &[u8]) -> bool {
        self.observe_with(
            ObservationKey {
                channel,
                kind,
                key: ObservationKeyValue::Numeric(id),
            },
            is_sensitive_id(id),
            Some(CaptureInput {
                bytes,
                total_len: bytes.len(),
            }),
        )
    }

    /// Record a short protocol key after sanitizing it to bounded ASCII.
    pub fn observe_key(&self, channel: &'static str, kind: &'static str, raw: &str) -> bool {
        self.observe_with(
            ObservationKey {
                channel,
                kind,
                key: ObservationKeyValue::Text(sanitize_key(raw)),
            },
            is_sensitive_key_text(raw),
            Some(CaptureInput {
                bytes: raw.as_bytes(),
                total_len: raw.len(),
            }),
        )
    }

    /// Record a short protocol key together with its bounded raw value bytes.
    pub fn observe_key_with_bytes(&self, channel: &'static str, kind: &'static str, raw: &str, bytes: &[u8]) -> bool {
        self.observe_with(
            ObservationKey {
                channel,
                kind,
                key: ObservationKeyValue::Text(sanitize_key(raw)),
            },
            is_sensitive_key_text(raw),
            Some(CaptureInput {
                bytes,
                total_len: bytes.len(),
            }),
        )
    }

    /// Internal variant allowing a bounded prefix to carry the full logical length.
    pub(crate) fn observe_key_with_capture(
        &self,
        channel: &'static str,
        kind: &'static str,
        raw: &str,
        bytes: &[u8],
        total_len: usize,
    ) -> bool {
        self.observe_with(
            ObservationKey {
                channel,
                kind,
                key: ObservationKeyValue::Text(sanitize_key(raw)),
            },
            is_sensitive_key_text(raw),
            Some(CaptureInput { bytes, total_len }),
        )
    }

    /// Capture key metadata/bytes while forcing the redacted state (for payloads
    /// whose own nested keys matched the sensitive denylist).
    pub(crate) fn observe_key_redacted_with_capture(
        &self,
        channel: &'static str,
        kind: &'static str,
        raw: &str,
        bytes: &[u8],
    ) -> bool {
        self.observe_with(
            ObservationKey {
                channel,
                kind,
                key: ObservationKeyValue::Text(sanitize_key(raw)),
            },
            true,
            Some(CaptureInput { bytes, total_len: bytes.len() }),
        )
    }

    /// Record each set bit in `unknown_bits` as a distinct numeric observation.
    pub fn observe_bits(&self, channel: &'static str, kind: &'static str, unknown_bits: u128) -> usize {
        let mut bits = unknown_bits;
        let mut added = 0;
        while bits != 0 {
            let bit = bits.trailing_zeros();
            if self.observe_id(channel, kind, u64::from(bit)) {
                added += 1;
            }
            bits &= bits - 1;
        }
        added
    }

    /// Read-only metadata snapshot for diagnostics/Web UI export.
    pub fn snapshot(&self) -> UnknownProtocolSnapshot {
        let state = self.lock();
        UnknownProtocolSnapshot {
            schema_version: SCHEMA_VERSION,
            entries: state
                .entries
                .iter()
                .map(|(key, &count)| UnknownProtocolEntry {
                    channel: key.channel,
                    kind: key.kind,
                    key: key.key.render(),
                    count,
                })
                .collect(),
            dropped_distinct: state.dropped_distinct,
            total_observations: state.total_observations,
        }
    }

    /// Read-only capture snapshot. Contains no raw bytes when capture is off or redacted.
    pub fn capture_snapshot(&self) -> UnknownProtocolCaptureSnapshot {
        let state = self.lock();
        UnknownProtocolCaptureSnapshot {
            schema_version: CAPTURE_SCHEMA_VERSION,
            enabled: state.capture_enabled,
            entries: if state.capture_enabled {
                state
                    .captures
                    .iter()
                    .map(|(key, record)| UnknownProtocolCaptureEntry {
                        channel: key.channel,
                        kind: key.kind,
                        key: key.key.render(),
                        count: record.count,
                        redacted: record.redacted,
                        byte_len: record.byte_len,
                        hex: (!record.redacted && !record.bytes.is_empty()).then(|| hex_encode(&record.bytes)),
                        truncated: record.truncated,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            dropped_bytes: state.dropped_bytes,
            dropped_entries: state.dropped_capture_entries,
            truncated: state.capture_truncated,
        }
    }

    /// Discard all observations and capture bytes, including counters and latches.
    pub fn clear(&self) {
        let mut state = self.lock();
        let capture_enabled = state.capture_enabled;
        state.clear_capture();
        *state = State {
            capture_enabled,
            ..Default::default()
        };
    }
}

fn record_capture(
    state: &mut State,
    key: &ObservationKey,
    sensitive: bool,
    capture: Option<CaptureInput<'_>>,
    observed_count: u64,
) {
    if let Some(record) = state.captures.get_mut(key) {
        record.count = record.count.saturating_add(1).max(observed_count);
        if record.redacted {
            if record.byte_len == 0
                && let Some(capture) = capture
            {
                record.byte_len = capture.total_len.max(capture.bytes.len());
            }
            return;
        }
        if record.byte_len == 0 && record.bytes.is_empty() {
            if let Some(capture) = capture {
                fill_capture_record(record, capture, &mut state.dropped_bytes, &mut state.capture_truncated);
            } else if let ObservationKeyValue::Numeric(id) = key.key {
                let (buffer, len) = format_numeric_id(id);
                fill_capture_record(
                    record,
                    CaptureInput {
                        bytes: &buffer[..len],
                        total_len: len,
                    },
                    &mut state.dropped_bytes,
                    &mut state.capture_truncated,
                );
            }
        }
        return;
    }

    if state.captures.len() >= MAX_CAPTURE_ENTRIES {
        state.dropped_capture_entries = state.dropped_capture_entries.saturating_add(1);
        state.capture_truncated = true;
        if !sensitive
            && let Some(capture) = capture
        {
            let dropped = sat_u64(capture.total_len.max(capture.bytes.len()));
            state.dropped_bytes = state.dropped_bytes.saturating_add(dropped);
        }
        return;
    }

    let mut record = CaptureRecord {
        count: observed_count,
        redacted: sensitive,
        ..Default::default()
    };
    if sensitive {
        record.byte_len = capture.map(|c| c.total_len.max(c.bytes.len())).unwrap_or(0);
    } else if let Some(capture) = capture {
        fill_capture_record(&mut record, capture, &mut state.dropped_bytes, &mut state.capture_truncated);
    } else if let ObservationKeyValue::Numeric(id) = key.key {
        let (buffer, len) = format_numeric_id(id);
        fill_capture_record(
            &mut record,
            CaptureInput {
                bytes: &buffer[..len],
                total_len: len,
            },
            &mut state.dropped_bytes,
            &mut state.capture_truncated,
        );
    }
    state.captures.insert(key.clone(), record);
}

fn fill_capture_record(record: &mut CaptureRecord, capture: CaptureInput<'_>, dropped_bytes: &mut u64, truncated: &mut bool) {
    let total_len = capture.total_len.max(capture.bytes.len());
    if record.redacted {
        record.byte_len = total_len;
        return;
    }
    let keep_len = capture.bytes.len().min(MAX_CAPTURE_BYTES);
    let dropped = total_len.saturating_sub(keep_len);
    record.byte_len = total_len;
    record.bytes.clear();
    record.bytes.extend_from_slice(&capture.bytes[..keep_len]);
    record.truncated = dropped > 0;
    if dropped > 0 {
        *dropped_bytes = dropped_bytes.saturating_add(sat_u64(dropped));
        *truncated = true;
    }
}

fn sat_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn format_numeric_id(id: u64) -> ([u8; 18], usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buffer = [0u8; 18];
    buffer[0] = b'0';
    buffer[1] = b'x';
    let mut pos = 2;
    let mut started = false;
    for shift in (0..16).rev() {
        let digit = ((id >> (shift * 4)) & 0xF) as usize;
        if digit != 0 || started || shift == 0 {
            buffer[pos] = HEX[digit];
            pos += 1;
            started = true;
        }
    }
    (buffer, pos)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0F)] as char);
    }
    out
}

fn is_sensitive_id(id: u64) -> bool {
    u16::try_from(id).is_ok_and(|id| SENSITIVE_CSM_IDS.contains(&id))
}

fn is_sensitive_key_text(raw: &str) -> bool {
    if parse_hex_or_decimal_id(raw).is_some_and(is_sensitive_id) {
        return true;
    }
    !sensitive_tokens(raw).is_empty()
}

fn parse_hex_or_decimal_id(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        raw.parse::<u64>().ok()
    }
}

fn sensitive_tokens(raw: &str) -> Vec<&'static str> {
    let mut matches = Vec::new();
    let mut token = String::new();
    let flush = |token: &mut String, matches: &mut Vec<&'static str>| {
        if token.is_empty() {
            return;
        }
        if let Some(name) = SENSITIVE_KEY_NAMES
            .iter()
            .find(|name| token.eq_ignore_ascii_case(name))
        {
            matches.push(*name);
        }
        token.clear();
    };
    let chars: Vec<char> = raw.chars().collect();
    for (index, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            flush(&mut token, &mut matches);
            continue;
        }
        let previous = index.checked_sub(1).and_then(|index| chars.get(index)).copied();
        let next = chars.get(index + 1).copied();
        let boundary = !token.is_empty()
            && ch.is_ascii_uppercase()
            && (previous.is_some_and(|previous| previous.is_ascii_lowercase() || previous.is_ascii_digit())
                || (previous.is_some_and(|previous| previous.is_ascii_uppercase())
                    && next.is_some_and(|next| next.is_ascii_lowercase())));
        if boundary {
            flush(&mut token, &mut matches);
        }
        token.push(ch.to_ascii_lowercase());
    }
    flush(&mut token, &mut matches);
    matches
}

/// Sanitize an untrusted protocol token into a bounded ASCII key.
///
/// Non-ASCII and control characters are scrubbed to `_`; only ASCII
/// alphanumerics, `_`, `-` and `.` are retained. The result is always between
/// 1 and [`MAX_KEY_LEN`] bytes long.
fn sanitize_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_KEY_LEN));
    for ch in raw.chars() {
        if out.len() >= MAX_KEY_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

struct BoundedCapture {
    bytes: Vec<u8>,
    total_len: usize,
}

impl BoundedCapture {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            total_len: 0,
        }
    }

    fn append(&mut self, data: &[u8]) {
        self.total_len = self.total_len.saturating_add(data.len());
        let room = MAX_CAPTURE_BYTES.saturating_sub(self.bytes.len());
        if room > 0 {
            let take = data.len().min(room);
            self.bytes.extend_from_slice(&data[..take]);
        }
    }
}

fn capture_plist_value(input: catplay_plist::Input<'_>) -> (Vec<u8>, usize) {
    let mut writer = BoundedCapture::new();
    match input.decode::<catplay_plist::Value>() {
        Ok(value) => write_plist_value(&value, &mut writer, 0),
        Err(_) => {}
    }
    (writer.bytes, writer.total_len)
}

fn write_plist_value(value: &catplay_plist::Value, out: &mut BoundedCapture, depth: u8) {
    if depth > 8 {
        out.append(b"...");
        return;
    }
    match value {
        catplay_plist::Value::String(text) => out.append(text.as_bytes()),
        catplay_plist::Value::Data(data) => out.append(data),
        catplay_plist::Value::Boolean(value) => out.append(if *value { b"true" } else { b"false" }),
        catplay_plist::Value::Integer(value) => out.append(value.to_string().as_bytes()),
        catplay_plist::Value::Real(value) => out.append(value.to_string().as_bytes()),
        catplay_plist::Value::Date(value) => out.append(value.to_xml_format().as_bytes()),
        catplay_plist::Value::Uid(value) => out.append(value.get().to_string().as_bytes()),
        catplay_plist::Value::Array(items) => {
            out.append(b"[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.append(b",");
                }
                write_plist_value(item, out, depth.saturating_add(1));
            }
            out.append(b"]");
        }
        catplay_plist::Value::Dictionary(map) => {
            out.append(b"{");
            for (index, (key, value)) in map.iter().enumerate() {
                if index > 0 {
                    out.append(b",");
                }
                out.append(key.as_bytes());
                out.append(b":");
                if is_sensitive_key_text(key) {
                    out.append(b"<redacted>");
                } else {
                    write_plist_value(value, out, depth.saturating_add(1));
                }
            }
            out.append(b"}");
        }
        _ => out.append(b"<value>"),
    }
}

/// Recursively check whether any plist dictionary key in this input matches the
/// known-sensitive denylist. Used before capturing opaque unknown command bytes.
pub(crate) fn plist_input_contains_sensitive_key(root: catplay_plist::Input<'_>) -> bool {
    match root.decode::<catplay_plist::Value>() {
        Ok(value) => plist_value_contains_sensitive_key(&value, 0),
        // Fail closed: a payload that cannot be inspected must not be captured.
        Err(_) => true,
    }
}

fn plist_value_contains_sensitive_key(value: &catplay_plist::Value, depth: u8) -> bool {
    if depth > 8 {
        // Fail closed: keys below this depth are not inspected.
        return true;
    }
    match value {
        catplay_plist::Value::Dictionary(map) => map.iter().any(|(key, value)| {
            is_sensitive_key_text(key) || plist_value_contains_sensitive_key(value, depth.saturating_add(1))
        }),
        catplay_plist::Value::Array(items) => items
            .iter()
            .any(|item| plist_value_contains_sensitive_key(item, depth.saturating_add(1))),
        _ => false,
    }
}

/// Observe unknown top-level plist keys in a message payload. Keys (not values)
/// are sanitized and bounded; parse failures and non-dictionary roots are ignored.
pub(crate) fn observe_unknown_plist_keys(payload: &[u8], known: &[&str]) {
    let Ok(doc) = catplay_plist::Parsed::parse(payload) else {
        return;
    };
    observe_unknown_plist_keys_input(doc.root(), known);
}

/// Same as [`observe_unknown_plist_keys`] for an already parsed root input.
pub(crate) fn observe_unknown_plist_keys_input(root: catplay_plist::Input<'_>, known: &[&str]) {
    observe_unknown_plist_keys_with(shared(), root, known);
}

fn observe_unknown_plist_keys_with(
    observations: &UnknownProtocolObservations,
    root: catplay_plist::Input<'_>,
    known: &[&str],
) {
    let capture_enabled = observations.capture_enabled();
    let _ = root.entries(|key, value| {
        if !known.contains(&key) {
            if capture_enabled {
                let (bytes, total_len) = capture_plist_value(value);
                observations.observe_key_with_capture("airplay", "plist_key", key, &bytes, total_len);
            } else {
                observations.observe_key("airplay", "plist_key", key);
            }
        }
        Ok(())
    });
}

static SHARED: OnceLock<UnknownProtocolObservations> = OnceLock::new();

/// Process-wide collector shared by AirPlay, RTSP and iAP2 paths.
pub fn shared() -> &'static UnknownProtocolObservations {
    SHARED.get_or_init(|| UnknownProtocolObservations::with_capture(capture_enabled_from_env()))
}

/// Read the explicit opt-in environment switch (`CATPLAY_CAPTURE_UNKNOWNS=1`).
pub fn capture_enabled_from_env() -> bool {
    std::env::var(CAPTURE_ENV).ok().as_deref() == Some("1")
}

/// Whether the process-wide collector has raw capture enabled.
pub fn capture_enabled() -> bool {
    shared().capture_enabled()
}

/// Record a numeric protocol id on the shared collector.
pub fn record_id(channel: &'static str, kind: &'static str, id: u64) -> bool {
    shared().observe_id(channel, kind, id)
}

/// Record a numeric protocol id with raw bytes on the shared collector.
pub fn record_id_with_bytes(channel: &'static str, kind: &'static str, id: u64, bytes: &[u8]) -> bool {
    shared().observe_id_with_bytes(channel, kind, id, bytes)
}

/// Record a sanitized short key on the shared collector.
pub fn record_key(channel: &'static str, kind: &'static str, raw: &str) -> bool {
    shared().observe_key(channel, kind, raw)
}

/// Record a sanitized short key together with bounded raw value bytes.
pub fn record_key_with_bytes(channel: &'static str, kind: &'static str, raw: &str, bytes: &[u8]) -> bool {
    shared().observe_key_with_bytes(channel, kind, raw, bytes)
}

/// Record a key with raw value bytes, used by protocol decode call sites.
pub(crate) fn record_key_with_capture(
    channel: &'static str,
    kind: &'static str,
    raw: &str,
    bytes: &[u8],
    total_len: usize,
) -> bool {
    shared().observe_key_with_capture(channel, kind, raw, bytes, total_len)
}

/// Record a key whose payload matched the sensitive denylist as length-only/redacted.
pub(crate) fn record_key_redacted_with_bytes(
    channel: &'static str,
    kind: &'static str,
    raw: &str,
    bytes: &[u8],
) -> bool {
    shared().observe_key_redacted_with_capture(channel, kind, raw, bytes)
}

/// Record unknown bit positions on the shared collector.
pub fn record_bits(channel: &'static str, kind: &'static str, unknown_bits: u128) -> usize {
    shared().observe_bits(channel, kind, unknown_bits)
}

/// Read-only snapshot of the process-wide observations. Serialize it directly
/// (or via [`UnknownProtocolSnapshot::to_json`]) for diagnostics/Web UI export.
pub fn shared_snapshot() -> UnknownProtocolSnapshot {
    shared().snapshot()
}

/// Read-only snapshot of optional raw capture data from the process-wide collector.
pub fn capture_snapshot() -> UnknownProtocolCaptureSnapshot {
    shared().capture_snapshot()
}

/// Alias for [`capture_snapshot`] matching the shared snapshot naming.
pub fn shared_capture_snapshot() -> UnknownProtocolCaptureSnapshot {
    shared().capture_snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_repeated_keys_and_saturates_count() {
        let observations = UnknownProtocolObservations::new();
        assert!(observations.observe_key("airplay", "command", "newCommand"));
        assert!(!observations.observe_key("airplay", "command", "newCommand"));
        let snapshot = observations.snapshot();
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].count, 2);
        assert_eq!(snapshot.total_observations, 2);
        assert_eq!(snapshot.dropped_distinct, 0);

        observations.observe_id("iap2", "message_id", 0x1234);
        observations.observe_id("iap2", "message_id", 0x1234);
        let snapshot = observations.snapshot();
        assert_eq!(snapshot.entries.len(), 2);
        assert_eq!(snapshot.entries[1].key, "0x1234");
        assert_eq!(snapshot.entries[1].count, 2);
        assert_eq!(snapshot.total_observations, 4);
    }

    #[test]
    fn enforces_distinct_entry_cap_and_counts_overflow() {
        let observations = UnknownProtocolObservations::new();
        for i in 0..(MAX_ENTRIES + 11) {
            observations.observe_id("airplay", "command_id", i as u64);
        }
        let snapshot = observations.snapshot();
        assert_eq!(snapshot.entries.len(), MAX_ENTRIES);
        assert_eq!(snapshot.dropped_distinct, 11);
        assert_eq!(snapshot.total_observations, (MAX_ENTRIES + 11) as u64);

        // Re-observing an existing key still increments its count.
        observations.observe_id("airplay", "command_id", 0);
        let after = observations.snapshot();
        assert_eq!(after.entries.len(), MAX_ENTRIES);
        assert_eq!(after.entries[0].count, 2);
        assert_eq!(after.dropped_distinct, 11);

        // New distinct keys stay in the single dropped counter.
        observations.observe_id("airplay", "command_id", 9999);
        observations.observe_id("airplay", "command_id", 10000);
        let after = observations.snapshot();
        assert_eq!(after.entries.len(), MAX_ENTRIES);
        assert_eq!(after.dropped_distinct, 13);
        assert_eq!(after.total_observations, (MAX_ENTRIES + 14) as u64);
    }

    #[test]
    fn sanitizes_non_ascii_control_chars_and_truncates_keys() {
        let observations = UnknownProtocolObservations::new();
        observations.observe_key("rtsp", "method", "CAFÉ\r\n\u{0000}SETUP");
        observations.observe_key("rtsp", "header", &"X".repeat(200));
        let snapshot = observations.snapshot();
        let key0 = &snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == "method")
            .unwrap()
            .key;
        assert_eq!(key0, "CAF____SETUP");
        assert!(key0.is_ascii());
        assert!(!key0.chars().any(char::is_control));
        let key1 = &snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == "header")
            .unwrap()
            .key;
        assert_eq!(key1.len(), MAX_KEY_LEN);
        assert_eq!(key1, &"X".repeat(MAX_KEY_LEN));
        assert_eq!(sanitize_key(""), "_");
        assert_eq!(sanitize_key("é"), "_");
        assert_eq!(sanitize_key("a b"), "a_b");
    }

    #[test]
    fn snapshot_contains_only_bounded_metadata_and_no_payload() {
        let observations = UnknownProtocolObservations::new();
        let secret_suffix = "SENSITIVE_PAYLOAD_SHOULD_NOT_APPEAR";
        let raw = format!("unknownCommand_{secret_suffix}");
        observations.observe_key("airplay", "command", &raw);
        let snapshot = observations.snapshot();
        let json = snapshot.to_json().unwrap();
        assert!(!json.contains(secret_suffix));
        assert!(json.len() < 2048);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let entry = value["entries"][0].as_object().unwrap();
        let mut keys: Vec<&str> = entry.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["channel", "count", "key", "kind"]);
        assert_eq!(value["schema_version"], SCHEMA_VERSION);
        assert_eq!(value["total_observations"], 1);
        assert_eq!(value["dropped_distinct"], 0);
    }

    #[test]
    fn bits_are_recorded_as_numeric_ids() {
        let observations = UnknownProtocolObservations::new();
        assert_eq!(observations.observe_bits("airplay", "feature_bit", (1 << 3) | (1 << 40)), 2);
        let snapshot = observations.snapshot();
        assert_eq!(snapshot.entries.len(), 2);
        let keys: Vec<&str> = snapshot
            .entries
            .iter()
            .map(|entry| entry.key.as_str())
            .collect();
        assert!(keys.contains(&"0x3"));
        assert!(keys.contains(&"0x28"));
    }

    #[test]
    fn capture_default_off_retains_and_emits_zero_bytes() {
        let observations = UnknownProtocolObservations::new();
        assert!(!observations.capture_enabled());
        observations.observe_id_with_bytes("iap2", "message_id", 0x1234, b"secret-payload");
        observations.observe_key_with_bytes("airplay", "plist_key", "mysteryField", b"secret-value");
        let snapshot = observations.capture_snapshot();
        assert!(!snapshot.enabled);
        assert!(snapshot.entries.is_empty());
        assert_eq!(snapshot.dropped_bytes, 0);
        assert_eq!(snapshot.dropped_entries, 0);
        assert!(!snapshot.truncated);
        assert!(snapshot.is_empty());
        let json = snapshot.to_json().unwrap();
        assert!(!json.contains("secret-payload"));
        assert!(!json.contains(&hex_encode(b"secret-value")));
        assert!(!json.contains(&hex_encode(b"secret-payload")));
        // Metadata still works as before.
        assert_eq!(observations.snapshot().entries.len(), 2);
    }

    #[test]
    fn capture_opt_in_emits_hex_for_unknown_csm_and_plist_values() {
        let observations = UnknownProtocolObservations::with_capture(true);
        observations.observe_id_with_bytes("iap2", "message_id", 0x1234, &[0xDE, 0xAD, 0xBE, 0xEF]);
        observations.observe_key_with_capture("airplay", "plist_key", "mysteryField", b"value-bytes", 11);
        let snapshot = observations.capture_snapshot();
        assert!(snapshot.enabled);
        assert_eq!(snapshot.entries.len(), 2);
        let csm = snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == "message_id")
            .unwrap();
        assert!(!csm.redacted);
        assert_eq!(csm.byte_len, 4);
        assert_eq!(csm.hex.as_deref(), Some("deadbeef"));
        let plist = snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == "plist_key")
            .unwrap();
        assert!(!plist.redacted);
        assert_eq!(plist.byte_len, 11);
        assert_eq!(plist.hex.as_deref(), Some(&hex_encode(b"value-bytes")[..]));
        // Unknown observations recorded without explicit bytes still get numeric capture.
        observations.observe_id("airplay", "screen_opcode", 0x42);
        let snapshot = observations.capture_snapshot();
        let opcode = snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == "screen_opcode")
            .unwrap();
        assert_eq!(opcode.hex.as_deref(), Some(&hex_encode(b"0x42")[..]));
    }

    #[test]
    fn capture_redacts_known_sensitive_ids_and_keys() {
        let observations = UnknownProtocolObservations::with_capture(true);
        let sensitive_id_payload = b"wifi-password-secret";
        observations.observe_id_with_bytes("iap2", "message_id", 0x5703, sensitive_id_payload);
        observations.observe_id_with_bytes("iap2", "message_id", 0x5001, b"now-playing-private");
        observations.observe_key_with_bytes("airplay", "plist_key", "passphrase", b"hunter2-secret");
        observations.observe_key_with_bytes("airplay", "plist_key", "serialNumber", b"SERIAL12345");
        observations.observe_key_with_bytes("airplay", "plist_key", "deviceUUID", b"uuid-secret");
        observations.observe_key_with_bytes("airplay", "plist_key", "unknownFutureField", b"fail-open-value");
        let snapshot = observations.capture_snapshot();
        let json = snapshot.to_json().unwrap();
        for secret in [
            "wifi-password-secret",
            "now-playing-private",
            "hunter2-secret",
            "SERIAL12345",
            "uuid-secret",
        ] {
            assert!(!json.contains(secret), "leaked {secret}");
            assert!(!json.contains(&hex_encode(secret.as_bytes())), "leaked hex for {secret}");
        }
        for key in ["0x5703", "0x5001", "passphrase", "serialNumber", "deviceUUID"] {
            let entry = snapshot.entries.iter().find(|entry| entry.key == key).unwrap();
            assert!(entry.redacted, "{key} should be redacted");
            assert!(entry.hex.is_none());
        }
        let wifi = snapshot.entries.iter().find(|entry| entry.key == "0x5703").unwrap();
        assert_eq!(wifi.byte_len, sensitive_id_payload.len());
        let passphrase = snapshot
            .entries
            .iter()
            .find(|entry| entry.key == "passphrase")
            .unwrap();
        assert_eq!(passphrase.byte_len, b"hunter2-secret".len());
        let unknown = snapshot
            .entries
            .iter()
            .find(|entry| entry.key == "unknownFutureField")
            .unwrap();
        assert!(!unknown.redacted);
        assert_eq!(unknown.hex.as_deref(), Some(&hex_encode(b"fail-open-value")[..]));
    }

    #[test]
    fn capture_truncates_per_entry_and_caps_total_entries() {
        let observations = UnknownProtocolObservations::with_capture(true);
        let oversized = vec![0xAB; MAX_CAPTURE_BYTES + 25];
        observations.observe_id_with_bytes("iap2", "message_id", 0x1234, &oversized);
        let snapshot = observations.capture_snapshot();
        let entry = snapshot
            .entries
            .iter()
            .find(|entry| entry.key == "0x1234")
            .unwrap();
        assert!(entry.truncated);
        assert_eq!(entry.byte_len, oversized.len());
        assert_eq!(entry.hex.as_ref().unwrap().len(), MAX_CAPTURE_BYTES * 2);
        assert_eq!(snapshot.dropped_bytes, 25);
        assert!(snapshot.truncated);

        for i in 1..(MAX_CAPTURE_ENTRIES + 6) {
            observations.observe_id_with_bytes("iap2", "message_id", 0x2000 + i as u64, &[i as u8; 4]);
        }
        let snapshot = observations.capture_snapshot();
        assert_eq!(snapshot.entries.len(), MAX_CAPTURE_ENTRIES);
        assert!(snapshot.dropped_entries > 0);
        assert!(snapshot.dropped_bytes >= 25);
        assert!(snapshot.truncated);
    }

    #[test]
    fn capture_opt_in_plist_values_are_hex_and_sensitive_keys_redacted() {
        let observations = UnknownProtocolObservations::with_capture(true);
        let payload = b"<dict><key>mysteryField</key><string>capture-me</string>\
            <key>passphrase</key><string>hidden-secret</string></dict>";
        let parsed = catplay_plist::Parsed::parse(payload).unwrap();
        observe_unknown_plist_keys_with(&observations, parsed.root(), &[]);
        let snapshot = observations.capture_snapshot();
        let mystery = snapshot
            .entries
            .iter()
            .find(|entry| entry.key == "mysteryField")
            .unwrap();
        assert!(!mystery.redacted);
        assert_eq!(mystery.hex.as_deref(), Some(&hex_encode(b"capture-me")[..]));
        assert_eq!(mystery.byte_len, b"capture-me".len());
        let passphrase = snapshot
            .entries
            .iter()
            .find(|entry| entry.key == "passphrase")
            .unwrap();
        assert!(passphrase.redacted);
        assert!(passphrase.hex.is_none());
        assert_eq!(passphrase.byte_len, b"hidden-secret".len());
        let json = snapshot.to_json().unwrap();
        assert!(!json.contains("hidden-secret"));
        assert!(!json.contains(&hex_encode(b"hidden-secret")));
    }

    #[test]
    fn sensitive_key_tokens_are_bounded_and_do_not_match_unrelated_words() {
        assert!(is_sensitive_key_text("passphrase"));
        assert!(is_sensitive_key_text("deviceUUID"));
        assert!(is_sensitive_key_text("wifi_ssid"));
        assert!(is_sensitive_key_text("authToken"));
        assert!(is_sensitive_key_text("serialNumber"));
        assert!(!is_sensitive_key_text("unknownFutureField"));
        assert!(!is_sensitive_key_text("monkey"));
    }

    #[test]
    fn sensitive_key_token_gaps_are_covered() {
        for name in [
            "Proxy-Authorization",
            "MACAddress",
            "APIKey",
            "PINCode",
            "SSIDName",
            "passcode",
            "keys",
            "ekey",
        ] {
            assert!(is_sensitive_key_text(name), "{name} must be treated as sensitive");
        }
        assert!(!is_sensitive_key_text("unknownFutureField"));
    }

    #[test]
    fn detects_nested_sensitive_plist_keys_for_redaction() {
        let sensitive = b"<dict><key>outer</key><dict><key>passphrase</key><string>hidden-secret</string></dict></dict>";
        let parsed = catplay_plist::Parsed::parse(sensitive).unwrap();
        assert!(plist_input_contains_sensitive_key(parsed.root()));

        let nested_array = b"<dict><key>items</key><array><dict><key>APIKey</key><string>x</string></dict></array></dict>";
        let parsed = catplay_plist::Parsed::parse(nested_array).unwrap();
        assert!(plist_input_contains_sensitive_key(parsed.root()));

        let safe = b"<dict><key>outer</key><dict><key>mysteryField</key><string>visible</string></dict></dict>";
        let parsed = catplay_plist::Parsed::parse(safe).unwrap();
        assert!(!plist_input_contains_sensitive_key(parsed.root()));
    }

    #[test]
    fn uninspectably_deep_plist_is_treated_as_sensitive() {
        let deep = format!("{}<string>x</string>{}", "<dict><key>a</key>".repeat(10), "</dict>".repeat(10));
        let parsed = catplay_plist::Parsed::parse(deep.as_bytes()).unwrap();
        assert!(plist_input_contains_sensitive_key(parsed.root()));
    }

    #[test]
    fn clear_resets_state_under_one_lock() {
        let observations = UnknownProtocolObservations::with_capture(true);
        observations.observe_id_with_bytes("iap2", "message_id", 0x1234, b"secret-bytes");
        observations.clear();
        let snapshot = observations.capture_snapshot();
        assert!(snapshot.enabled);
        assert!(snapshot.entries.is_empty());
        assert!(snapshot.is_empty());
        assert_eq!(snapshot.dropped_bytes, 0);
        assert_eq!(snapshot.dropped_entries, 0);
        assert!(!snapshot.truncated);
    }

    #[test]
    fn capture_record_zeroize_clears_retained_bytes() {
        let mut record = CaptureRecord {
            count: 1,
            redacted: false,
            byte_len: 12,
            bytes: b"secret-bytes".to_vec(),
            truncated: false,
        };
        let ptr = record.bytes.as_ptr();
        let len = record.bytes.len();
        record.zeroize();
        assert!(record.bytes.is_empty());
        // clear() keeps the allocation alive until the record is dropped.
        let old = unsafe { std::slice::from_raw_parts(ptr, len) };
        assert!(old.iter().all(|&byte| byte == 0), "captured bytes must be zeroized");
    }

    #[cfg(target_pointer_width = "32")]
    #[test]
    fn snapshot_types_work_on_32_bit_targets() {
        let observations = UnknownProtocolObservations::new();
        observations.observe_id("iap2", "message_id", u64::from(u32::MAX));
        assert_eq!(observations.snapshot().entries.len(), 1);
    }

    #[test]
    fn implementation_avoids_64_bit_atomic_counters() {
        // MIPS32/openwrt builds cannot rely on 64-bit atomics; the collector
        // uses a Mutex around saturating u64 counters instead.
        const SOURCE: &str = include_str!("unknown_protocol.rs");
        assert!(!SOURCE.contains(concat!("Atomic", "U64")));
        assert!(!SOURCE.contains(concat!("fetch", "_add")));
    }
}
