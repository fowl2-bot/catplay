//! Bounded, deduplicated, privacy-safe observations of unknown protocol elements.
//!
//! Protocol decoders often have to stay forward compatible with newer iAP2 or
//! AirPlay peers. When an unrecognized message id, command name, feature bit or
//! enum value is encountered we record only a fixed channel, a fixed kind and a
//! short sanitized key (or a numeric id). Raw payload bytes, free-form strings,
//! identifiers and other unbounded/dynamic data are never stored.
//!
//! The table is capped at [`MAX_ENTRIES`] distinct keys; keys are capped at
//! [`MAX_KEY_LEN`] ASCII bytes. Counts saturate. Each distinct key is logged at
//! most once, and table overflow is logged at most once.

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

#[derive(Default)]
struct State {
    entries: BTreeMap<ObservationKey, u64>,
    dropped_distinct: u64,
    total_observations: u64,
    overflow_logged: bool,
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

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn observe(&self, key: ObservationKey) -> bool {
        let mut state = self.lock();
        if let Some(count) = state.entries.get_mut(&key) {
            *count = count.saturating_add(1);
            state.total_observations = state.total_observations.saturating_add(1);
            return false;
        }
        if state.entries.len() < MAX_ENTRIES {
            let log = (key.channel, key.kind, key.key.render());
            state.entries.insert(key, 1);
            state.total_observations = state.total_observations.saturating_add(1);
            drop(state);
            // Only called for a newly stored key, so one log line per distinct key.
            log::warn!("Unknown protocol element observed: channel={} kind={} key={}", log.0, log.1, log.2);
            return true;
        }
        state.dropped_distinct = state.dropped_distinct.saturating_add(1);
        state.total_observations = state.total_observations.saturating_add(1);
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
        false
    }

    /// Record a numeric protocol id (message id, status code, bit index, ...).
    pub fn observe_id(&self, channel: &'static str, kind: &'static str, id: u64) -> bool {
        self.observe(ObservationKey {
            channel,
            kind,
            key: ObservationKeyValue::Numeric(id),
        })
    }

    /// Record a short protocol key after sanitizing it to bounded ASCII.
    pub fn observe_key(&self, channel: &'static str, kind: &'static str, raw: &str) -> bool {
        self.observe(ObservationKey {
            channel,
            kind,
            key: ObservationKeyValue::Text(sanitize_key(raw)),
        })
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

    /// Read-only snapshot for diagnostics/Web UI export.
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

    /// Discard all observations, including counters and the overflow log latch.
    pub fn clear(&self) {
        *self.lock() = State::default();
    }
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
    let _ = root.entries(|key, _| {
        if !known.contains(&key) {
            record_key("airplay", "plist_key", key);
        }
        Ok(())
    });
}

static SHARED: OnceLock<UnknownProtocolObservations> = OnceLock::new();

/// Process-wide collector shared by AirPlay, RTSP and iAP2 paths.
pub fn shared() -> &'static UnknownProtocolObservations {
    SHARED.get_or_init(UnknownProtocolObservations::new)
}

/// Record a numeric protocol id on the shared collector.
pub fn record_id(channel: &'static str, kind: &'static str, id: u64) -> bool {
    shared().observe_id(channel, kind, id)
}

/// Record a sanitized short key on the shared collector.
pub fn record_key(channel: &'static str, kind: &'static str, raw: &str) -> bool {
    shared().observe_key(channel, kind, raw)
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
