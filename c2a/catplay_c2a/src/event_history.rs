//! Bounded, privacy-safe observations of CatPlay *state changes*.
//!
//! No raw logs, phone or head-unit identifiers, wall-clock timestamps,
//! credentials, motion inference, replayed controller messages or background
//! tasks. One 128-entry, heap-backed ring of fixed enum events in the status
//! mutex. The HTTP side only receives an explicitly published JSON snapshot.
use serde::Serialize;
use std::collections::VecDeque;

use crate::status::{DisplayState, LinkState, StatusSnapshot};

pub const MAX_EVENTS: usize = 128;
pub const MAX_EVENT_BYTES: usize = 16 * 1024;
pub const MAX_UPTIME_MS: u64 = 1_000_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    Usb,
    Phone,
    Display,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventState {
    Unknown,
    Connecting,
    Connected,
    Disconnected,
    Active,
    Inactive,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventReason {
    None,
    NotReported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct FlightEvent {
    pub seq: u32,
    pub uptime_ms: u64,
    pub source: EventSource,
    pub state: EventState,
    pub reason: EventReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EventsDocument {
    pub schema_version: u8,
    pub truncated: bool,
    pub events: Vec<FlightEvent>,
}

#[derive(Debug)]
pub struct EventRing {
    events: VecDeque<FlightEvent>,
    next_seq: Option<u32>,
    truncated: bool,
    last_uptime_ms: u64,
}

impl EventRing {
    pub fn new() -> Self {
        Self {
            events: VecDeque::with_capacity(MAX_EVENTS),
            next_seq: Some(1),
            truncated: false,
            last_uptime_ms: 0,
        }
    }

    /// Record an observed transition only. A sequence overflow or invalid
    /// monotonic timestamp stops recording rather than wrapping or inventing.
    pub fn record(&mut self, uptime_ms: u64, source: EventSource, state: EventState, reason: EventReason) -> bool {
        if uptime_ms < self.last_uptime_ms || uptime_ms > MAX_UPTIME_MS {
            return false;
        }
        let Some(seq) = self.next_seq else { return false };
        self.next_seq = seq.checked_add(1);
        self.last_uptime_ms = uptime_ms;
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.truncated = true;
        }
        self.events.push_back(FlightEvent {
            seq,
            uptime_ms,
            source,
            state,
            reason,
        });
        true
    }

    pub fn snapshot(&self) -> EventsDocument {
        EventsDocument {
            schema_version: 1,
            truncated: self.truncated,
            events: self.events.iter().copied().collect(),
        }
    }

    /// Only a known link observation can produce "connected". Pairing is
    /// deliberately represented as unknown: paired != projected/connected.
    fn link_state(value: LinkState) -> (EventState, EventReason) {
        match value {
            LinkState::Unknown => (EventState::Unknown, EventReason::NotReported),
            LinkState::Unavailable => (EventState::Unavailable, EventReason::None),
            LinkState::Disconnected => (EventState::Disconnected, EventReason::None),
            LinkState::Connecting => (EventState::Connecting, EventReason::None),
            LinkState::Paired => (EventState::Unknown, EventReason::NotReported),
            LinkState::Connected => (EventState::Connected, EventReason::None),
        }
    }

    fn display_state(main: DisplayState, alternate: DisplayState) -> (EventState, EventReason) {
        use DisplayState::*;
        if main == Active || alternate == Active {
            (EventState::Active, EventReason::None)
        } else if matches!(main, Negotiated | Offered) || matches!(alternate, Negotiated | Offered) {
            (EventState::Connecting, EventReason::None)
        } else if main == Unknown || alternate == Unknown {
            (EventState::Unknown, EventReason::NotReported)
        } else if main == Unsupported && alternate == Unsupported {
            (EventState::Unavailable, EventReason::None)
        } else {
            (EventState::Inactive, EventReason::None)
        }
    }

    pub fn observe_transition(&mut self, before: &StatusSnapshot, after: &StatusSnapshot, uptime_ms: u64) {
        if before.links.car_usb != after.links.car_usb {
            let (state, reason) = Self::link_state(after.links.car_usb);
            self.record(uptime_ms, EventSource::Usb, state, reason);
        }
        if before.links.phone_session != after.links.phone_session {
            let (state, reason) = Self::link_state(after.links.phone_session);
            self.record(uptime_ms, EventSource::Phone, state, reason);
        }
        if before.displays.main != after.displays.main || before.displays.alternate != after.displays.alternate {
            let (before_state, _) = Self::display_state(before.displays.main, before.displays.alternate);
            let (after_state, reason) = Self::display_state(after.displays.main, after.displays.alternate);
            if before_state != after_state {
                self.record(uptime_ms, EventSource::Display, after_state, reason);
            }
        }
    }
}

impl Default for EventRing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ring_is_ordered_bounded_and_schema_matches_firmware() {
        let mut ring = EventRing::new();
        for i in 0..150 {
            assert!(ring.record(i, EventSource::Usb, EventState::Connected, EventReason::None));
        }
        let doc = ring.snapshot();
        assert!(doc.truncated);
        assert_eq!(doc.events.len(), 128);
        assert_eq!(doc.events.first().unwrap().seq, 23);
        assert_eq!(doc.events.last().unwrap().seq, 150);
        assert!(!ring.record(1, EventSource::Phone, EventState::Disconnected, EventReason::NotReported));
        assert!(!ring.record(
            MAX_UPTIME_MS + 1,
            EventSource::Phone,
            EventState::Disconnected,
            EventReason::NotReported
        ));
        let json = serde_json::to_string(&doc).unwrap();
        assert!(json.len() <= MAX_EVENT_BYTES);
        assert!(json.contains("\"source\":\"usb\""));
        assert!(json.contains("\"state\":\"connected\""));
        assert!(!json.contains("mac"));
        assert!(!json.contains("serial"));
    }
    #[test]
    fn paired_does_not_mean_connected_and_unknown_remains_unknown() {
        assert_eq!(
            EventRing::link_state(LinkState::Paired),
            (EventState::Unknown, EventReason::NotReported)
        );
        assert_eq!(
            EventRing::link_state(LinkState::Unknown),
            (EventState::Unknown, EventReason::NotReported)
        );
        assert_eq!(
            EventRing::display_state(DisplayState::Unknown, DisplayState::Unsupported),
            (EventState::Unknown, EventReason::NotReported)
        );
        assert_eq!(
            EventRing::display_state(DisplayState::Active, DisplayState::Unsupported),
            (EventState::Active, EventReason::None)
        );
    }
}
