//! Output-device lifecycle seam for desktop audio playback.
//!
//! Pure state/decision logic: no CPAL, no WASAPI, no OS calls. A platform or
//! presentation layer feeds observed events (real or mocked); this module
//! decides whether the current output should be reinitialized, ignoring stale
//! generations so an old session cannot disturb a new one.
//!
//! Hardware-gated behavior (actual endpoint hotplug, WASAPI notifications,
//! end-to-end recovery) is intentionally outside this module.
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStreamErrorKind {
    /// Backend reported device loss/disconnect/default-device invalidation.
    DeviceLost,
    /// Stream/config/backend failure that is not known to be device loss.
    Backend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputDeviceEvent {
    /// The default output endpoint changed.
    DefaultDeviceChanged { generation: u64 },
    /// The active output device was lost/unavailable.
    DeviceLost { generation: u64 },
    /// The output stream surfaced a runtime error.
    StreamError {
        generation: u64,
        kind: OutputStreamErrorKind,
    },
}

impl OutputDeviceEvent {
    pub const fn generation(self) -> u64 {
        match self {
            Self::DefaultDeviceChanged { generation }
            | Self::DeviceLost { generation }
            | Self::StreamError { generation, .. } => generation,
        }
    }
}

/// Source of device/stream events. Real implementations may poll platform APIs;
/// tests use [`MockOutputDeviceWatch`].
pub trait OutputDeviceWatch {
    fn poll_event(&mut self) -> Option<OutputDeviceEvent>;
}

/// Deterministic in-memory event source for tests/offline simulation.
#[derive(Debug, Default, Clone)]
pub struct MockOutputDeviceWatch {
    events: VecDeque<OutputDeviceEvent>,
}

impl MockOutputDeviceWatch {
    pub fn new(events: impl IntoIterator<Item = OutputDeviceEvent>) -> Self {
        Self {
            events: events.into_iter().collect(),
        }
    }

    pub fn push(&mut self, event: OutputDeviceEvent) {
        self.events.push_back(event);
    }
}

impl OutputDeviceWatch for MockOutputDeviceWatch {
    fn poll_event(&mut self) -> Option<OutputDeviceEvent> {
        self.events.pop_front()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReinitReason {
    DefaultDeviceChanged,
    DeviceLost,
    StreamError(OutputStreamErrorKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReinitRequest {
    pub generation: u64,
    pub reason: ReinitReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceRecoveryState {
    active_generation: u64,
    output_valid: bool,
    pending_reinit: Option<ReinitRequest>,
    last_error: Option<OutputStreamErrorKind>,
}

impl DeviceRecoveryState {
    pub fn new(active_generation: u64) -> Self {
        Self {
            active_generation,
            output_valid: false,
            pending_reinit: None,
            last_error: None,
        }
    }

    pub const fn active_generation(&self) -> u64 {
        self.active_generation
    }

    pub const fn output_valid(&self) -> bool {
        self.output_valid
    }

    pub const fn pending_reinit(&self) -> Option<ReinitRequest> {
        self.pending_reinit
    }

    pub const fn last_error(&self) -> Option<OutputStreamErrorKind> {
        self.last_error
    }

    /// Mark output as opened for the active generation.
    pub fn mark_output_opened(&mut self, generation: u64) -> bool {
        if generation != self.active_generation {
            return false;
        }
        self.output_valid = true;
        self.last_error = None;
        // A successful open for the active generation satisfies any pending
        // reinit request for that same generation.
        if self.pending_reinit.is_some_and(|r| r.generation == generation) {
            self.pending_reinit = None;
        }
        true
    }

    /// Mark output as intentionally closed/stopped (session stop or replacement).
    pub fn mark_output_closed(&mut self) {
        self.output_valid = false;
    }

    /// Advance to a new session/output generation. Old pending requests are
    /// discarded so they cannot reinitialize a fresh session.
    pub fn begin_generation(&mut self, generation: u64) {
        self.active_generation = generation;
        self.output_valid = false;
        self.pending_reinit = None;
        self.last_error = None;
    }

    /// Apply one observed event. Returns a reinit request only when the event is
    /// current and actionable.
    pub fn handle_event(&mut self, event: OutputDeviceEvent) -> Option<ReinitRequest> {
        if event.generation() != self.active_generation {
            return None;
        }
        let reason = match event {
            OutputDeviceEvent::DefaultDeviceChanged { .. } => ReinitReason::DefaultDeviceChanged,
            OutputDeviceEvent::DeviceLost { .. } => {
                self.last_error = Some(OutputStreamErrorKind::DeviceLost);
                ReinitReason::DeviceLost
            }
            OutputDeviceEvent::StreamError { kind, .. } => {
                self.last_error = Some(kind);
                ReinitReason::StreamError(kind)
            }
        };
        self.output_valid = false;
        let request = ReinitRequest {
            generation: self.active_generation,
            reason,
        };
        self.pending_reinit = Some(request);
        Some(request)
    }

    /// Drain all currently queued events. Stale events are ignored; the latest
    /// current request is retained.
    pub fn drain_events<W: OutputDeviceWatch>(&mut self, watch: &mut W) -> Option<ReinitRequest> {
        let mut last = None;
        while let Some(event) = watch.poll_event() {
            if let Some(request) = self.handle_event(event) {
                last = Some(request);
            }
        }
        last
    }

    /// Take the pending request for execution. Call after a caller has decided
    /// to attempt reinitialization.
    pub fn take_pending_reinit(&mut self) -> Option<ReinitRequest> {
        self.pending_reinit.take()
    }
}

/// Conservative error classifier for stream/device error strings from platform
/// backends. Unknown strings map to [`OutputStreamErrorKind::Backend`] so callers
/// can still fail safely without claiming device-loss semantics.
pub fn classify_stream_error_message(message: &str) -> OutputStreamErrorKind {
    let m = message.to_ascii_lowercase();
    let device_lost = [
        "device lost",
        "device not found",
        "no longer available",
        "not available",
        "disconnected",
        "unplugged",
        "default device changed",
        "endpoint",
        "invalid device",
        "audclnt_e_device_invalidated",
        "audclnt_e_not_initialized",
    ]
    .iter()
    .any(|needle| m.contains(needle));
    if device_lost {
        OutputStreamErrorKind::DeviceLost
    } else {
        OutputStreamErrorKind::Backend
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_event_is_ignored() {
        let mut state = DeviceRecoveryState::new(2);
        assert!(state.mark_output_opened(2));
        let req = state.handle_event(OutputDeviceEvent::DefaultDeviceChanged { generation: 1 });
        assert_eq!(req, None);
        assert!(state.output_valid());
        assert_eq!(state.pending_reinit(), None);
    }

    #[test]
    fn default_device_change_requests_reinit_for_active_generation() {
        let mut state = DeviceRecoveryState::new(7);
        assert!(state.mark_output_opened(7));
        let req = state
            .handle_event(OutputDeviceEvent::DefaultDeviceChanged { generation: 7 })
            .expect("current generation should reinit");
        assert_eq!(
            req,
            ReinitRequest {
                generation: 7,
                reason: ReinitReason::DefaultDeviceChanged,
            }
        );
        assert!(!state.output_valid());
        assert_eq!(state.pending_reinit(), Some(req));
    }

    #[test]
    fn device_lost_sets_error_and_reinit() {
        let mut state = DeviceRecoveryState::new(3);
        assert!(state.mark_output_opened(3));
        let req = state.handle_event(OutputDeviceEvent::DeviceLost { generation: 3 }).unwrap();
        assert_eq!(req.reason, ReinitReason::DeviceLost);
        assert_eq!(state.last_error(), Some(OutputStreamErrorKind::DeviceLost));
        assert!(!state.output_valid());
    }

    #[test]
    fn stream_error_classification_is_preserved() {
        let mut state = DeviceRecoveryState::new(9);
        assert!(state.mark_output_opened(9));
        let req = state
            .handle_event(OutputDeviceEvent::StreamError {
                generation: 9,
                kind: OutputStreamErrorKind::Backend,
            })
            .unwrap();
        assert_eq!(req.reason, ReinitReason::StreamError(OutputStreamErrorKind::Backend));
        assert_eq!(state.last_error(), Some(OutputStreamErrorKind::Backend));
    }

    #[test]
    fn begin_generation_discards_stale_pending_request() {
        let mut state = DeviceRecoveryState::new(1);
        assert!(state.mark_output_opened(1));
        state.handle_event(OutputDeviceEvent::DeviceLost { generation: 1 });
        assert!(state.pending_reinit().is_some());
        state.begin_generation(2);
        assert_eq!(state.active_generation(), 2);
        assert!(!state.output_valid());
        assert_eq!(state.pending_reinit(), None);
        assert_eq!(state.last_error(), None);
        // Old event after generation bump must not affect new session.
        assert_eq!(state.handle_event(OutputDeviceEvent::DefaultDeviceChanged { generation: 1 }), None);
        assert_eq!(state.pending_reinit(), None);
    }

    #[test]
    fn opened_output_clears_pending_reinit_for_same_generation() {
        let mut state = DeviceRecoveryState::new(4);
        assert!(state.mark_output_opened(4));
        state.handle_event(OutputDeviceEvent::DefaultDeviceChanged { generation: 4 });
        assert!(state.pending_reinit().is_some());
        assert!(state.mark_output_opened(4));
        assert!(state.output_valid());
        assert_eq!(state.pending_reinit(), None);
    }

    #[test]
    fn open_for_wrong_generation_is_rejected() {
        let mut state = DeviceRecoveryState::new(5);
        assert!(!state.mark_output_opened(4));
        assert!(!state.output_valid());
    }

    #[test]
    fn drain_events_ignores_stale_and_keeps_latest_current() {
        let mut state = DeviceRecoveryState::new(10);
        assert!(state.mark_output_opened(10));
        let mut watch = MockOutputDeviceWatch::new([
            OutputDeviceEvent::DefaultDeviceChanged { generation: 9 }, // stale
            OutputDeviceEvent::StreamError {
                generation: 10,
                kind: OutputStreamErrorKind::Backend,
            },
            OutputDeviceEvent::DeviceLost { generation: 10 },
            OutputDeviceEvent::DefaultDeviceChanged { generation: 11 }, // future/stale
        ]);
        let req = state.drain_events(&mut watch).unwrap();
        assert_eq!(req.reason, ReinitReason::DeviceLost);
        assert_eq!(state.last_error(), Some(OutputStreamErrorKind::DeviceLost));
        assert!(!state.output_valid());
        // Stale/future did not overwrite active generation.
        assert_eq!(state.active_generation(), 10);
    }

    #[test]
    fn take_pending_reinit_consumes_request() {
        let mut state = DeviceRecoveryState::new(1);
        state.mark_output_opened(1);
        state.handle_event(OutputDeviceEvent::DeviceLost { generation: 1 });
        let req = state.take_pending_reinit().unwrap();
        assert_eq!(req.reason, ReinitReason::DeviceLost);
        assert_eq!(state.take_pending_reinit(), None);
        // Output remains invalid until reopened.
        assert!(!state.output_valid());
    }

    #[test]
    fn classify_stream_error_message_detects_device_loss() {
        assert_eq!(
            classify_stream_error_message("AUDCLNT_E_DEVICE_INVALIDATED"),
            OutputStreamErrorKind::DeviceLost
        );
        assert_eq!(
            classify_stream_error_message("default device changed"),
            OutputStreamErrorKind::DeviceLost
        );
        assert_eq!(
            classify_stream_error_message("some backend write failure"),
            OutputStreamErrorKind::Backend
        );
    }
}
