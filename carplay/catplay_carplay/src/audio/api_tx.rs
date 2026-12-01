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
        state.running = true;
        drop(state);
        self.notify.notify();
    }

    pub fn pause(&self) {
        let mut state = self.state.lock().unwrap();
        if state.running {
            state.paused_at = Some(Instant::now());
            state.running = false;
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

    /// Serialize a nonblocking send with failure/pause, so no further
    /// packets are sent once a terminal failure returns to the caller.
    pub(crate) fn when_running<R>(&self, send: impl FnOnce() -> R) -> Option<R> {
        let state = self.state.lock().unwrap();
        state.running.then(send)
    }

    pub(crate) fn playback_state(&self) -> (bool, Duration) {
        let state = self.state.lock().unwrap();
        (state.running, state.paused_total)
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
