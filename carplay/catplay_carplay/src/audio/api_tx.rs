use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use catplay_util::notify::Notify;

use crate::{
    audio::{AudioStreamBasicDescription, BacklogTrim, RingProducer, Zeroable},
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
    has_started: bool,
    paused_at: Option<Instant>,
    paused_total: Duration,
    discard_queued_on_pause: bool,
    pause_discard_boundary: Option<usize>,
    backlog_trim: Option<BacklogTrim>,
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
    pub backlog_trim: Option<BacklogTrim>,
    pub generation: u64,
}

/// Controls encoding/transmission independently of writing to the PCM ring.
/// Initially paused, so the ring can be filled before start().
#[derive(Clone, Default)]
pub struct AudioRecorderControl {
    state: Arc<Mutex<RecorderState>>,
    failed: Arc<AtomicBool>,
    trimmed_samples: Arc<Mutex<u64>>,
    pub(crate) notify: Notify,
}

impl AudioRecorderControl {
    pub fn start(&self) {
        let mut state = self.state.lock().unwrap();
        if self.is_failed() {
            return;
        }
        if let Some(paused_at) = state.paused_at.take() {
            state.paused_total += paused_at.elapsed();
        }
        if !state.running {
            state.generation = state.generation.wrapping_add(1);
        }
        state.running = true;
        state.has_started = true;
        drop(state);
        self.notify.notify();
    }

    /// Generic pause preserves buffered PCM/packets. Live sources must use
    /// pause_at_boundary while quiescing their producer; otherwise the session
    /// fails closed because a fast resume cannot distinguish old/new PCM.
    pub fn pause(&self) {
        self.pause_inner(None);
    }

    /// Live capture publishes the committed producer boundary and pauses in
    /// one transaction, while holding its producer gate. No PCM may be
    /// committed while paused; if a source explicitly extends the boundary,
    /// it must do so before resuming.
    pub fn pause_at_boundary(&self, boundary: usize) {
        self.pause_inner(Some(boundary));
    }

    fn pause_inner(&self, boundary: Option<usize>) {
        let mut state = self.state.lock().unwrap();
        if state.running && state.discard_queued_on_pause && boundary.is_none() {
            self.failed.store(true, Ordering::Release);
        }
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
        // Publish terminal intent first, then wait for an authorized send or
        // bounded reservation already in progress. Synchronous revocation
        // returns only after that transaction leaves the control lock.
        self.failed.store(true, Ordering::Release);
        let mut state = self.state.lock().unwrap();
        state.running = false;
        state.generation = state.generation.wrapping_add(1);
        drop(state);
        self.notify.notify();
    }

    /// Real-time backend failure request. Never waits for a control lock;
    /// wakes the transport, which performs terminal stop/driver cleanup.
    /// An already authorized transaction may finish. Ownership revocation
    /// must use the synchronous fail() barrier instead.
    pub fn fail_from_callback(&self) {
        self.failed.store(true, Ordering::Release);
        self.notify.notify();
    }

    /// Opt into discarding queued PCM/pending packets when paused. Intended for
    /// live capture sources where pre-pause audio is stale; default false
    /// preserves generic recorder prefill/pause semantics. Configure before
    /// the first start; changing policy mid-session fails closed.
    pub fn set_discard_queued_on_pause(&self, discard: bool) {
        let mut state = self.state.lock().unwrap();
        if state.discard_queued_on_pause != discard {
            if state.has_started {
                self.failed.store(true, Ordering::Release);
                state.running = false;
            } else {
                state.discard_queued_on_pause = discard;
            }
            state.pause_discard_boundary = None;
            state.generation = state.generation.wrapping_add(1);
        }
        drop(state);
        self.notify.notify();
    }

    /// Opt into the consumer-side music backlog trim (see [`BacklogTrim`]).
    /// Never enable for voice or microphone streams. Configure before the
    /// first start; changing policy mid-session fails closed.
    pub fn set_backlog_trim(&self, trim: Option<BacklogTrim>) {
        let mut state = self.state.lock().unwrap();
        if state.backlog_trim != trim {
            if state.has_started {
                self.failed.store(true, Ordering::Release);
                state.running = false;
            } else {
                state.backlog_trim = trim;
            }
            state.generation = state.generation.wrapping_add(1);
        }
        drop(state);
        self.notify.notify();
    }

    pub fn backlog_trim(&self) -> Option<BacklogTrim> {
        self.state.lock().unwrap().backlog_trim
    }

    /// Interleaved samples dropped by the backlog trim. Counted separately
    /// from ring overflow, gap skips and pause/stop discards.
    pub fn trimmed_samples(&self) -> u64 {
        *self.trimmed_samples.lock().unwrap()
    }

    pub(crate) fn add_trimmed_samples(&self, samples: usize) {
        let mut trimmed = self.trimmed_samples.lock().unwrap();
        *trimmed = trimmed.wrapping_add(samples as u64);
    }

    pub fn discard_queued_on_pause(&self) -> bool {
        self.state.lock().unwrap().discard_queued_on_pause
    }

    /// Reconcile a bounded ring discard/pacing update and acknowledge its
    /// boundary under the same lock as start/pause. Never invoke sink callbacks
    /// inside this closure (they can themselves change recorder state).
    pub(crate) fn reconcile_snapshot<R>(&self, snapshot: RecorderSnapshot, apply: impl FnOnce() -> R) -> Option<R> {
        let mut state = self.state.lock().unwrap();
        if self.is_failed() || state.generation != snapshot.generation {
            return None;
        }
        let result = apply();
        if snapshot.running && snapshot.discard_on_pause {
            state.pause_discard_boundary = None;
        }
        Some(result)
    }

    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub fn is_running(&self) -> bool {
        self.state.lock().unwrap().running && !self.is_failed()
    }

    /// Call after committing data or gaps directly to the producer ring.
    pub fn added_data_to_ring(&self) {
        self.notify.notify();
    }

    /// Serialize one bounded PCM reservation or nonblocking send with transitions.
    /// An old reconciliation cannot send or consume a newer capture generation.
    pub(crate) fn when_running<R>(&self, generation: u64, apply: impl FnOnce() -> R) -> Option<R> {
        let state = self.state.lock().unwrap();
        (state.running && !self.is_failed() && state.generation == generation).then(apply)
    }

    pub(crate) fn playback_state(&self) -> RecorderSnapshot {
        let state = self.state.lock().unwrap();
        RecorderSnapshot {
            running: state.running && !self.is_failed(),
            paused_total: state.paused_total,
            discard_on_pause: state.discard_queued_on_pause,
            pause_boundary: state.pause_discard_boundary,
            backlog_trim: state.backlog_trim,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimmed_samples_accumulates_and_wraps_like_atomic_fetch_add() {
        let control = AudioRecorderControl::default();
        assert_eq!(control.trimmed_samples(), 0);
        control.add_trimmed_samples(7);
        control.add_trimmed_samples(5);
        assert_eq!(control.trimmed_samples(), 12);

        // Clones share the same counter.
        let clone = control.clone();
        clone.add_trimmed_samples(3);
        assert_eq!(control.trimmed_samples(), 15);

        // Preserve AtomicU64::fetch_add wrapping semantics at u64::MAX.
        *control.trimmed_samples.lock().unwrap() = u64::MAX - 1;
        control.add_trimmed_samples(4);
        assert_eq!(control.trimmed_samples(), 2);
    }

    #[test]
    fn trimmed_samples_is_safe_under_concurrent_updates() {
        let control = AudioRecorderControl::default();
        let threads = 4;
        let per_thread = 1000;
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let control = control.clone();
                std::thread::spawn(move || {
                    for _ in 0..per_thread {
                        control.add_trimmed_samples(1);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(control.trimmed_samples(), (threads * per_thread) as u64);
    }
}
