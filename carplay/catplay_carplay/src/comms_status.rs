//! Bounded, privacy-safe in-memory communications status from iAP2
//! `CommunicationsUpdate` (0x4158).
//!
//! One [`CommsStatusStore`] is owned by whoever reads the phone's iAP2 session and
//! hands out cloneable [`CommsStatusReader`]s for the UI. Updates are deltas: an
//! absent field leaves the previously reported value untouched. The carrier name is
//! the only free-form field; it is sanitized, bounded to
//! [`MAX_CARRIER_NAME_BYTES`], and replaced with `<redacted>` in `Debug`. Dropping
//! or clearing the store discards everything for all readers.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use catplay_csm::msg::{CommunicationsUpdate, CommunicationsUpdateRegistrationStatus, CommunicationsUpdateSignalStrength};
use serde::Serialize;

use crate::fingerprint::Fingerprint;

/// Upper bound of the sanitized carrier name, in UTF-8 bytes.
pub const MAX_CARRIER_NAME_BYTES: usize = 64;
/// Highest signal bar count in `CommunicationsUpdateSignalStrength`.
pub const MAX_SIGNAL_BARS: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationStatus {
    Unknown,
    NotRegistered,
    Searching,
    Denied,
    RegisteredHome,
    RegisteredRoaming,
    EmergencyCallsOnly,
}

impl From<CommunicationsUpdateRegistrationStatus> for RegistrationStatus {
    fn from(status: CommunicationsUpdateRegistrationStatus) -> Self {
        match status {
            CommunicationsUpdateRegistrationStatus::Unknown => Self::Unknown,
            CommunicationsUpdateRegistrationStatus::NotRegistered => Self::NotRegistered,
            CommunicationsUpdateRegistrationStatus::Searching => Self::Searching,
            CommunicationsUpdateRegistrationStatus::Denied => Self::Denied,
            CommunicationsUpdateRegistrationStatus::RegisteredHome => Self::RegisteredHome,
            CommunicationsUpdateRegistrationStatus::RegisteredRoaming => Self::RegisteredRoaming,
            CommunicationsUpdateRegistrationStatus::EmergencyCallsOnly => Self::EmergencyCallsOnly,
        }
    }
}

/// Call-control buttons the phone currently allows. `None` means unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallControlCapabilities {
    pub initiate_call: Option<bool>,
    pub end_and_accept: Option<bool>,
    pub hold_and_accept: Option<bool>,
    pub swap: Option<bool>,
    pub merge: Option<bool>,
    pub hold: Option<bool>,
}

/// Immutable copy of the last reported communications fields.
///
/// `None` means the phone has not reported that field yet. `Debug` never prints the
/// carrier name.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CommsStatusSnapshot {
    signal_strength: Option<u8>,
    registration_status: Option<RegistrationStatus>,
    airplane_mode: Option<bool>,
    carrier_name: Option<String>,
    mute_status: Option<bool>,
    current_call_count: Option<u8>,
    new_voicemail_count: Option<u8>,
    call_controls: CallControlCapabilities,
}

impl CommsStatusSnapshot {
    /// Number of signal bars, 0..=5.
    pub fn signal_strength(&self) -> Option<u8> {
        self.signal_strength
    }

    pub fn registration_status(&self) -> Option<RegistrationStatus> {
        self.registration_status
    }

    pub fn airplane_mode(&self) -> Option<bool> {
        self.airplane_mode
    }

    /// Sanitized carrier name, or `None` when absent or blank.
    pub fn carrier_name(&self) -> Option<&str> {
        self.carrier_name.as_deref()
    }

    pub fn mute_status(&self) -> Option<bool> {
        self.mute_status
    }

    pub fn current_call_count(&self) -> Option<u8> {
        self.current_call_count
    }

    pub fn new_voicemail_count(&self) -> Option<u8> {
        self.new_voicemail_count
    }

    pub fn call_controls(&self) -> CallControlCapabilities {
        self.call_controls
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Lightweight change fingerprint covering all comms fields without copying
    /// the carrier name.
    pub fn fingerprint(&self) -> u64 {
        let mut fp = Fingerprint::new();
        fp.option(self.signal_strength, |fp, value| fp.u8(value));
        fp.option(self.registration_status.map(registration_status_code), |fp, value| fp.u8(value));
        fp.option(self.airplane_mode, |fp, value| fp.bool(value));
        fp.opt_str(self.carrier_name());
        fp.option(self.mute_status, |fp, value| fp.bool(value));
        fp.option(self.current_call_count, |fp, value| fp.u8(value));
        fp.option(self.new_voicemail_count, |fp, value| fp.u8(value));
        fp.option(self.call_controls.initiate_call, |fp, value| fp.bool(value));
        fp.option(self.call_controls.end_and_accept, |fp, value| fp.bool(value));
        fp.option(self.call_controls.hold_and_accept, |fp, value| fp.bool(value));
        fp.option(self.call_controls.swap, |fp, value| fp.bool(value));
        fp.option(self.call_controls.merge, |fp, value| fp.bool(value));
        fp.option(self.call_controls.hold, |fp, value| fp.bool(value));
        fp.finish()
    }
}

fn registration_status_code(status: RegistrationStatus) -> u8 {
    match status {
        RegistrationStatus::Unknown => 0,
        RegistrationStatus::NotRegistered => 1,
        RegistrationStatus::Searching => 2,
        RegistrationStatus::Denied => 3,
        RegistrationStatus::RegisteredHome => 4,
        RegistrationStatus::RegisteredRoaming => 5,
        RegistrationStatus::EmergencyCallsOnly => 6,
    }
}

impl fmt::Debug for CommsStatusSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let carrier_name = self.carrier_name.as_ref().map(|_| "<redacted>");
        f.debug_struct("CommsStatusSnapshot")
            .field("signal_strength", &self.signal_strength)
            .field("registration_status", &self.registration_status)
            .field("airplane_mode", &self.airplane_mode)
            .field("carrier_name", &carrier_name)
            .field("mute_status", &self.mute_status)
            .field("current_call_count", &self.current_call_count)
            .field("new_voicemail_count", &self.new_voicemail_count)
            .field("call_controls", &self.call_controls)
            .finish()
    }
}

fn lock(state: &Mutex<CommsStatusSnapshot>) -> MutexGuard<'_, CommsStatusSnapshot> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct CommsStatusStore {
    state: Arc<Mutex<CommsStatusSnapshot>>,
}

impl CommsStatusStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> CommsStatusReader {
        CommsStatusReader { state: self.state.clone() }
    }

    /// Applies an iAP2 delta. Fields absent from the update stay unchanged.
    pub fn apply(&self, update: &CommunicationsUpdate) {
        let mut snapshot = lock(&self.state);
        if let Some(strength) = update.signal_strength {
            snapshot.signal_strength = Some(signal_bars(strength));
        }
        if let Some(status) = update.registration_status {
            snapshot.registration_status = Some(status.into());
        }
        if let Some(airplane_mode) = update.airplane_mode_status {
            snapshot.airplane_mode = Some(airplane_mode);
        }
        if let Some(carrier_name) = &update.carrier_name {
            // Present but blank clears the stored name.
            snapshot.carrier_name = sanitize_carrier_name(carrier_name);
        }
        if let Some(mute) = update.mute_status {
            snapshot.mute_status = Some(mute);
        }
        if let Some(count) = update.current_call_count {
            snapshot.current_call_count = Some(count);
        }
        if let Some(count) = update.new_voicemail_count {
            snapshot.new_voicemail_count = Some(count);
        }
        if let Some(value) = update.initiate_call_available {
            snapshot.call_controls.initiate_call = Some(value);
        }
        if let Some(value) = update.end_and_accept_available {
            snapshot.call_controls.end_and_accept = Some(value);
        }
        if let Some(value) = update.hold_and_accept_available {
            snapshot.call_controls.hold_and_accept = Some(value);
        }
        if let Some(value) = update.swap_available {
            snapshot.call_controls.swap = Some(value);
        }
        if let Some(value) = update.merge_available {
            snapshot.call_controls.merge = Some(value);
        }
        if let Some(value) = update.hold_available {
            snapshot.call_controls.hold = Some(value);
        }
    }

    /// Phone disconnected; discard everything, including the carrier name.
    pub fn clear(&self) {
        *lock(&self.state) = CommsStatusSnapshot::default();
    }
}

/// A dropped producer can never report a disconnect, so its data goes with it.
impl Drop for CommsStatusStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct CommsStatusReader {
    state: Arc<Mutex<CommsStatusSnapshot>>,
}

impl CommsStatusReader {
    pub fn snapshot(&self) -> CommsStatusSnapshot {
        lock(&self.state).clone()
    }

    /// Lightweight change fingerprint; nothing is allocated.
    pub fn fingerprint(&self) -> u64 {
        lock(&self.state).fingerprint()
    }
}

fn signal_bars(strength: CommunicationsUpdateSignalStrength) -> u8 {
    match strength {
        CommunicationsUpdateSignalStrength::Value0Bars => 0,
        CommunicationsUpdateSignalStrength::Value1Bar => 1,
        CommunicationsUpdateSignalStrength::Value2Bars => 2,
        CommunicationsUpdateSignalStrength::Value3Bars => 3,
        CommunicationsUpdateSignalStrength::Value4Bars => 4,
        CommunicationsUpdateSignalStrength::Value5Bars => 5,
    }
}

/// Invisible characters that can reorder or hide text. ZWJ and ZWNJ stay because
/// emoji and several scripts need them.
fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Drops control and hidden characters and cuts at a character boundary.
/// Line breaks and tabs become spaces so that words stay separated.
fn sanitize_carrier_name(raw: &str) -> Option<String> {
    let mut out = String::new();
    for c in raw.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c.is_control() || is_hidden(c) || (c == ' ' && out.is_empty()) {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_CARRIER_NAME_BYTES {
            break;
        }
        out.push(c);
    }
    let kept = out.trim_end_matches([' ', '\u{200C}', '\u{200D}']).len();
    out.truncate(kept);
    // A string of joiners alone renders as nothing.
    (!out.chars().all(|c| matches!(c, '\u{200C}' | '\u{200D}'))).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_update() -> CommunicationsUpdate {
        CommunicationsUpdate {
            signal_strength: Some(CommunicationsUpdateSignalStrength::Value4Bars),
            registration_status: Some(CommunicationsUpdateRegistrationStatus::RegisteredRoaming),
            airplane_mode_status: Some(false),
            carrier_name: Some("Test Carrier".into()),
            cellular_supported: Some(true),
            telephony_enabled: Some(true),
            face_time_audio_enabled: Some(true),
            face_time_video_enabled: Some(false),
            mute_status: Some(true),
            current_call_count: Some(2),
            new_voicemail_count: Some(3),
            initiate_call_available: Some(true),
            end_and_accept_available: Some(false),
            hold_and_accept_available: Some(true),
            swap_available: Some(false),
            merge_available: Some(true),
            hold_available: Some(false),
        }
    }

    #[test]
    fn starts_empty_and_never_invents_fields() {
        let store = CommsStatusStore::new();
        let reader = store.reader();
        assert_eq!(reader.snapshot(), CommsStatusSnapshot::default());
        assert!(reader.snapshot().is_empty());

        store.apply(&CommunicationsUpdate::default());
        assert!(reader.snapshot().is_empty(), "an empty delta reports nothing");
    }

    #[test]
    fn applies_all_fields_from_an_update() {
        let store = CommsStatusStore::new();
        let reader = store.reader();
        store.apply(&full_update());
        let s = reader.snapshot();

        assert!(!s.is_empty());
        assert_eq!(s.signal_strength(), Some(4));
        assert_eq!(s.registration_status(), Some(RegistrationStatus::RegisteredRoaming));
        assert_eq!(s.airplane_mode(), Some(false));
        assert_eq!(s.carrier_name(), Some("Test Carrier"));
        assert_eq!(s.mute_status(), Some(true));
        assert_eq!(s.current_call_count(), Some(2));
        assert_eq!(s.new_voicemail_count(), Some(3));
        assert_eq!(
            s.call_controls(),
            CallControlCapabilities {
                initiate_call: Some(true),
                end_and_accept: Some(false),
                hold_and_accept: Some(true),
                swap: Some(false),
                merge: Some(true),
                hold: Some(false),
            }
        );
    }

    #[test]
    fn maps_all_signal_and_registration_values() {
        let store = CommsStatusStore::new();
        let reader = store.reader();
        for (raw, bars) in [
            (CommunicationsUpdateSignalStrength::Value0Bars, 0),
            (CommunicationsUpdateSignalStrength::Value1Bar, 1),
            (CommunicationsUpdateSignalStrength::Value2Bars, 2),
            (CommunicationsUpdateSignalStrength::Value3Bars, 3),
            (CommunicationsUpdateSignalStrength::Value4Bars, 4),
            (CommunicationsUpdateSignalStrength::Value5Bars, 5),
        ] {
            store.apply(&CommunicationsUpdate {
                signal_strength: Some(raw),
                ..Default::default()
            });
            assert_eq!(reader.snapshot().signal_strength(), Some(bars));
        }
        assert_eq!(reader.snapshot().signal_strength().unwrap(), MAX_SIGNAL_BARS);

        for (raw, expected) in [
            (CommunicationsUpdateRegistrationStatus::Unknown, RegistrationStatus::Unknown),
            (
                CommunicationsUpdateRegistrationStatus::NotRegistered,
                RegistrationStatus::NotRegistered,
            ),
            (CommunicationsUpdateRegistrationStatus::Searching, RegistrationStatus::Searching),
            (CommunicationsUpdateRegistrationStatus::Denied, RegistrationStatus::Denied),
            (
                CommunicationsUpdateRegistrationStatus::RegisteredHome,
                RegistrationStatus::RegisteredHome,
            ),
            (
                CommunicationsUpdateRegistrationStatus::RegisteredRoaming,
                RegistrationStatus::RegisteredRoaming,
            ),
            (
                CommunicationsUpdateRegistrationStatus::EmergencyCallsOnly,
                RegistrationStatus::EmergencyCallsOnly,
            ),
        ] {
            store.apply(&CommunicationsUpdate {
                registration_status: Some(raw),
                ..Default::default()
            });
            assert_eq!(reader.snapshot().registration_status(), Some(expected));
        }
    }

    #[test]
    fn deltas_keep_unreported_fields_and_falsy_values_take_effect() {
        let store = CommsStatusStore::new();
        let reader = store.reader();
        store.apply(&full_update());

        store.apply(&CommunicationsUpdate {
            airplane_mode_status: Some(true),
            mute_status: Some(false),
            current_call_count: Some(0),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.airplane_mode(), Some(true));
        assert_eq!(s.mute_status(), Some(false));
        assert_eq!(s.current_call_count(), Some(0));
        assert_eq!(s.new_voicemail_count(), Some(3));
        assert_eq!(s.carrier_name(), Some("Test Carrier"), "absent carrier is unchanged");
        assert_eq!(s.signal_strength(), Some(4));
        assert_eq!(s.call_controls().merge, Some(true));

        store.apply(&CommunicationsUpdate {
            carrier_name: Some("New Carrier".into()),
            new_voicemail_count: Some(u8::MAX),
            ..Default::default()
        });
        assert_eq!(reader.snapshot().carrier_name(), Some("New Carrier"));
        assert_eq!(reader.snapshot().new_voicemail_count(), Some(u8::MAX));

        // Present but blank clears the field instead of keeping the old value.
        store.apply(&CommunicationsUpdate {
            carrier_name: Some(" \u{202E}\0 ".into()),
            ..Default::default()
        });
        assert_eq!(reader.snapshot().carrier_name(), None);

        let before = reader.snapshot();
        store.apply(&CommunicationsUpdate::default());
        assert_eq!(reader.snapshot(), before);
    }

    #[test]
    fn carrier_name_is_sanitized_and_truncated() {
        let store = CommsStatusStore::new();
        let reader = store.reader();
        let apply = |raw: &str| {
            store.apply(&CommunicationsUpdate {
                carrier_name: Some(raw.into()),
                ..Default::default()
            });
            reader.snapshot().carrier_name().map(str::to_owned)
        };

        assert_eq!(
            apply(" \u{FEFF}a\0\u{1b}[31m\u{7f}\u{85}\u{202E}b\u{2066}\u{2069}\u{200F}\u{061C}c\r\n\td\u{2028}e "),
            Some("a[31m bc   d e".into())
        );
        assert_eq!(apply("👩\u{200D}🚀"), Some("👩\u{200D}🚀".into()));
        for empty in ["", "   ", "\0\u{202E}\n", "\u{200D}\u{200C}"] {
            assert_eq!(apply(empty), None, "{empty:?}");
        }

        // Truncation happens on UTF-8 boundaries, never in the middle of a code point.
        for c in ['a', 'é', '€', '🎵'] {
            let stored = apply(&c.to_string().repeat(1_000)).unwrap();
            let expected = MAX_CARRIER_NAME_BYTES / c.len_utf8() * c.len_utf8();
            assert_eq!(stored.len(), expected, "{c:?}");
            assert!(stored.chars().all(|x| x == c));
        }
        // The last character straddles the limit and is dropped whole.
        let raw = format!("{}é", "a".repeat(MAX_CARRIER_NAME_BYTES - 1));
        assert_eq!(apply(&raw).unwrap(), "a".repeat(MAX_CARRIER_NAME_BYTES - 1));
        // No dangling joiner or space at the cut.
        let raw = format!("{}\u{200D}xx", "a".repeat(MAX_CARRIER_NAME_BYTES - 3));
        assert_eq!(apply(&raw).unwrap(), "a".repeat(MAX_CARRIER_NAME_BYTES - 3));
    }

    #[test]
    fn debug_redacts_the_carrier_name() {
        let store = CommsStatusStore::new();
        let reader = store.reader();
        store.apply(&CommunicationsUpdate {
            carrier_name: Some("Very Secret Carrier".into()),
            ..Default::default()
        });
        let snapshot = reader.snapshot();
        assert_eq!(snapshot.carrier_name(), Some("Very Secret Carrier"));

        let debug = format!("{snapshot:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains("Very"), "{debug}");
        assert!(!debug.contains("Secret"), "{debug}");
        assert!(!debug.contains("Carrier"), "{debug}");
    }

    #[test]
    fn readers_share_state_and_clearing_discards_everything() {
        let store = CommsStatusStore::new();
        let reader = store.reader();
        let second = reader.clone();
        store.apply(&full_update());
        assert_eq!(reader.snapshot(), second.snapshot());
        assert_eq!(second.snapshot().carrier_name(), Some("Test Carrier"));

        store.clear();
        assert!(reader.snapshot().is_empty());
        assert!(second.snapshot().is_empty());

        store.apply(&CommunicationsUpdate {
            signal_strength: Some(CommunicationsUpdateSignalStrength::Value2Bars),
            ..Default::default()
        });
        assert_eq!(reader.snapshot().signal_strength(), Some(2));
        assert_eq!(reader.snapshot().carrier_name(), None, "old carrier must not return");
        drop(store);
        assert_eq!(reader.snapshot(), CommsStatusSnapshot::default());
        assert_eq!(second.snapshot(), CommsStatusSnapshot::default());
    }
}
