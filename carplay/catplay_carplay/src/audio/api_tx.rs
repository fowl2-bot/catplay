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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecorderSnapshot {
    pub running: bool,
    pub paused_total: Duration,
    pub discard_queued_on_pause: bool,
    pub pause_discard_boundary: Option<usize>,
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
            state.running = true;
            state.generation = state.generation.wrapping_add(1);
        }
        drop(state);
        self.notify.notify();
    }

    pub fn pause(&self) {
        let mut state = self.state.lock().unwrap();
        if state.running {
            state.paused_at = Some(Instant::now());
            state.running = false;
            state.generation = state.generation.wrapping_add(1);
        }
        drop(state);
        self.notify.notify();
    }

    /// Atomically pause and publish a discard boundary for the same epoch.
    pub fn pause_with_discard_boundary(&self, boundary: usize) {
        let mut state = self.state.lock().unwrap();
        if state.running {
            state.paused_at = Some(Instant::now());
            state.running = false;
            state.generation = state.generation.wrapping_add(1);
        }
        if state.discard_queued_on_pause {
            state.pause_discard_boundary = Some(
                state.pause_discard_boundary.unwrap_or(boundary).max(boundary),
            );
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
        self.state.lock().unwrap().discard_queued_on_pause = discard;
    }

    pub fn discard_queued_on_pause(&self) -> bool {
        self.state.lock().unwrap().discard_queued_on_pause
    }

    /// Capture the producer/consumer ring boundary at pause time. Only meaningful
    /// when discard-on-pause is enabled; ignored otherwise to preserve generic
    /// recorder semantics.
    pub fn mark_pause_discard_boundary(&self, boundary: usize) {
        let mut state = self.state.lock().unwrap();
        if state.discard_queued_on_pause {
            let next = Some(state.pause_discard_boundary.unwrap_or(boundary).max(boundary));
            if state.pause_discard_boundary != next {
                state.pause_discard_boundary = next;
                state.generation = state.generation.wrapping_add(1);
            }
        }
    }

    pub(crate) fn clear_pause_discard_boundary_if_generation(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if state.generation == generation {
            state.pause_discard_boundary = None;
        }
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

    /// Serialize a nonblocking send with failure/pause/epoch change, so stale
    /// packets cannot be sent once a newer recorder epoch is observed.
    pub(crate) fn when_running_in_generation<R>(
        &self,
        generation: u64,
        send: impl FnOnce() -> R,
    ) -> Option<R> {
        let state = self.state.lock().unwrap();
        (state.running && state.generation == generation).then(send)
    }

    pub(crate) fn snapshot(&self) -> RecorderSnapshot {
        let state = self.state.lock().unwrap();
        RecorderSnapshot {
            running: state.running,
            paused_total: state.paused_total,
            discard_queued_on_pause: state.discard_queued_on_pause,
            pause_discard_boundary: state.pause_discard_boundary,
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
