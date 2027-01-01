//! Bounded, passive call state taken from iAP2 `CallStateUpdate`.
//!
//! One [`CallStateStore`] is owned by whoever reads the phone's iAP2 session and
//! hands out cloneable [`CallStateReader`]s. Remote identifiers, address book
//! ids and labels are never copied. The display name is sanitized on the way in
//! and `Debug` does not print it. Call UUIDs only tell concurrent calls apart and
//! are not exposed.
//!
//! [`CallStateStore::apply`] returns [`CallEnded`] when the last live call ends.
//! There is no expiry: the phone is silent during a steady call, and dropping the
//! store at the end of its iAP2 session clears the state without that event.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use catplay_csm::msg::{CallStateUpdate, CallStateUpdateDirection, CallStateUpdateDisconnectReason, CallStateUpdateStatus};

use crate::now_playing::sanitize;

/// Concurrent calls tracked; the oldest is forgotten beyond this.
pub const MAX_CALLS: usize = 4;
const MAX_UUID_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallStatus {
    /// Nothing known about any call.
    #[default]
    Idle,
    Sending,
    Ringing,
    Active,
    Held,
    Disconnected,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallDirection {
    #[default]
    Unknown,
    Incoming,
    Outgoing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    Ended,
    Declined,
    Failed,
}

/// The last live call has just ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallEnded {
    pub reason: Option<DisconnectReason>,
}

/// Copy of the most relevant call. The default value means "nothing known".
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CallStateSnapshot {
    status: CallStatus,
    direction: CallDirection,
    is_conferenced: bool,
    disconnect_reason: Option<DisconnectReason>,
    start_timestamp: Option<u64>,
    display_name: Option<String>,
}

impl CallStateSnapshot {
    pub fn status(&self) -> CallStatus {
        self.status
    }

    pub fn direction(&self) -> CallDirection {
        self.direction
    }

    pub fn is_conferenced(&self) -> bool {
        self.is_conferenced
    }

    pub fn disconnect_reason(&self) -> Option<DisconnectReason> {
        self.disconnect_reason
    }

    /// Unix time in seconds, once the phone has started the call timer.
    pub fn start_timestamp(&self) -> Option<u64> {
        self.start_timestamp
    }

    /// Personal data: never log or export it.
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }
}

impl fmt::Debug for CallStateSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallStateSnapshot")
            .field("status", &self.status)
            .field("direction", &self.direction)
            .field("is_conferenced", &self.is_conferenced)
            .field("disconnect_reason", &self.disconnect_reason)
            .field("start_timestamp", &self.start_timestamp)
            .field("display_name", &self.display_name.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Default)]
struct State {
    /// Live calls, oldest first, keyed by a bounded call UUID.
    calls: Vec<(Vec<u8>, CallStateSnapshot)>,
    /// Shown while no call is live.
    last: CallStateSnapshot,
}

impl State {
    fn apply(&mut self, update: &CallStateUpdate) -> Option<CallEnded> {
        let key: Vec<u8> = update
            .call_uuid
            .as_ref()
            .map_or_else(Vec::new, |uuid| uuid.bytes().take(MAX_UUID_BYTES).collect());
        let index = self.calls.iter().position(|(k, _)| *k == key);
        let mut call = index.map_or_else(CallStateSnapshot::default, |i| self.calls[i].1.clone());

        call.status = match update.status {
            CallStateUpdateStatus::Disconnected => CallStatus::Disconnected,
            CallStateUpdateStatus::Sending => CallStatus::Sending,
            CallStateUpdateStatus::Ringing => CallStatus::Ringing,
            CallStateUpdateStatus::Connecting | CallStateUpdateStatus::Active => CallStatus::Active,
            CallStateUpdateStatus::Held => CallStatus::Held,
            // Still live until the phone reports `Disconnected`.
            CallStateUpdateStatus::Disconnecting if index.is_some() => call.status,
            CallStateUpdateStatus::Disconnecting => CallStatus::Active,
        };
        // Absent means unchanged.
        if let Some(direction) = update.direction {
            call.direction = match direction {
                CallStateUpdateDirection::Unknown => CallDirection::Unknown,
                CallStateUpdateDirection::Incoming => CallDirection::Incoming,
                CallStateUpdateDirection::Outgoing => CallDirection::Outgoing,
            };
        }
        if let Some(conferenced) = update.is_conferenced {
            call.is_conferenced = conferenced;
        }
        if let Some(timestamp) = update.start_timestamp {
            call.start_timestamp = Some(timestamp);
        }
        if let Some(name) = &update.display_name {
            call.display_name = sanitize(name);
        }

        if call.status != CallStatus::Disconnected {
            match index {
                Some(i) => self.calls[i].1 = call,
                None => {
                    if self.calls.len() == MAX_CALLS {
                        self.calls.remove(0);
                    }
                    self.calls.push((key, call));
                }
            }
            return None;
        }

        call.disconnect_reason = update.disconnect_reason.map(|reason| match reason {
            CallStateUpdateDisconnectReason::NoReasonCallEnded => DisconnectReason::Ended,
            CallStateUpdateDisconnectReason::CallDeclined => DisconnectReason::Declined,
            CallStateUpdateDisconnectReason::CallFailed => DisconnectReason::Failed,
        });
        // An ended call keeps no personal data.
        call.display_name = None;
        let was_live = index.map(|i| self.calls.remove(i)).is_some();
        if !self.calls.is_empty() {
            return None;
        }
        let reason = call.disconnect_reason;
        self.last = call;
        was_live.then_some(CallEnded { reason })
    }

    fn snapshot(&self) -> CallStateSnapshot {
        let rank = |status| match status {
            CallStatus::Active => 4,
            CallStatus::Ringing => 3,
            CallStatus::Sending => 2,
            CallStatus::Held => 1,
            CallStatus::Idle | CallStatus::Disconnected => 0,
        };
        self.calls
            .iter()
            .map(|(_, call)| call)
            .max_by_key(|call| rank(call.status))
            .unwrap_or(&self.last)
            .clone()
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct CallStateStore {
    state: Arc<Mutex<State>>,
}

impl CallStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> CallStateReader {
        CallStateReader { state: self.state.clone() }
    }

    #[must_use = "the call-end transition protects the audio path"]
    pub fn apply(&self, update: &CallStateUpdate) -> Option<CallEnded> {
        lock(&self.state).apply(update)
    }

    pub fn clear(&self) {
        *lock(&self.state) = State::default();
    }
}

/// A dropped producer can never report a disconnect, so its data goes with it.
impl Drop for CallStateStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct CallStateReader {
    state: Arc<Mutex<State>>,
}

impl CallStateReader {
    pub fn snapshot(&self) -> CallStateSnapshot {
        lock(&self.state).snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::now_playing::MAX_TEXT_BYTES;

    fn update(uuid: &str, status: CallStateUpdateStatus) -> CallStateUpdate {
        CallStateUpdate {
            call_uuid: Some(uuid.into()),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn ringing_active_end_emits_one_call_ended() {
        let store = CallStateStore::new();
        let reader = store.reader();
        assert_eq!(reader.snapshot(), CallStateSnapshot::default());

        let mut ringing = update("a", CallStateUpdateStatus::Ringing);
        ringing.direction = Some(CallStateUpdateDirection::Incoming);
        ringing.display_name = Some("Synthetic Caller".into());
        assert_eq!(store.apply(&ringing), None);
        assert_eq!(reader.snapshot().status(), CallStatus::Ringing);

        let mut active = update("a", CallStateUpdateStatus::Active);
        active.start_timestamp = Some(1_700_000_000);
        assert_eq!(store.apply(&active), None);
        let snapshot = reader.snapshot();
        assert_eq!(snapshot.status(), CallStatus::Active);
        assert_eq!(snapshot.direction(), CallDirection::Incoming);
        assert_eq!(snapshot.start_timestamp(), Some(1_700_000_000));
        assert_eq!(snapshot.display_name(), Some("Synthetic Caller"));

        assert_eq!(store.apply(&update("a", CallStateUpdateStatus::Disconnecting)), None);
        assert_eq!(reader.snapshot().status(), CallStatus::Active);

        let mut end = update("a", CallStateUpdateStatus::Disconnected);
        end.disconnect_reason = Some(CallStateUpdateDisconnectReason::NoReasonCallEnded);
        assert_eq!(store.apply(&end), Some(CallEnded { reason: Some(DisconnectReason::Ended) }));
        assert_eq!(reader.snapshot().status(), CallStatus::Disconnected);
        assert_eq!(reader.snapshot().display_name(), None);
        assert_eq!(store.apply(&end), None, "repeated end");
    }

    #[test]
    fn end_without_a_live_call_is_silent() {
        let store = CallStateStore::new();
        assert_eq!(store.apply(&update("a", CallStateUpdateStatus::Disconnected)), None);
    }

    #[test]
    fn call_ended_waits_for_the_last_call() {
        let store = CallStateStore::new();
        let mut held = update("a", CallStateUpdateStatus::Held);
        held.is_conferenced = Some(true);
        assert_eq!(store.apply(&held), None);
        assert_eq!(store.apply(&update("b", CallStateUpdateStatus::Active)), None);
        assert_eq!(store.reader().snapshot().status(), CallStatus::Active);
        assert_eq!(store.apply(&update("b", CallStateUpdateStatus::Disconnected)), None);
        assert_eq!(store.reader().snapshot().status(), CallStatus::Held);
        assert!(store.reader().snapshot().is_conferenced());
        assert!(store.apply(&update("a", CallStateUpdateStatus::Disconnected)).is_some());
    }

    #[test]
    fn debug_redacts_and_input_is_bounded() {
        let store = CallStateStore::new();
        let mut active = update("secret-uuid", CallStateUpdateStatus::Active);
        active.display_name = Some(format!("Secret\u{202E}\n{}", "x".repeat(2 * MAX_TEXT_BYTES)).as_str().into());
        active.remote_id = Some("+15550100".into());
        assert_eq!(store.apply(&active), None);
        let snapshot = store.reader().snapshot();
        let name = snapshot.display_name().unwrap();
        assert!(name.starts_with("Secret x"));
        assert!(name.len() <= MAX_TEXT_BYTES);
        let debug = format!("{snapshot:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        for private in ["Secret", "uuid", "5550100"] {
            assert!(!debug.contains(private), "{debug}");
        }
        for i in 0..3 * MAX_CALLS {
            assert_eq!(store.apply(&update(&i.to_string(), CallStateUpdateStatus::Ringing)), None);
        }
        assert_eq!(lock(&store.state).calls.len(), MAX_CALLS);
    }

    #[test]
    fn dropping_the_store_clears_readers() {
        let old = CallStateStore::new();
        let old_reader = old.reader();
        let new = CallStateStore::new();
        assert_eq!(old.apply(&update("a", CallStateUpdateStatus::Active)), None);
        assert_eq!(new.apply(&update("b", CallStateUpdateStatus::Ringing)), None);
        drop(old);
        assert_eq!(old_reader.snapshot(), CallStateSnapshot::default());
        assert_eq!(new.reader().snapshot().status(), CallStatus::Ringing);
    }
}
