use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use catplay_util::notify::Notify;

use crate::{
    audio::{AudioStreamBasicDescription, RingProducer, Zeroable},
    rtsp_frame::RtspResult,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioRecorderEvent {
    /// The transport is ready. Transmission still requires the user's start().
    Start,
    Pause,
    Stop,
    /// The encoder advanced its read head, freeing ring capacity. This includes
    /// skipped gaps and failed encodes, and does not acknowledge UDP delivery.
    DrainedDataFromRing,
}

#[derive(Default)]
struct RecorderState {
    running: bool,
    failed: bool,
    paused_at: Option<Instant>,
    paused_total: Duration,
    discard_queued_on_pause: bool,
    pause_discard_boundary: Option<usize>,
    generation: u64,
}

/// Coherent control snapshot. A reconciliation must not consume or send audio
/// after another pause/start transition has invalidated this generation.
#[derive(Clone, Copy)]
pub(crate) struct RecorderSnapshot {
    pub running: bool,
    pub paused_total: Duration,
    pub discard_on_pause: bool,
    pub pause_boundary: Option<usize>,
    pub generation: u64,
}

/// Controls encoding/transmission independently of writing to the PCM ring.
/// Initially paused, so the ring can be filled before start().
#[derive(Clone, Default)]
pub struct AudioRecorderControl {
    state: Arc<Mutex<RecorderState>>,
    pub(crate) notify: Notify,
}

impl AudioRecorderControl {
    pub fn start(&self) {
        let mut state = self.state.lock().unwrap();
        if state.failed {
            return;
        }
        if let Some(paused_at) = state.paused_at.take() {
            state.paused_total += paused_at.elapsed();
        }
        if !state.running {
            state.generation = state.generation.wrapping_add(1);
        }
        state.running = true;
        drop(state);
        self.notify.notify();
    }

    pub fn pause(&self) {
        self.pause_inner(None);
    }

    /// Live capture publishes the committed producer boundary and pauses in
    /// one transaction, while holding its producer gate.
    pub fn pause_at_boundary(&self, boundary: usize) {
        self.pause_inner(Some(boundary));
    }

    fn pause_inner(&self, boundary: Option<usize>) {
        let mut state = self.state.lock().unwrap();
        let mut changed = state.running;
        if state.running {
            state.paused_at = Some(Instant::now());
            state.running = false;
        }
        if state.discard_queued_on_pause {
            if let Some(boundary) = boundary {
                let boundary = Some(state.pause_discard_boundary.unwrap_or(boundary).max(boundary));
                changed |= boundary != state.pause_discard_boundary;
                state.pause_discard_boundary = boundary;
            }
        }
        if changed {
            state.generation = state.generation.wrapping_add(1);
        }
        drop(state);
        self.notify.notify();
    }

    /// Terminal backend failure for this recorder session. Wake the transport
    /// even when no samples are queued; subsequent start cannot revive it.
    pub fn fail(&self) {
        let mut state = self.state.lock().unwrap();
        state.failed = true;
        state.running = false;
        state.generation = state.generation.wrapping_add(1);
        drop(state);
        self.notify.notify();
    }

    /// Opt into discarding queued PCM/pending packets when paused. Intended for
    /// live capture sources where pre-pause audio is stale; default false
    /// preserves generic recorder prefill/pause semantics.
    pub fn set_discard_queued_on_pause(&self, discard: bool) {
        let mut state = self.state.lock().unwrap();
        if state.discard_queued_on_pause != discard {
            state.discard_queued_on_pause = discard;
            state.pause_discard_boundary = None;
            state.generation = state.generation.wrapping_add(1);
        }
        drop(state);
        self.notify.notify();
    }

    pub fn discard_queued_on_pause(&self) -> bool {
        self.state.lock().unwrap().discard_queued_on_pause
    }

    /// Reconcile a bounded ring discard/pacing update and acknowledge its
    /// boundary under the same lock as start/pause. Never invoke sink callbacks
    /// inside this closure (they can themselves change recorder state).
    pub(crate) fn reconcile_snapshot<R>(&self, snapshot: RecorderSnapshot, apply: impl FnOnce() -> R) -> Option<R> {
        let mut state = self.state.lock().unwrap();
        if state.failed || state.generation != snapshot.generation {
            return None;
        }
        let result = apply();
        if snapshot.running && snapshot.discard_on_pause {
            state.pause_discard_boundary = None;
        }
        Some(result)
    }

    pub fn is_failed(&self) -> bool {
        self.state.lock().unwrap().failed
    }

    pub fn is_running(&self) -> bool {
        self.state.lock().unwrap().running
    }

    /// Call after committing data or gaps directly to the producer ring.
    pub fn added_data_to_ring(&self) {
        self.notify.notify();
    }

    /// Serialize one bounded encoding step or nonblocking send with transitions.
    /// An old reconciliation cannot send or consume a newer capture generation.
    pub(crate) fn when_running<R>(&self, generation: u64, apply: impl FnOnce() -> R) -> Option<R> {
        let state = self.state.lock().unwrap();
        (state.running && !state.failed && state.generation == generation).then(apply)
    }

    pub(crate) fn playback_state(&self) -> RecorderSnapshot {
        let state = self.state.lock().unwrap();
        RecorderSnapshot {
            running: state.running,
            paused_total: state.paused_total,
            discard_on_pause: state.discard_queued_on_pause,
            pause_boundary: state.pause_discard_boundary,
            generation: state.generation,
        }
    }
}

/// Receives the PCM producer directly; the user chooses when RTP starts.
pub trait AudioRecorder: Send + 'static {
    type Sample: Zeroable;

    fn init(
        &mut self,
        ring: RingProducer<Self::Sample>,
        format: AudioStreamBasicDescription,
        control: AudioRecorderControl,
    ) -> RtspResult<()>;

    fn on_event(&mut self, event: AudioRecorderEvent);
}

pub type AudioRecorderBox<S> = Box<dyn AudioRecorder<Sample = S>>;
